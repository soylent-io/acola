//! The client's extra lanes (native-protocol D4, change ssh-lanes L4–L8): opened after the
//! agent's HELLO, closed and drained after EXIT, reported in `--stats`.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use acola_link::io::Link;
use acola_link::lanes::{self, Dial, LaneSet, Mechanism, Stream};
use acola_proto::{Class, Secret};

/// Makes the dial for the agent's lane socket, given its path.
pub type MakeDial = Box<dyn FnOnce(&str) -> Box<dyn Dial + Send> + Send>;

/// Starts a lane's link on a stream that has sent its CONNECT.
pub type StartLane = Arc<dyn Fn(u32, Stream) -> acola_link::Result<Link> + Send + Sync>;

/// What the opening thread hands back: the dial, for the end, and how the lanes run.
type Opening = (Box<dyn Dial + Send>, Mechanism, Vec<String>);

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
    dial: Mutex<Option<Box<dyn Dial + Send>>>,
    outcome: Mutex<Option<(Mechanism, Vec<String>)>>,
    /// The session has ended (EXIT or lost): no lane opens after it.
    ended: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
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
                (dial, opened.mechanism, opened.why)
            });
        match t {
            Ok(t) => *lock(&self.opener) = Some(t),
            Err(e) => {
                *lock(&self.outcome) = Some((Mechanism::None, vec![format!("a thread: {e}")]));
            }
        }
    }

    /// Sends CONNECT on `s`, starts the lane and waits for the agent's first frame.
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
            self.ended.load(Ordering::SeqCst)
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

    /// The session ended before the lanes could open.
    pub fn not_opened(&self) {
        *lock(&self.outcome) = Some((Mechanism::None, vec![lanes::ENDED_FIRST.into()]));
    }

    /// Ends the opening and waits for it; keeps the dial for [`Extra::end`].
    fn opened(&self) {
        self.ended.store(true, Ordering::SeqCst);
        let Some(t) = lock(&self.opener).take() else {
            return;
        };
        match t.join() {
            Ok((dial, m, why)) => {
                *lock(&self.dial) = Some(dial);
                *lock(&self.outcome) = Some((m, why));
            }
            Err(_) => {
                *lock(&self.outcome) = Some((Mechanism::None, vec!["opening panicked".into()]));
            }
        }
    }

    /// After EXIT: drops the pushes queued on the extra lanes and waits until each has reached
    /// its end, which the agent sends after its last result data; false when `give_up` said to
    /// stop. The lanes stay open meanwhile: their ACKs pace the agent's last data, and a lane
    /// whose peer closes stops sending.
    pub fn drain(&self, give_up: &mut dyn FnMut() -> bool) -> bool {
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
            let (sent, received) = j
                .link
                .handle()
                .with(|o| (o.stats().wire, o.received_bytes()));
            lanes.push((j.lane, sent, received));
            while !j.link.finished() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            if let Some(c) = &mut j.child {
                let _ = c.kill();
                let _ = c.wait();
            }
            if j.link.finished() {
                let _ = j.link.join();
            }
        }
        if let Some(mut d) = lock(&self.dial).take() {
            d.cancel();
        }
        let (mechanism, why) = lock(&self.outcome).take()?;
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
        let mut out = vec![match (self.mechanism, self.why.is_empty()) {
            (Mechanism::None, _) => format!("lanes: 1 ({})", self.why.join("; ")),
            (m, true) => format!("lanes: {} over {}", self.lanes.len() + 1, m.name()),
            (m, false) => format!(
                "lanes: {} over {} ({})",
                self.lanes.len() + 1,
                m.name(),
                self.why.join("; ")
            ),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_lines() {
        let mut sent = [0; Class::ALL.len()];
        sent[Class::C4 as usize] = 2_500_000;
        sent[Class::C0 as usize] = 1_000;
        let r = Report {
            mechanism: Mechanism::Stub,
            why: vec!["streamlocal: closed before the agent answered".into()],
            lanes: vec![(1, sent, 40_000_000), (2, [0; 11], 0)],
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
            lanes: vec![(1, [0; 11], 0)],
        };
        assert_eq!(plain.lines()[0], "lanes: 2 over streamlocal");
    }
}
