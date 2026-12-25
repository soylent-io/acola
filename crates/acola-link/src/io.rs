//! A lane on threads (D14): a reader thread feeds [`Inbound`] and hands frames to the session, a
//! writer thread writes what [`Outbound`] lets go, and both share the outbound state.

use std::io::{Read, Write};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use acola_proto::Class;

use crate::codec::Encoder;
use crate::lane::{Config, Event, Inbound, Outbound};
use crate::sched::Job;
use crate::{Error, Result};

struct State {
    out: Outbound,
    /// The session will send nothing more: write what is queued, then close.
    closing: bool,
    /// The reader or the writer stopped. The peer's end of stream ends the session too: no ACK
    /// can come after it, so paced frames could not drain.
    stopped: bool,
    error: Option<String>,
}

struct Shared {
    state: Mutex<State>,
    /// Wakes the writer: a new job, an ACK, closing or stopping.
    cv: Condvar,
    /// Wakes who waits for room in a class: the writer cut a frame, a discard, or the stop.
    room: Condvar,
    start: Instant,
    lane: u32,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stop(&self, r: &Result<()>) {
        let mut s = self.lock();
        s.stopped = true;
        if let Err(e) = r {
            s.error.get_or_insert_with(|| e.to_string());
        }
        self.cv.notify_all();
        self.room.notify_all();
    }
}

/// Runs a lane thread's loop; a panic ends it like an error, so the lane stops, the writer closes
/// the stream and the peer sees its end instead of a lane that went silent.
fn guarded(what: &str, f: impl FnOnce() -> Result<()>) -> Result<()> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|p| Err(Error::Internal(crate::panicked(what, &*p))))
}

/// The session's side of a running lane; cheap to clone.
#[derive(Clone)]
pub struct Handle(Arc<Shared>);

impl Handle {
    /// Time since the lane started: the clock of its pacing.
    pub fn now(&self) -> Duration {
        self.0.start.elapsed()
    }

    pub fn send(&self, job: Job) {
        self.0.lock().out.send(job);
        self.0.cv.notify_all();
    }

    /// Drops the jobs queued in `class` that no frame has been cut from yet.
    pub fn discard(&self, class: Class) {
        self.0.lock().out.discard(class);
        self.0.cv.notify_all();
        self.0.room.notify_all();
    }

    /// Bytes queued in `class` and not cut into frames yet.
    pub fn queued(&self, class: Class) -> usize {
        self.0.lock().out.queued(class)
    }

    /// Waits until fewer than `limit` bytes are queued in `class`, the lane stops, or `timeout`
    /// passes; true when fewer than `limit` are queued. The writer wakes it as it cuts frames.
    pub fn wait_below(&self, class: Class, limit: usize, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        let mut s = self.0.lock();
        loop {
            if s.out.queued(class) < limit {
                return true;
            }
            let left = end.saturating_duration_since(Instant::now());
            if s.stopped || left.is_zero() {
                return false;
            }
            s = self
                .0
                .room
                .wait_timeout(s, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    /// The lane's number.
    pub fn lane(&self) -> u32 {
        self.0.lane
    }

    /// The lane has stopped: the peer closed it, or it failed.
    pub fn stopped(&self) -> bool {
        self.0.lock().stopped
    }

    /// Reads the outbound state, e.g. its statistics or estimates.
    pub fn with<T>(&self, f: impl FnOnce(&Outbound) -> T) -> T {
        f(&self.0.lock().out)
    }

    #[cfg(test)]
    pub(crate) fn with_mut<T>(&self, f: impl FnOnce(&mut Outbound) -> T) -> T {
        f(&mut self.0.lock().out)
    }

    /// Writes what is queued, then closes the lane's write side.
    pub fn close(&self) {
        self.0.lock().closing = true;
        self.0.cv.notify_all();
    }
}

/// A running lane.
pub struct Link {
    handle: Handle,
    reader: JoinHandle<Result<()>>,
    writer: JoinHandle<Result<()>>,
}

impl Link {
    /// Starts the lane over `reader` and `writer`; `frames` gets every frame but the lane's own
    /// (ACK, PING, PONG), on the reader thread. An error from `frames` ends the lane.
    pub fn start<R, W, F>(cfg: Config, mut reader: R, mut writer: W, mut frames: F) -> Result<Link>
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
        F: FnMut(&Handle, u8, &[u8]) -> Result<()> + Send + 'static,
    {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                out: Outbound::new(cfg),
                closing: false,
                stopped: false,
                error: None,
            }),
            cv: Condvar::new(),
            room: Condvar::new(),
            start: Instant::now(),
            lane: cfg.lane,
        });
        let handle = Handle(shared.clone());
        let mut inbound = Inbound::new(cfg.codec.measure)?;
        let mut enc = Encoder::new(cfg.codec)?;
        let h = handle.clone();
        let reader = std::thread::Builder::new()
            .name("acola-lane-read".into())
            .spawn(move || {
                let r = guarded("lane reader", || {
                    read_loop(&h, &mut inbound, &mut reader, &mut frames)
                });
                h.0.stop(&r);
                r
            })?;
        let h = handle.clone();
        let writer = std::thread::Builder::new()
            .name("acola-lane-write".into())
            .spawn(move || {
                let r = guarded("lane writer", || write_loop(&h.0, &mut enc, &mut writer));
                drop(writer);
                h.0.stop(&r);
                r
            })?;
        Ok(Link {
            handle,
            reader,
            writer,
        })
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// Both threads have ended: [`Link::join`] returns at once.
    pub fn finished(&self) -> bool {
        self.reader.is_finished() && self.writer.is_finished()
    }

