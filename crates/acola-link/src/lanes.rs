//! Extra lanes (design.md D4, change ssh-lanes): routing the bulk classes over them, the CONNECT
//! that opens each, and the client's choice between streamlocal forwarding and the stub.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use acola_proto::{Class, Connect, Frame, LaneJoin, LocalMsg, Message, Secret};

use crate::io::Handle;
use crate::{Error, Result};

/// How long a new lane may take to bring the agent's first frame.
pub const FIRST_FRAME: Duration = Duration::from_secs(10);
/// A CONNECT frame is far smaller; a peer sending more before one is not a lane.
const CONNECT_MAX: usize = 256;

/// The extra lanes that are up, for routing; cheap to clone.
#[derive(Clone, Default)]
pub struct LaneSet(Arc<Mutex<Vec<Handle>>>);

impl LaneSet {
    fn lock(&self) -> MutexGuard<'_, Vec<Handle>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add(&self, h: Handle) {
        self.lock().push(h);
    }

    /// The running lane with the fewest bytes queued in `class`.
    pub fn pick(&self, class: Class) -> Option<Handle> {
        self.lock()
            .iter()
            .filter(|h| !h.stopped())
            .min_by_key(|h| h.queued(class))
            .cloned()
    }

    pub fn handles(&self) -> Vec<Handle> {
        self.lock().clone()
    }

    /// A lane stopped that had sent or still held `class`, which may be lost with it. One that
    /// stops before taking any (its peer gave up on it) is not.
    pub fn lost(&self, class: Class) -> bool {
        self.lock().iter().any(|h| {
            h.stopped() && (h.with(|o| o.stats().wire[class as usize]) > 0 || h.queued(class) > 0)
        })
    }

    /// Bytes queued in `class` on all of them.
    pub fn queued(&self, class: Class) -> usize {
        self.lock().iter().map(|h| h.queued(class)).sum()
    }

    /// Writes what is queued on each, then closes their write sides.
    pub fn close(&self) {
        for h in self.lock().iter() {
            h.close();
        }
    }
}

/// The classes of READ replies: whole, and as bulk (separate-flows F5).
pub const REPLIES: [Class; 2] = [Class::C2, Class::C2L];

/// Routes bulk messages of one side over its extra lanes, the rest over lane 0.
#[derive(Clone)]
pub struct Router {
    pub zero: Handle,
    pub extra: LaneSet,
}

impl Router {
    pub fn new(zero: Handle, extra: LaneSet) -> Router {
        Router { zero, extra }
    }

    /// The lane `class` goes on: the least-filled extra lane for a bulk data class (C4, C5, U4),
    /// else lane 0.
    pub fn lane(&self, class: Class) -> Handle {
        match class {
            Class::C4 | Class::C5 | Class::U4 => self.extra.pick(class),
            _ => None,
        }
        .unwrap_or_else(|| self.zero.clone())
    }

    /// The lanes that are up, lane 0 first.
    fn running(&self) -> Vec<Handle> {
        let mut all = vec![self.zero.clone()];
        all.extend(self.extra.handles().into_iter().filter(|h| !h.stopped()));
        all
    }

    /// The link's rate as the fastest lane measured it: lane 0 carries little when others are up.
    pub fn link_rate(&self) -> f64 {
        self.running()
            .iter()
            .map(|h| h.with(|o| o.pacer().link_rate()))
            .fold(0.0, f64::max)
    }

    /// The lane a READ's reply of `length` bytes goes on as bulk (C2L), or `None` when it goes
    /// whole in C2 (separate-flows F5): the least-filled extra lane when the peer takes parts
    /// there (`parts`), else lane 0.
    pub fn reply(&self, length: u64, parts: bool) -> Option<Handle> {
        let (mut outstanding, mut rate, mut rtt) = (0, None, None);
        for h in self.running() {
            h.with(|o| {
                let p = o.pacer();
                outstanding += p.in_flight();
                outstanding += REPLIES.map(|c| o.queued(c)).iter().sum::<usize>() as u64;
                rate = crate::pace::larger_rate(rate, p.rate());
                if h.lane() == 0 {
                    rtt = p.rtt();
                }
            });
        }
        if !crate::pace::reply_is_bulk(length, outstanding, rate, rtt) {
            return None;
        }
        let extra = parts.then(|| self.extra.pick(Class::C2L)).flatten();
        Some(extra.unwrap_or_else(|| self.zero.clone()))
    }

