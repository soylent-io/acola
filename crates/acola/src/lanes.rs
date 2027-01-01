//! The client's extra lanes (native-protocol D4, change ssh-lanes L4–L8): opened after the
//! agent's HELLO, closed and drained after EXIT, reported in `--stats`.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use acola_link::io::Link;
use acola_link::lanes::{self, Dial, LaneSet, Mechanism, Stream};
use acola_proto::{Class, Secret};

use crate::session::lock;

/// Makes the dial for the agent's lane socket, given its path.
pub type MakeDial = Box<dyn FnOnce(&str) -> Box<dyn Dial + Send> + Send>;

/// Starts a lane's link on a stream that has sent its CONNECT.
pub type StartLane = Arc<dyn Fn(u32, Stream) -> acola_link::Result<Link> + Send + Sync>;

/// How the opening went: the dial, kept for the end, how the lanes run, and why not otherwise.
type Opening = (Option<Box<dyn Dial + Send>>, Mechanism, Vec<String>);

/// One extra lane that came up.
struct Joined {
    lane: u32,
    link: Link,
    /// The stub's ssh process.
    child: Option<std::process::Child>,
}

/// What `--stats` says of the extra lanes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub mechanism: Mechanism,
    /// Why the mechanisms before it did not run.
    pub why: Vec<String>,
    /// Per extra lane: its number, wire bytes sent per class, and bytes received.
    pub lanes: Vec<(u32, [u64; Class::ALL.len()], u64)>,
}

#[derive(Default)]
pub struct Extra {
    pub set: LaneSet,
    links: Mutex<Vec<Joined>>,
    opener: Mutex<Option<JoinHandle<Opening>>>,
    outcome: Mutex<Option<Opening>>,
    /// The session has ended (EXIT or lost): no lane opens after it.
    ended: AtomicBool,
    /// The results are not waited for: a lane still joining is given up.
    abandoned: AtomicBool,
}

impl Extra {
    /// Opens `extra` lanes to the agent's socket on a thread of its own; each lane takes part
    /// in routing as soon as it is up.
    pub fn open(
        self: &Arc<Self>,
        make: MakeDial,
        socket: String,
        token: Secret<32>,
        extra: u32,
        start: StartLane,
    ) {
        let me = self.clone();
        let t = std::thread::Builder::new()
            .name("acola-lanes".into())
            .spawn(move || {
                let mut dial = make(&socket);
                let ended = || me.ended.load(Ordering::SeqCst);
                let opened = lanes::open(&mut *dial, extra, &ended, |n, s| {
                    me.join(n, s, &token, &start)
                });
                (Some(dial), opened.mechanism, opened.why)
            });
        match t {
            Ok(t) => *lock(&self.opener) = Some(t),
            Err(e) => {
                *lock(&self.outcome) =
                    Some((None, Mechanism::None, vec![format!("a thread: {e}")]));
            }
        }
    }

    /// Sends CONNECT on `s`, starts the lane and waits for the agent's first frame, also after
    /// EXIT: the agent may have joined the lane and sent results on it. One it did not join, it
    /// closes.
    fn join(
        &self,
        n: u32,
        mut s: Stream,
        token: &Secret<32>,
        start: &StartLane,
    ) -> Result<(), String> {
        let child = s.child.take();
        let stop = |mut child: Option<std::process::Child>, why: String| {
            if let Some(c) = &mut child {
                let _ = c.kill();
                let _ = c.wait();
            }
            Err(why)
        };
        if let Err(e) = s.writer.write_all(&lanes::connect_frame(n, token)) {
            return stop(child, closed(e));
        }
        let link = match start(n, s) {
            Ok(l) => l,
            Err(e) => return stop(child, e.to_string()),
        };
        let h = link.handle();
        if !lanes::first_frame(&h, lanes::FIRST_FRAME, &|| {
            self.abandoned.load(Ordering::SeqCst)
        }) {
            h.close();
            let why = match link.error() {
                Some(e) => e,
                None if h.stopped() => CLOSED.into(),
                None if self.ended.load(Ordering::SeqCst) => lanes::ENDED_FIRST.into(),
                None => format!("no answer in {} s", lanes::FIRST_FRAME.as_secs()),
            };
            return stop(child, why);
        }
        self.set.add(h);
        lock(&self.links).push(Joined {
            lane: n,
            link,
            child,
        });
        Ok(())
    }