    /// Waits for both threads: after [`Handle::close`] and the peer's end of the stream.
    pub fn join(self) -> Result<()> {
        let w = self
            .writer
            .join()
            .map_err(|_| Error::Internal("lane writer panicked".into()))?;
        let r = self
            .reader
            .join()
            .map_err(|_| Error::Internal("lane reader panicked".into()))?;
        w.and(r)
    }

    /// [`Link::join`] once both threads end, or `None` if they still run at `deadline`.
    pub fn join_until(self, deadline: Instant) -> Option<Result<()>> {
        while !self.finished() {
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Some(self.join())
    }

    /// The first error either thread stopped with.
    pub fn error(&self) -> Option<String> {
        self.handle.0.lock().error.clone()
    }
}

fn read_loop<R: Read, F>(
    h: &Handle,
    inbound: &mut Inbound,
    reader: &mut R,
    frames: &mut F,
) -> Result<()>
where
    F: FnMut(&Handle, u8, &[u8]) -> Result<()>,
{
    let mut buf = vec![0u8; 256 << 10];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        let fed = inbound.feed(&buf[..n], |e| match e {
            Event::Frame { ty, body } => frames(h, ty, body),
            Event::Control(c) => {
                h.0.lock().out.on_control(h.now(), c);
                Ok(())
            }
        })?;
        h.0.lock().out.received(h.now(), fed);
        h.0.cv.notify_all();
    }
}