    /// The lane numbered `lane` if it is up, else lane 0.
    pub fn numbered(&self, lane: u32) -> Handle {
        let found = (lane != 0)
            .then(|| {
                self.extra
                    .handles()
                    .into_iter()
                    .find(|h| h.lane() == lane && !h.stopped())
            })
            .flatten();
        found.unwrap_or_else(|| self.zero.clone())
    }

    /// Waits up to `timeout` for READ replies queued in C2 and C2L on all lanes to be fewer
    /// than `limit` bytes; true when they are. Waits on the lane and class holding the most.
    pub fn wait_replies(&self, limit: usize, timeout: std::time::Duration) -> bool {
        let mut total = 0;
        let mut most: Option<(Handle, Class, usize)> = None;
        for h in self.running() {
            for c in REPLIES {
                let q = h.queued(c);
                total += q;
                if most.as_ref().is_none_or(|m| q > m.2) {
                    most = Some((h.clone(), c, q));
                }
            }
        }
        if total < limit {
            return true;
        }
        if let Some((h, c, q)) = most {
            h.wait_below(c, q, timeout);
        }
        false
    }
}

/// The CONNECT that opens lane `lane`, as a raw frame: it goes before the lane's link starts, so
/// the lane's compression streams start after it on both sides.
pub fn connect_frame(lane: u32, token: &Secret<32>) -> Vec<u8> {
    let mut out = Vec::new();
    LocalMsg::Connect(Connect {
        lane: Some(LaneJoin {
            lane,
            token: *token,
        }),
        plain: None,
    })
    .encode_frame(&mut out)
    .expect("a CONNECT frame fits");
    out
}

/// Reads the raw CONNECT a lane starts with and returns its lane number, once its token is
/// `token`; reads no byte past the frame.
pub fn read_connect(r: &mut impl Read, token: &Secret<32>) -> Result<u32> {
    let mut buf = Vec::new();
    let mut byte = [0u8];
    let frame = loop {
        if let Some((f, _)) = Frame::split(&buf)? {
            break f;
        }
        if buf.len() >= CONNECT_MAX {
            return Err(Error::Peer("a lane sent no CONNECT".into()));
        }
        r.read_exact(&mut byte)?;
        buf.push(byte[0]);
    };
    match LocalMsg::decode_frame(frame)? {
        LocalMsg::Connect(Connect {
            lane: Some(j),
            plain: None,
        }) if j.lane > 0 && same(&j.token.0, &token.0) => Ok(j.lane),
        _ => Err(Error::Peer("a lane's CONNECT was refused".into())),
    }
}

/// Compares in time independent of where the bytes differ.
fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
    a.iter().zip(b).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// Waits until the lane has received a byte from the peer: true when it has, false when it
/// stopped, `timeout` passed or `give_up` held first.
pub fn first_frame(h: &Handle, timeout: Duration, give_up: &dyn Fn() -> bool) -> bool {
    let end = Instant::now() + timeout;
    loop {
        if h.with(|o| o.received_bytes()) > 0 {
            return true;
        }
        if h.stopped() || Instant::now() >= end || give_up() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A lane's writing half on a Unix socket: dropping it shuts the socket's write side, which a
/// close would not while the reading half holds the same socket.
pub struct SocketWriter(pub UnixStream);

impl Write for SocketWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Drop for SocketWriter {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Write);
    }
}

/// A byte stream to the agent for one lane.
pub struct Stream {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    /// The stub's ssh process, stopped with the lane.
    pub child: Option<std::process::Child>,
}

impl Stream {
    /// Both halves of a connected Unix socket.
    pub fn socket(s: UnixStream) -> std::io::Result<Stream> {
        Ok(Stream {
            reader: Box::new(s.try_clone()?),
            writer: Box::new(SocketWriter(s)),
            child: None,
        })
    }
}