    /// An extra lane failed: its error. One the agent closed is not a failure.
    pub fn failed(&self) -> Option<String> {
        lock(&self.links)
            .iter()
            .find_map(|j| j.link.error().map(|e| format!("lane {}: {e}", j.lane)))
    }

    /// The lanes asked for did not open, for `why`.
    pub fn not_opened(&self, why: &str) {
        *lock(&self.outcome) = Some((None, Mechanism::None, vec![why.into()]));
    }

    /// Ends the opening, giving up a lane still joining, and waits for it; keeps the dial for
    /// [`Extra::end`].
    fn opened(&self) {
        self.ended.store(true, Ordering::SeqCst);
        self.abandoned.store(true, Ordering::SeqCst);
        let Some(t) = lock(&self.opener).take() else {
            return;
        };
        let o = t
            .join()
            .unwrap_or_else(|_| (None, Mechanism::None, vec!["opening panicked".into()]));
        *lock(&self.outcome) = Some(o);
    }

    /// After EXIT: drops the pushes queued on the extra lanes and waits until each has reached
    /// its end, which the agent sends after its last result data; false when `give_up` said to
    /// stop. The lanes stay open meanwhile: their ACKs pace the agent's last data, and a lane
    /// whose peer closes stops sending.
    pub fn drain(&self, give_up: &mut dyn FnMut() -> bool) -> bool {
        self.ended.store(true, Ordering::SeqCst);
        while lock(&self.opener)
            .as_ref()
            .is_some_and(|t| !t.is_finished())
        {
            if give_up() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        self.opened();
        for h in self.set.handles() {
            h.discard(Class::C4);
            h.discard(Class::C5);
        }
        loop {
            // A lane stops once its reader has handled the last frame before the end.
            if self.set.handles().iter().all(|h| h.stopped()) {
                return true;
            }
            if give_up() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Ends the lanes: closes them, waits up to `wait` for their threads, stops stubs and
    /// removes the forward. Returns what `--stats` reports, or none without lanes asked for.
    pub fn end(&self, wait: Duration) -> Option<Report> {
        self.opened();
        self.set.close();
        let links = std::mem::take(&mut *lock(&self.links));
        let until = Instant::now() + wait;
        let mut lanes = Vec::new();
        for mut j in links {
            let h = j.link.handle();
            let _ = j.link.join_until(until);
            if let Some(c) = &mut j.child {
                let _ = c.kill();
                let _ = c.wait();
            }
            let (sent, received) = h.with(|o| (o.stats().wire, o.received_bytes()));
            lanes.push((j.lane, sent, received));
        }
        let (dial, mechanism, why) = lock(&self.outcome).take()?;
        if let Some(mut d) = dial {
            d.cancel();
        }
        Some(Report {
            mechanism,
            why,
            lanes,
        })
    }
}

impl Report {
    /// The `--stats` lines: how the lanes ran, then a line per extra lane.
    pub fn lines(&self) -> Vec<String> {
        let why = match self.why.is_empty() {
            true => String::new(),
            false => format!(" ({})", self.why.join("; ")),
        };
        let mut out = vec![match self.mechanism {
            Mechanism::None => format!("lanes: 1{why}"),
            m => format!("lanes: {} over {}{why}", self.lanes.len() + 1, m.name()),
        }];
        for (n, sent, received) in &self.lanes {
            let classes: Vec<String> = Class::ALL
                .iter()
                .filter(|&&c| sent[c as usize] > 0)
                .map(|&c| format!("{} {}", c.name(), mb(sent[c as usize])))
                .collect();
            let sent = match classes.is_empty() {
                true => "nothing".to_string(),
                false => classes.join(", "),
            };
            out.push(format!("lane {n}: sent {sent}; received {}", mb(*received)));
        }
        out
    }
}

const CLOSED: &str = "closed before the agent answered";

/// Why a lane failed as it sent CONNECT: a closed one says so.
fn closed(e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset => CLOSED.into(),
        _ => e.to_string(),
    }
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

// On socket pairs.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc;

    /// The agent's ends of the lanes go to the test, which leaves them unanswered.
    struct Silent(mpsc::Sender<UnixStream>);

    impl Dial for Silent {
        fn forward(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn streamlocal(&mut self) -> std::io::Result<Stream> {
            let (a, b) = UnixStream::pair()?;
            let _ = self.0.send(b);
            Stream::socket(a)
        }
        fn stub(&mut self) -> std::io::Result<Stream> {
            panic!("the stub was tried");
        }
        fn cancel(&mut self) {}
    }

    /// Two lanes opening, and the first one's connection.
    fn opening() -> (Arc<Extra>, UnixStream) {
        let (tx, rx) = mpsc::channel();
        let extra = Arc::new(Extra::default());
        extra.open(
            Box::new(move |_: &str| Box::new(Silent(tx)) as Box<dyn Dial + Send>),
            String::new(),
            Secret([1; 32]),
            2,
            Arc::new(|n, s: Stream| {
                let cfg = acola_link::lane::Config {
                    lane: n,
                    ..acola_link::lane::Config::new(true, acola_link::codec::Config::default())
                };
                Link::start(cfg, s.reader, s.writer, |_, _, _| Ok(()))
            }),
        );
        let conn = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        (extra, conn)
    }

    fn assert_none(extra: &Extra) {
        let r = extra.end(Duration::ZERO).unwrap();
        assert_eq!(r.mechanism, Mechanism::None);
        assert_eq!(r.why, [lanes::ENDED_FIRST]);
    }

    #[test]
    fn no_lanes_after_the_session_ended() {
        let (extra, conn) = opening();
        std::thread::scope(|s| {
            let drained = s.spawn(|| extra.drain(&mut || false));
            while !extra.ended.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            // The agent closes the lane it did not join: the client does not try the stub.
            drop(conn);
            assert!(drained.join().unwrap());
        });
        assert_none(&extra);
    }

    #[test]
    fn a_joining_lane_is_given_up_when_told() {
        let (extra, _conn) = opening();
        assert!(!extra.drain(&mut || true));
        let started = Instant::now();
        assert_none(&extra);
        assert!(started.elapsed() < lanes::FIRST_FRAME / 2);
    }

    #[test]
    fn stats_lines() {
        let mut sent = [0; Class::ALL.len()];
        sent[Class::C4 as usize] = 2_500_000;
        sent[Class::C0 as usize] = 1_000;
        let r = Report {
            mechanism: Mechanism::Stub,
            why: vec!["streamlocal: closed before the agent answered".into()],
            lanes: vec![(1, sent, 40_000_000), (2, [0; Class::ALL.len()], 0)],
        };
        assert_eq!(
            r.lines(),
            [
                "lanes: 3 over stub (streamlocal: closed before the agent answered)",
                "lane 1: sent C0 0.0 MB, C4 2.5 MB; received 40.0 MB",
                "lane 2: sent nothing; received 0.0 MB",
            ]
        );
        let none = Report {
            mechanism: Mechanism::None,
            why: vec!["streamlocal: x".into(), "stub: y".into()],
            lanes: vec![],
        };
        assert_eq!(none.lines(), ["lanes: 1 (streamlocal: x; stub: y)"]);
        let plain = Report {
            mechanism: Mechanism::Streamlocal,
            why: vec![],
            lanes: vec![(1, [0; Class::ALL.len()], 0)],
        };
        assert_eq!(plain.lines()[0], "lanes: 2 over streamlocal");
    }
}