/// Writes the frames the outbound state lets go. Bodies are compressed without the lock, so
/// the session and the reader are not held up meanwhile; this one thread encodes in the order
/// it cuts, so a zstd stream's order is the wire's.
fn write_loop<W: Write>(shared: &Shared, enc: &mut Encoder, writer: &mut W) -> Result<()> {
    let mut buf = Vec::new();
    loop {
        let mut s = shared.lock();
        loop {
            if s.stopped || (s.closing && s.out.is_idle()) {
                return Ok(());
            }
            let now = shared.start.elapsed();
            buf.clear();
            s.out.poll_control(now, &mut buf);
            while let Some(c) = s.out.next(now) {
                s.out.peer_rates_to(enc);
                drop(s);
                // The class shrank: wake who waits for room now, not after the batch's encoding.
                shared.room.notify_all();
                let e = enc.encode(c.piece.ty, &c.piece.body, c.raw, c.link, &mut buf)?;
                s = shared.lock();
                s.out.sent(now, &c, e);
            }
            let wake = s.out.finish(now);
            if !buf.is_empty() {
                break;
            }
            s = match wake {
                Some(t) => {
                    shared
                        .cv
                        .wait_timeout(s, t.saturating_sub(now).max(Duration::from_micros(50)))
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => shared.cv.wait(s).unwrap_or_else(|e| e.into_inner()),
            };
        }
        drop(s);
        writer.write_all(&buf)?;
        writer.flush()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec;
    use crate::sched::{DataOut, WDataOut};
    use acola_proto::{GetAttr, LocalMsg, Message, NodeRef, RemoteMsg};
    use std::sync::mpsc;

    /// Fixed codec estimates that make LZ4 pay at any link rate, so a pipe compresses too.
    fn cfg(local: bool) -> Config {
        let mut c = codec::Config {
            measure: false,
            ..Default::default()
        };
        c.start.lz4.compress = 1e15;
        c.start.lz4.decompress = 1e15;
        Config::new(local, c)
    }

    /// Two lanes joined by pipes: data and a demand request cross, and closing ends both.
    #[test]
    fn lanes_over_pipes() {
        let (r1, w1) = std::io::pipe().unwrap();
        let (r2, w2) = std::io::pipe().unwrap();
        let (tx, rx) = mpsc::channel();
        let remote = Link::start(cfg(false), r1, w2, move |h, ty, body| {
            match LocalMsg::decode(ty, body)? {
                LocalMsg::Data(d) => tx.send(d.bytes.len()).unwrap(),
                LocalMsg::Bye(_) => h.close(),
                m => return Err(Error::Peer(format!("unexpected {}", m.name()))),
            }
            Ok(())
        })
        .unwrap();
        let local = Link::start(cfg(true), r2, w1, |h, ty, body| {
            match RemoteMsg::decode(ty, body)? {
                RemoteMsg::GetAttr(g) => h.send(Job::data(DataOut {
                    req: Some(g.req),
                    node: g.node,
                    version: 1,
                    offset: 0,
                    eof: true,
                    raw: false,
                    bytes: b"fn main() {}\n".repeat(30_000),
                })),
                m => return Err(Error::Peer(format!("unexpected {}", m.name()))),
            }
            Ok(())
        })
        .unwrap();
        remote
            .handle()
            .send(Job::message(&RemoteMsg::GetAttr(GetAttr {
                req: 1,
                node: NodeRef(3),
            })));
        let mut got = 0;
        while got < 13 * 30_000 {
            got += rx.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        assert_eq!(got, 13 * 30_000);
        let l = local.handle();
        l.send(Job::message(&LocalMsg::Bye(acola_proto::Bye {})));
        l.close();
        remote.join().unwrap();
        local.join().unwrap();
        let wire: u64 = l.with(|o| o.stats().wire.iter().sum());
        assert!(
            wire < 13 * 30_000 / 10,
            "compressed: {wire} bytes on the wire"
        );
    }

    /// 4 MiB of WDATA that does not compress, so the window holds back as many bytes as it says.
    fn upload() -> Job {
        Job::wdata(WDataOut {
            content: 1,
            offset: 0,
            bytes: crate::bench::random(4 << 20, 7),
        })
    }

    #[test]
    fn wait_below_wakes_when_the_class_drains() {
        let (r1, w1) = std::io::pipe().unwrap();
        let (r2, w2) = std::io::pipe().unwrap();
        let remote = Link::start(cfg(false), r1, w2, |_, _, _| Ok(())).unwrap();
        let local = Link::start(cfg(true), r2, w1, |_, ty, body| {
            RemoteMsg::decode(ty, body)?;
            Ok(())
        })
        .unwrap();
        let h = remote.handle();
        h.send(upload());
        assert!(h.wait_below(Class::U4, 1 << 20, Duration::from_secs(10)));
        assert!(h.queued(Class::U4) < 1 << 20);
        assert!(h.wait_below(Class::U4, 1, Duration::from_secs(10)));
        h.close();
        remote.join().unwrap();
        local.join().unwrap();
    }

    #[test]
    fn wait_below_times_out_while_nobody_reads() {
        let (r, w) = std::io::pipe().unwrap();
        let (peer, w2) = std::io::pipe().unwrap();
        let link = Link::start(cfg(false), r, w2, |_, _, _| Ok(())).unwrap();
        let h = link.handle();
        h.send(upload());
        assert!(!h.wait_below(Class::U4, 1 << 20, Duration::from_millis(200)));
        // The lane stops with its input: the wait ends then, not at its timeout.
        drop(w);
        let start = Instant::now();
        assert!(!h.wait_below(Class::U4, 1 << 20, Duration::from_secs(30)));
        assert!(start.elapsed() < Duration::from_secs(10));
        drop(peer);
        let _ = link.join();
    }

    /// Waits up to 10 s for the lane to stop.
    fn stops(h: &Handle) -> bool {
        let end = Instant::now() + Duration::from_secs(10);
        while !h.stopped() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        h.stopped()
    }

    #[test]
    fn a_panic_in_the_frame_handler_stops_the_lane() {
        let (r, mut w) = std::io::pipe().unwrap();
        let (mut peer, w2) = std::io::pipe().unwrap();
        let link = Link::start(cfg(true), r, w2, |_, _, _| panic!("a bug")).unwrap();
        let mut frame = Vec::new();
        LocalMsg::Bye(acola_proto::Bye {})
            .encode_frame(&mut frame)
            .unwrap();
        w.write_all(&frame).unwrap();
        assert!(stops(&link.handle()), "the lane stopped");
        let error = link.error().unwrap_or_default();
        assert!(error.contains("lane reader panicked: a bug"), "{error}");
        // The writer closes its stream: the peer reads to its end.
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || tx.send(peer.read_to_end(&mut Vec::new()).is_ok()));
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true));
        assert!(link.join().is_err());
    }

    /// Panics on the first write.
    struct Panics;

    impl Write for Panics {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            panic!("a bug")
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_panicking_writer_stops_the_lane() {
        let (r, w) = std::io::pipe().unwrap();
        let link = Link::start(cfg(true), r, Panics, |_, _, _| Ok(())).unwrap();
        let h = link.handle();
        h.send(Job::message(&LocalMsg::Bye(acola_proto::Bye {})));
        assert!(stops(&h), "the lane stopped");
        let error = link.error().unwrap_or_default();
        assert!(error.contains("lane writer panicked: a bug"), "{error}");
        // The reader ends with its input.
        drop(w);
        assert!(link.join().is_err());
    }

    #[test]
    fn a_malformed_stream_ends_the_lane_with_an_error() {
        let (r, mut w) = std::io::pipe().unwrap();
        let (_r2, w2) = std::io::pipe().unwrap();
        let link = Link::start(cfg(true), r, w2, |_, _, _| Ok(())).unwrap();
        w.write_all(&[0xff; 12]).unwrap();
        drop(w);
        assert!(link.join().is_err());
    }
}