/// How the extra lanes reach the agent.
pub trait Dial {
    /// Whether the next lane's connection has come up, or failed to: false while it still may.
    fn ready(&mut self) -> bool {
        true
    }
    /// Sets up the streamlocal forward; `Err` says why there is none.
    fn forward(&mut self) -> std::result::Result<(), String>;
    /// A new lane through the forward.
    fn streamlocal(&mut self) -> std::io::Result<Stream>;
    /// A new lane through the stub.
    fn stub(&mut self) -> std::io::Result<Stream>;
    /// Removes the forward, if one was set up.
    fn cancel(&mut self);
    /// What the master logged about a refused channel, if anything.
    fn refusal(&mut self) -> Option<String> {
        None
    }
}

/// A dial per connection, the lanes spread over them in turn (separate-flows F2). A connection
/// after the first sets its forward up when its first lane opens.
pub struct Spread<D> {
    dials: Vec<D>,
    /// Lanes asked for since the mechanism began.
    asked: usize,
}

impl<D: Dial> Spread<D> {
    /// `dials` holds at least one.
    pub fn new(dials: Vec<D>) -> Spread<D> {
        Spread { dials, asked: 0 }
    }

    /// The next lane's dial, and whether it is a later connection's first.
    fn next(&mut self) -> (&mut D, bool) {
        let n = self.asked;
        self.asked += 1;
        let count = self.dials.len();
        (&mut self.dials[n % count], (1..count).contains(&n))
    }
}

impl<D: Dial> Dial for Spread<D> {
    fn ready(&mut self) -> bool {
        // Every connection goes on coming up meanwhile.
        let n = self.asked % self.dials.len();
        let ready: Vec<bool> = self.dials.iter_mut().map(Dial::ready).collect();
        ready[n]
    }

    fn forward(&mut self) -> std::result::Result<(), String> {
        self.dials[0].forward()
    }

    fn streamlocal(&mut self) -> std::io::Result<Stream> {
        let (dial, first) = self.next();
        if first {
            dial.forward().map_err(std::io::Error::other)?;
        }
        dial.streamlocal()
    }

    fn stub(&mut self) -> std::io::Result<Stream> {
        self.next().0.stub()
    }

    fn cancel(&mut self) {
        self.asked = 0;
        self.dials.iter_mut().for_each(Dial::cancel);
    }

    fn refusal(&mut self) -> Option<String> {
        // Asked for when the first lane failed.
        self.dials[0].refusal()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mechanism {
    Streamlocal,
    Stub,
    /// No extra lane opened.
    None,
}

impl Mechanism {
    pub fn name(self) -> &'static str {
        match self {
            Mechanism::Streamlocal => "streamlocal",
            Mechanism::Stub => "stub",
            Mechanism::None => "none",
        }
    }
}

/// The extra lanes that opened and how.
pub struct Opened<L> {
    pub lanes: Vec<L>,
    pub mechanism: Mechanism,
    /// Why the mechanisms before it did not run, e.g. "streamlocal: refused".
    pub why: Vec<String>,
}

/// Why no lanes opened when the session ended before them.
pub const ENDED_FIRST: &str = "the session ended before they opened";

/// Opens lanes 1 to `extra`: through the forward, or through the stub when the forward cannot
/// be set up or its first lane fails. Each lane waits for its connection. `join` sends CONNECT
/// on a stream and waits for the agent's first frame; a later lane that fails ends the opening with the lanes before it. Once
/// `ended` holds, no lane opens and a failure is not taken for the mechanism's.
pub fn open<L>(
    dial: &mut dyn Dial,
    extra: u32,
    ended: &dyn Fn() -> bool,
    mut join: impl FnMut(u32, Stream) -> std::result::Result<L, String>,
) -> Opened<L> {
    let mut why = Vec::new();
    let wait = |dial: &mut dyn Dial| {
        while !ended() && !dial.ready() {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // The lanes up, or none: Err(true) when the session ended first.
    let mut try_with = |dial: &mut dyn Dial,
                        new: fn(&mut dyn Dial) -> std::io::Result<Stream>,
                        why: &mut Vec<String>,
                        name: &str|
     -> std::result::Result<Vec<L>, bool> {
        let mut lanes = Vec::new();
        for n in 1..=extra {
            wait(dial);
            let r = match ended() {
                true => Err(ENDED_FIRST.to_string()),
                false => new(dial)
                    .map_err(|e| e.to_string())
                    .and_then(|s| join(n, s)),
            };
            match r {
                Ok(l) => lanes.push(l),
                Err(_) if n == 1 && ended() => return Err(true),
                Err(e) if n == 1 => {
                    why.push(format!("{name}: {e}"));
                    return Err(false);
                }
                Err(_) => break,
            }
        }
        Ok(lanes)
    };
    let none = |mut why: Vec<String>, ended: bool| {
        if ended {
            why.push(ENDED_FIRST.into());
        }
        Opened {
            lanes: Vec::new(),
            mechanism: Mechanism::None,
            why,
        }
    };
    wait(dial);
    if ended() {
        return none(why, true);
    }
    match dial.forward() {
        Ok(()) => {
            match try_with(dial, |d| d.streamlocal(), &mut why, "streamlocal") {
                Ok(lanes) => {
                    return Opened {
                        lanes,
                        mechanism: Mechanism::Streamlocal,
                        why,
                    };
                }
                Err(true) => {
                    dial.cancel();
                    return none(why, true);
                }
                Err(false) => {}
            }
            if let Some(r) = dial.refusal()
                && let Some(w) = why.last_mut()
            {
                w.push_str(&format!(" ({r})"));
            }
            dial.cancel();
        }
        Err(e) => why.push(format!("streamlocal: {e}")),
    }
    match try_with(dial, |d| d.stub(), &mut why, "stub") {
        Ok(lanes) => Opened {
            lanes,
            mechanism: Mechanism::Stub,
            why,
        },
        Err(ended) => none(why, ended),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_round_trips_and_checks_the_token() {
        let token = Secret([7; 32]);
        let mut f = connect_frame(3, &token);
        f.extend_from_slice(b"after");
        let mut r = &f[..];
        assert_eq!(read_connect(&mut r, &token).unwrap(), 3);
        assert_eq!(r, b"after", "no byte past the frame is read");
        let mut other = Secret([7; 32]);
        other.0[31] = 8;
        assert!(read_connect(&mut &f[..], &other).is_err());
        assert!(read_connect(&mut &connect_frame(0, &token)[..], &token).is_err());
    }

    #[test]
    fn anything_but_connect_is_refused() {
        let token = Secret([1; 32]);
        let mut bye = Vec::new();
        LocalMsg::Bye(acola_proto::Bye {})
            .encode_frame(&mut bye)
            .unwrap();
        assert!(read_connect(&mut &bye[..], &token).is_err());
        // A stream that never finishes a frame stops at the cap, or at its end.
        assert!(read_connect(&mut &[0xff; 600][..], &token).is_err());
        assert!(read_connect(&mut &connect_frame(1, &token)[..5], &token).is_err());
    }

    /// A fake dial: whether the forward is set up, and how many lanes of each kind open.
    struct Fake {
        forward: std::result::Result<(), String>,
        streamlocal_ok: u32,
        stub_ok: u32,
        cancelled: bool,
    }

    fn pipe_stream() -> Stream {
        let (r, w) = std::io::pipe().unwrap();
        Stream {
            reader: Box::new(r),
            writer: Box::new(w),
            child: None,
        }
    }

    fn take(left: &mut u32, why: &str) -> std::io::Result<Stream> {
        if *left == 0 {
            return Err(std::io::Error::other(why.to_string()));
        }
        *left -= 1;
        Ok(pipe_stream())
    }

    impl Dial for Fake {
        fn forward(&mut self) -> std::result::Result<(), String> {
            self.forward.clone()
        }
        fn streamlocal(&mut self) -> std::io::Result<Stream> {
            take(&mut self.streamlocal_ok, "closed before the agent answered")
        }
        fn stub(&mut self) -> std::io::Result<Stream> {
            take(&mut self.stub_ok, "no agent")
        }
        fn cancel(&mut self) {
            self.cancelled = true;
        }
        fn refusal(&mut self) -> Option<String> {
            Some("open failed: administratively prohibited".into())
        }
    }

    fn fake(forward: bool, streamlocal_ok: u32, stub_ok: u32) -> Fake {
        Fake {
            forward: if forward {
                Ok(())
            } else {
                Err("no master".into())
            },
            streamlocal_ok,
            stub_ok,
            cancelled: false,
        }
    }

    fn run(f: &mut Fake, extra: u32) -> Opened<u32> {
        open(f, extra, &|| false, |n, _| Ok(n))
    }

    #[test]
    fn streamlocal_when_the_forward_works() {
        let mut f = fake(true, 3, 3);
        let o = run(&mut f, 3);
        assert_eq!(
            (o.lanes, o.mechanism),
            (vec![1, 2, 3], Mechanism::Streamlocal)
        );
        assert!(o.why.is_empty() && !f.cancelled);
    }

    #[test]
    fn the_stub_when_the_forward_cannot_be_set_up() {
        let mut f = fake(false, 3, 3);
        let o = run(&mut f, 2);
        assert_eq!((o.lanes, o.mechanism), (vec![1, 2], Mechanism::Stub));
        assert_eq!(o.why, ["streamlocal: no master"]);
    }

    #[test]
    fn the_stub_when_the_first_forwarded_lane_fails() {
        let mut f = fake(true, 0, 3);
        let o = run(&mut f, 2);
        assert_eq!((o.lanes, o.mechanism), (vec![1, 2], Mechanism::Stub));
        assert_eq!(
            o.why,
            [
                "streamlocal: closed before the agent answered (open failed: administratively prohibited)"
            ]
        );
        assert!(f.cancelled, "the forward is removed");
        // A join that fails (no first frame) counts as a failed lane too.
        let mut f = fake(true, 3, 3);
        let mut first = true;
        let o = open(&mut f, 2, &|| false, |n, _| {
            if std::mem::take(&mut first) {
                Err("no frame in 10 s".to_string())
            } else {
                Ok(n)
            }
        });
        assert_eq!(o.mechanism, Mechanism::Stub);
        assert!(
            o.why[0].starts_with("streamlocal: no frame in 10 s"),
            "{:?}",
            o.why
        );
    }

    #[test]
    fn a_later_lane_that_fails_keeps_the_ones_before() {
        let mut f = fake(true, 2, 3);
        let o = run(&mut f, 4);
        assert_eq!((o.lanes, o.mechanism), (vec![1, 2], Mechanism::Streamlocal));
    }

    /// Counts what each connection of a [`Spread`] was asked for.
    struct Counted(Fake, std::rc::Rc<std::cell::RefCell<Vec<String>>>, usize);

    impl Counted {
        fn note(&self, what: &str) {
            self.1.borrow_mut().push(format!("{what} {}", self.2));
        }
    }

    impl Dial for Counted {
        fn forward(&mut self) -> std::result::Result<(), String> {
            self.note("forward");
            self.0.forward()
        }
        fn streamlocal(&mut self) -> std::io::Result<Stream> {
            self.note("lane");
            self.0.streamlocal()
        }
        fn stub(&mut self) -> std::io::Result<Stream> {
            self.note("stub");
            self.0.stub()
        }
        fn cancel(&mut self) {
            self.0.cancel();
        }
    }

    fn spread(fakes: Vec<Fake>, extra: u32) -> (Vec<u32>, Mechanism, Vec<String>) {
        let log = std::rc::Rc::default();
        let dials = fakes.into_iter().enumerate();
        let mut s = Spread::new(
            dials
                .map(|(i, f)| Counted(f, std::rc::Rc::clone(&log), i))
                .collect(),
        );
        let o = open(&mut s, extra, &|| false, |n, _| Ok(n));
        let calls = log.borrow().clone();
        (o.lanes, o.mechanism, calls)
    }

    #[test]
    fn lanes_spread_over_the_connections() {
        // More lanes than connections: in turn, each forward set up once.
        assert_eq!(
            spread(vec![fake(true, 9, 0), fake(true, 9, 0)], 3),
            (
                vec![1, 2, 3],
                Mechanism::Streamlocal,
                ["forward 0", "lane 0", "forward 1", "lane 1", "lane 0"]
                    .map(String::from)
                    .to_vec()
            )
        );
        // The stub starts again at the first connection.
        assert_eq!(
            spread(vec![fake(true, 0, 9), fake(true, 0, 9)], 2),
            (
                vec![1, 2],
                Mechanism::Stub,
                ["forward 0", "lane 0", "stub 0", "stub 1"]
                    .map(String::from)
                    .to_vec()
            )
        );
    }

    /// A connection that never comes up holds nothing once the session has ended.
    #[test]
    fn a_connection_still_coming_up_is_not_waited_for_at_the_end() {
        struct Slow(Fake, bool);
        impl Dial for Slow {
            fn ready(&mut self) -> bool {
                self.1
            }
            fn forward(&mut self) -> std::result::Result<(), String> {
                self.0.forward()
            }
            fn streamlocal(&mut self) -> std::io::Result<Stream> {
                self.0.streamlocal()
            }
            fn stub(&mut self) -> std::io::Result<Stream> {
                self.0.stub()
            }
            fn cancel(&mut self) {
                self.0.cancel();
            }
        }
        for (first, want) in [(true, vec![1]), (false, vec![])] {
            let slow = |ready| Slow(fake(true, 9, 9), ready);
            let mut s = Spread::new(vec![slow(first), slow(false)]);
            let start = Instant::now();
            let ended = || start.elapsed() > Duration::from_millis(50);
            assert_eq!(open(&mut s, 2, &ended, |n, _| Ok(n)).lanes, want);
        }
    }

    #[test]
    fn a_later_connection_that_fails_leaves_the_first() {
        let (lanes, mechanism, _) = spread(vec![fake(true, 9, 9), fake(false, 9, 9)], 2);
        assert_eq!((lanes, mechanism), (vec![1], Mechanism::Streamlocal));
    }

    #[test]
    fn lane_zero_alone_when_the_stub_fails_too() {
        let mut f = fake(false, 0, 0);
        let o = run(&mut f, 3);
        assert_eq!((o.lanes.len(), o.mechanism), (0, Mechanism::None));
        assert_eq!(o.why, ["streamlocal: no master", "stub: no agent"]);
    }

    #[test]
    fn a_stopped_lane_is_lost_once_it_carried_the_class() {
        use crate::io::Link;
        use crate::{Job, WDataOut};
        let lane = || {
            let (r1, w1) = std::io::pipe().unwrap();
            let (r2, w2) = std::io::pipe().unwrap();
            let cfg = crate::lane::Config::new(false, crate::codec::Config::default());
            let ours = Link::start(cfg, r1, w2, |_, _, _| Ok(())).unwrap();
            let peer = Link::start(cfg, r2, w1, |_, _, _| Ok(())).unwrap();
            (ours, peer)
        };
        let set = LaneSet::default();
        let (idle, idle_peer) = lane();
        let (busy, busy_peer) = lane();
        set.add(idle.handle());
        set.add(busy.handle());
        busy.handle().send(Job::wdata(WDataOut {
            content: 1,
            offset: 0,
            bytes: vec![7; 1000],
        }));
        while busy.handle().with(|o| o.stats().wire[Class::U4 as usize]) == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        // The peer gives up on the idle lane: not lost.
        idle_peer.handle().close();
        idle_peer.join().unwrap();
        idle.join().unwrap();
        assert!(!set.lost(Class::U4));
        busy_peer.handle().close();
        busy_peer.join().unwrap();
        busy.join().unwrap();
        assert!(set.lost(Class::U4));
    }

    /// Delta copy-back asks for the link's rate; the bulk lanes know it, lane 0 may not.
    #[test]
    fn the_link_rate_is_the_fastest_lane_s() {
        use crate::io::Link;
        use crate::{Job, WDataOut};
        let lane = || {
            let (r1, w1) = std::io::pipe().unwrap();
            let (r2, w2) = std::io::pipe().unwrap();
            let cfg = crate::lane::Config::new(false, crate::codec::Config::default());
            let ours = Link::start(cfg, r1, w2, |_, _, _| Ok(())).unwrap();
            let peer = Link::start(cfg, r2, w1, |_, _, _| Ok(())).unwrap();
            (ours, peer)
        };
        let ((zero, _zp), (one, _op)) = (lane(), lane());
        let set = LaneSet::default();
        set.add(one.handle());
        let r = Router::new(zero.handle(), set);
        let rate = |l: &Link| l.handle().with(|o| o.pacer().link_rate());
        let start = std::time::Instant::now();
        while rate(&one) <= rate(&zero) {
            assert!(start.elapsed() < Duration::from_secs(20));
            one.handle().send(Job::wdata(WDataOut {
                content: 1,
                offset: 0,
                bytes: vec![7; 256 << 10],
            }));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(r.link_rate() > rate(&zero));
    }

    /// separate-flows 2.1: a large reply goes as bulk, on an extra lane only when the peer
    /// takes parts there; a small one whole; one within the budget whole too.
    #[test]
    fn a_reply_goes_whole_or_on_the_bulk_lane() {
        use crate::io::Link;
        let lane = |n: u32| {
            let (r1, w1) = std::io::pipe().unwrap();
            let (r2, w2) = std::io::pipe().unwrap();
            let mut cfg = crate::lane::Config::new(true, crate::codec::Config::default());
            cfg.lane = n;
            let ours = Link::start(cfg, r1, w2, |_, _, _| Ok(())).unwrap();
            cfg.local = false;
            let peer = Link::start(cfg, r2, w1, |_, _, _| Ok(())).unwrap();
            (ours, peer)
        };
        let (zero, _zp) = lane(0);
        let (one, _op) = lane(1);
        let set = LaneSet::default();
        let r = Router::new(zero.handle(), set.clone());
        // No rate yet: the prior, 50 ms of a WAN's or a LAN's (the pipes may have measured the
        // RTT of either).
        let large = 100 << 20;
        assert!(r.reply(64 << 10, true).is_none());
        assert!(r.reply(256 << 10, true).is_none());
        assert_eq!(r.reply(large, true).map(|h| h.lane()), Some(0));
        set.add(one.handle());
        assert_eq!(r.reply(large, true).map(|h| h.lane()), Some(1));
        assert_eq!(r.reply(large, false).map(|h| h.lane()), Some(0));
        assert_eq!(r.numbered(1).lane(), 1);
        assert_eq!(r.numbered(7).lane(), 0);
    }

    #[test]
    fn no_lanes_and_no_stub_once_the_session_ended() {
        let mut f = fake(true, 3, 3);
        let o = open(&mut f, 3, &|| true, |n, _| Ok(n));
        assert_eq!((o.lanes.len(), o.mechanism), (0, Mechanism::None));
        assert_eq!(o.why, [ENDED_FIRST]);
        assert!(!f.cancelled, "no forward was set up");
        // The first lane refused because the session ended: no stub either.
        let mut f = fake(true, 3, 3);
        let ended = std::cell::Cell::new(false);
        let o = open(
            &mut f,
            3,
            &|| ended.get(),
            |_, _| -> std::result::Result<u32, String> {
                ended.set(true);
                Err("closed before the agent answered".to_string())
            },
        );
        assert_eq!((o.lanes.len(), o.mechanism), (0, Mechanism::None));
        assert_eq!(o.why, [ENDED_FIRST]);
        // A later lane: the ones before stay.
        let mut f = fake(true, 3, 3);
        let ended = std::cell::Cell::new(false);
        let o = open(&mut f, 3, &|| ended.get(), |n, _| {
            ended.set(true);
            Ok(n)
        });
        assert_eq!((o.lanes, o.mechanism), (vec![1], Mechanism::Streamlocal));
    }
}
