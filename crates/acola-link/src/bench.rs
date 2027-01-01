//! `acola bench-link HOST` (task 3.5): demand round trips while bulk data fills the link in each
//! direction, against the idle round trip and ssh's own single-stream rate.
//!
//! The local side starts `acola-agent --bench-link` and drives phases with RUN; the agent sends a
//! GETATTR every 100 ms, the local side answers with ATTR at once, and the agent times the round
//! trips and reports them in EXIT. Bulk is pushed DATA (C4) to the host, or result data (U4) from
//! it, of random bytes. ssh's rate is measured on sessions of their own that only copy bytes.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use acola_proto::hello::{OFFER, cpu};
use acola_proto::{
    Attr, AttrReply, Bye, Class, Exit, GetAttr, HelloHead, Kind, LocalHello, LocalMsg, Message,
    NodeRef, RemoteHello, RemoteMsg, Run, Secret, Stat,
};

use crate::codec;
use crate::io::{Handle, Link};
use crate::lane::Config;
use crate::sched::{DataOut, Job, WDataOut};
use crate::ssh::{Launcher, Terminal};
use crate::words;
use crate::{Error, Result};

const CHUNK: usize = 1 << 20;
/// Bulk kept queued while a phase pushes.
const QUEUED: usize = 4 * CHUNK;

/// Phase lengths.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Each bulk phase, and each ssh rate measurement.
    pub secs: f64,
    /// The idle phase.
    pub idle_secs: f64,
    /// Round trips and rates count from this long into a phase, at most half of it.
    pub warm: f64,
    /// Time between demand requests.
    pub every: Duration,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            secs: 30.0,
            idle_secs: 10.0,
            warm: 3.0,
            every: Duration::from_millis(100),
        }
    }
}

/// Demand round trips of one phase.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rtts {
    pub n: u64,
    pub p50: Duration,
    pub p95: Duration,
    pub max: Duration,
}

impl Rtts {
    fn of(mut v: Vec<Duration>) -> Rtts {
        v.sort();
        let at = |q: f64| {
            v.get(((v.len() as f64 - 1.0) * q).round() as usize)
                .copied()
                .unwrap_or_default()
        };
        Rtts {
            n: v.len() as u64,
            p50: at(0.5),
            p95: at(0.95),
            max: v.last().copied().unwrap_or_default(),
        }
    }

    fn stats(&self) -> Vec<(&'static str, u64)> {
        vec![
            ("rtt_n", self.n),
            ("rtt_p50_us", self.p50.as_micros() as u64),
            ("rtt_p95_us", self.p95.as_micros() as u64),
            ("rtt_max_us", self.max.as_micros() as u64),
        ]
    }

    fn from_stats(s: &HashMap<String, u64>) -> Rtts {
        let us = |k: &str| Duration::from_micros(s.get(k).copied().unwrap_or(0));
        Rtts {
            n: s.get("rtt_n").copied().unwrap_or(0),
            p50: us("rtt_p50_us"),
            p95: us("rtt_p95_us"),
            max: us("rtt_max_us"),
        }
    }
}

/// One phase's result.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Phase {
    pub rtts: Rtts,
    /// Bulk bytes per second delivered, 0 in the idle phase.
    pub rate: f64,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    /// From starting the session to the agent's HELLO.
    pub hello: Duration,
    pub cipher: Option<String>,
    pub ssh_version: Option<String>,
    pub host_aes: bool,
    pub idle: Phase,
    pub down: Phase,
    pub up: Phase,
    /// ssh's single-stream rates, bytes per second.
    pub ssh_down: f64,
    pub ssh_up: f64,
    /// CPU seconds per GB through the lane: the local ssh master and the host's sshd.
    pub ssh_cpu_per_gb: Option<f64>,
    pub sshd_cpu_per_gb: Option<f64>,
    /// The lane's own estimates at the end (local → remote).
    pub link_rtt: Option<Duration>,
    pub link_rate: Option<f64>,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// Bytes per second; 0 over no time.
fn per_sec(bytes: f64, secs: f64) -> f64 {
    if secs > 0.0 { bytes / secs } else { 0.0 }
}

/// Reads `r` to its end: the bytes read, and when the first came.
fn count(mut r: impl Read) -> std::io::Result<(u64, Option<Instant>)> {
    let mut buf = vec![0u8; 256 << 10];
    let mut first = None;
    let mut n = 0u64;
    loop {
        let k = r.read(&mut buf)?;
        if k == 0 {
            return Ok((n, first));
        }
        first.get_or_insert_with(Instant::now);
        n += k as u64;
    }
}

impl Report {
    /// The tree-transport scenarios' checks: demand round trips under bulk within the idle round
    /// trip + 20 ms, round trips under a push within 1.2 × idle, and bulk rates at least 90% of
    /// ssh's.
    pub fn verdicts(&self) -> Vec<(String, bool)> {
        let idle = self.idle.rtts.p50;
        let mut v = vec![];
        for (name, p, ssh) in [
            ("down", &self.down, self.ssh_down),
            ("up", &self.up, self.ssh_up),
        ] {
            v.push((
                format!(
                    "{name}: demand p95 {:.1} ms ≤ idle {:.1} ms + 20 ms",
                    ms(p.rtts.p95),
                    ms(idle)
                ),
                p.rtts.p95 <= idle + Duration::from_millis(20),
            ));
            v.push((
                format!(
                    "{name}: rate {:.2} MB/s ≥ 90% of ssh's {:.2} MB/s",
                    p.rate / 1e6,
                    ssh / 1e6
                ),
                ssh > 0.0 && p.rate >= 0.9 * ssh,
            ));
        }
        v.push((
            format!(
                "down: demand p50 {:.1} ms ≤ 1.2 × idle",
                ms(self.down.rtts.p50)
            ),
            self.down.rtts.p50.as_secs_f64() <= 1.2 * idle.as_secs_f64(),
        ));
        v
    }

    pub fn print(&self, out: &mut impl Write) -> std::io::Result<()> {
        writeln!(out, "agent HELLO after {:.0} ms", ms(self.hello))?;
        writeln!(
            out,
            "ssh: {}",
            self.ssh_version
                .as_deref()
                .unwrap_or("none (connect command)")
        )?;
        writeln!(
            out,
            "cipher: {}",
            self.cipher.as_deref().unwrap_or("unknown")
        )?;
        writeln!(
            out,
            "build host AES instructions: {}",
            if self.host_aes { "yes" } else { "no" }
        )?;
        if let (Some(a), Some(b)) = (self.ssh_cpu_per_gb, self.sshd_cpu_per_gb) {
            writeln!(out, "CPU per GB: ssh {a:.2} s, sshd {b:.2} s")?;
        }
        if let (Some(r), Some(b)) = (self.link_rtt, self.link_rate) {
            writeln!(
                out,
                "lane estimates: RTT {:.1} ms, rate {:.2} MB/s",
                ms(r),
                b / 1e6
            )?;
        }
        writeln!(
            out,
            "ssh single stream: down {:.2} MB/s, up {:.2} MB/s",
            self.ssh_down / 1e6,
            self.ssh_up / 1e6
        )?;
        writeln!(
            out,
            "{:<6} {:>6} {:>9} {:>9} {:>9} {:>10}",
            "phase", "n", "p50 ms", "p95 ms", "max ms", "MB/s"
        )?;
        for (name, p) in [("idle", &self.idle), ("down", &self.down), ("up", &self.up)] {
            writeln!(
                out,
                "{name:<6} {:>6} {:>9.1} {:>9.1} {:>9.1} {:>10.2}",
                p.rtts.n,
                ms(p.rtts.p50),
                ms(p.rtts.p95),
                ms(p.rtts.max),
                p.rate / 1e6
            )?;
        }
        for (what, ok) in self.verdicts() {
            writeln!(out, "{} {what}", if ok { "ok  " } else { "FAIL" })?;
        }
        Ok(())
    }
}

pub(crate) fn random(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let mut v = Vec::with_capacity(n + 8);
    while v.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.extend_from_slice(&x.to_le_bytes());
    }
    v.truncate(n);
    v
}

fn attr() -> Attr<'static> {
    Attr {
        kind: Kind::Dir,
        mode: 0o755,
        size: 0,
        mtime: 0,
        ctime: 0,
        nlink: 2,
        birth: None,
        target: &[],
    }
}

fn lane(local: bool) -> Config {
    Config::new(local, codec::Config::default())
}

/// Bytes counted inside a phase's measuring window.
#[derive(Default)]
struct Window {
    from: Mutex<Option<Instant>>,
    bytes: AtomicU64,
}

impl Window {
    fn open(&self, at: Instant) {
        *self.from.lock().unwrap() = Some(at);
        self.bytes.store(0, Ordering::SeqCst);
    }

    fn add(&self, n: usize) {
        if self
            .from
            .lock()
            .unwrap()
            .is_some_and(|f| Instant::now() >= f)
        {
            self.bytes.fetch_add(n as u64, Ordering::SeqCst);
        }
    }

    /// Bytes per second from the window's start to now, and closes it.
    fn close(&self) -> f64 {
        let from = self.from.lock().unwrap().take();
        let secs = from.map_or(0.0, |f| f.elapsed().as_secs_f64());
        per_sec(self.bytes.load(Ordering::SeqCst) as f64, secs)
    }
}

// ---- the agent's side ----

enum AgentEvent {
    Run(String, f64, f64, Duration),
    Bye,
}

#[derive(Default)]
struct AgentShared {
    sent: Mutex<HashMap<u64, Instant>>,
    rtts: Mutex<Vec<(Instant, Duration)>>,
    data: Window,
}

/// The longest time any bench argument may name: a day. Longer values would overflow `Duration`.
pub const MAX_SECS: f64 = 86_400.0;

/// Seconds from text: finite, `0..=MAX_SECS`.
fn secs(s: &str) -> Option<f64> {
    s.parse::<f64>()
        .ok()
        .filter(|v| (0.0..=MAX_SECS).contains(v))
}

/// A bench duration from the command line: as [`secs`], above zero.
pub fn secs_arg(s: &str) -> Option<f64> {
    secs(s).filter(|v| *v > 0.0)
}

/// A `Duration` of `s` seconds, clamped to `0..=MAX_SECS` plus a minute (room for the wait
/// that follows the longest phase); NaN is zero.
fn dur(s: f64) -> Duration {
    Duration::try_from_secs_f64(s.clamp(0.0, MAX_SECS + 60.0)).unwrap_or(Duration::ZERO)
}

/// The arguments of the RUN that starts a bench phase: name, seconds, warm-up seconds, request
/// interval. A peer that sends a value above `MAX_SECS`, NaN or a negative number gets an error.
fn run_args(run: &Run) -> Result<(String, f64, f64, Duration)> {
    let word = |i: usize| {
        run.argv
            .get(i)
            .map(|w| String::from_utf8_lossy(w).into_owned())
            .ok_or_else(|| Error::Peer(format!("RUN without argument {i}")))
    };
    let num = |i: usize| {
        let w = word(i)?;
        secs(&w).ok_or_else(|| Error::Peer(format!("RUN argument {i}: `{w}`")))
    };
    Ok((word(0)?, num(1)?, num(2)?, dur(num(3)?.max(0.001))))
}

/// `acola-agent --bench-link`: the host's end, on stdin and stdout.
pub fn agent<R: Read + Send + 'static, W: Write + Send + 'static>(r: R, w: W) -> Result<()> {
    let shared = Arc::new(AgentShared::default());
    let (tx, rx) = mpsc::channel();
    let s = shared.clone();
    let link = Link::start(lane(false), r, w, move |h, ty, body| {
        agent_frame(h, &s, &tx, ty, body)
    })?;
    let h = link.handle();
    let sshd = sshd_cpu();
    let random = random(CHUNK, 0x5eed);
    while let Ok(ev) = rx.recv() {
        match ev {
            AgentEvent::Run(phase, secs, warm, every) => {
                let mut list = agent_phase(&h, &shared, &phase, secs, warm, every, &random);
                if let (Some(a), Some(b)) = (sshd, sshd_cpu()) {
                    list.push(("sshd_cpu_ns", b.saturating_sub(a)));
                }
                let stats = list
                    .iter()
                    .map(|&(k, value)| Stat {
                        name: k.as_bytes(),
                        value,
                    })
                    .collect();
                h.send(Job::message(&RemoteMsg::Exit(Exit {
                    code: Some(0),
                    signal: None,
                    stats,
                    cache: None,
                    waits: None,
                })));
            }
            AgentEvent::Bye => break,
        }
    }
    h.close();
    link.join()
}

fn agent_frame(
    h: &Handle,
    s: &AgentShared,
    tx: &Sender<AgentEvent>,
    ty: u8,
    body: &[u8],
) -> Result<()> {
    match LocalMsg::decode(ty, body)? {
        LocalMsg::Hello(hello) => {
            acola_proto::hello::settle::<RemoteMsg>(&hello.head, hello.decodes)?;
            h.send(Job::message(&RemoteMsg::Hello(RemoteHello {
                head: HelloHead::ours(OFFER),
                system: std::env::consts::OS.as_bytes(),
                arch: std::env::consts::ARCH.as_bytes(),
                cpu: if crate::cipher::cpu_has_aes() {
                    cpu::AES
                } else {
                    0
                },
                cache: None,
                staging_free: 0,
                lane_token: None,
                decodes: acola_proto::hello::decodes::<LocalMsg>(),
                lane_socket: None,
                time: None,
            })));
        }
        LocalMsg::Run(run) => {
            let (phase, secs, warm, every) = run_args(&run)?;
            let _ = tx.send(AgentEvent::Run(phase, secs, warm, every));
        }
        LocalMsg::Attr(a) => {
            if let Some(t) = s.sent.lock().unwrap().remove(&a.req) {
                s.rtts.lock().unwrap().push((t, t.elapsed()));
            }
        }
        LocalMsg::Data(d) => s.data.add(d.bytes.len()),
        LocalMsg::Bye(_) => {
            let _ = tx.send(AgentEvent::Bye);
        }
        m => return Err(Error::Peer(format!("unexpected {}", m.name()))),
    }
    Ok(())
}

fn agent_phase(
    h: &Handle,
    s: &AgentShared,
    phase: &str,
    secs: f64,
    warm: f64,
    every: Duration,
    random: &[u8],
) -> Vec<(&'static str, u64)> {
    let start = Instant::now();
    let end = start + dur(secs);
    let from = start + dur(warm);
    s.rtts.lock().unwrap().clear();
    s.data.open(from);
    let upload = phase == "up";
    let mut next = start;
    let mut req = 0u64;
    let mut content = 0u64;
    while Instant::now() < end {
        let now = Instant::now();
        if now >= next {
            next += every;
            req += 1;
            s.sent.lock().unwrap().insert(req, now);
            h.send(Job::message(&RemoteMsg::GetAttr(GetAttr {
                req,
                node: NodeRef(1),
            })));
        }
        while upload && h.queued(Class::U4) < QUEUED {
            content += 1;
            h.send(Job::wdata(WDataOut {
                content,
                offset: 0,
                bytes: random.to_vec(),
            }));
        }
        std::thread::sleep(
            Duration::from_millis(2).min(next.saturating_duration_since(Instant::now())),
        );
    }
    if upload {
        h.discard(Class::U4);
    }
    let rate = s.data.close();
    // Replies still in flight count if they come within a second.
    let deadline = Instant::now() + Duration::from_secs(1);
    while !s.sent.lock().unwrap().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    s.sent.lock().unwrap().clear();
    let rtts: Vec<Duration> = s
        .rtts
        .lock()
        .unwrap()
        .iter()
        .filter(|(t, _)| *t >= from)
        .map(|r| r.1)
        .collect();
    let mut stats = Rtts::of(rtts).stats();
    stats.push(("rate", rate as u64));
    stats
}

/// CPU time of the sshd process serving this session, in nanoseconds: the nearest ancestor whose
/// name starts with `sshd`. Linux only.
fn sshd_cpu() -> Option<u64> {
    let mut pid = proc_stat(std::process::id())?.parent;
    for _ in 0..4 {
        let s = proc_stat(pid)?;
        if s.comm.starts_with("sshd") {
            return Some(s.cpu_ns);
        }
        pid = s.parent;
    }
    None
}

struct ProcStat {
    comm: String,
    parent: u32,
    /// User and system time.
    cpu_ns: u64,
}

/// `/proc/<pid>/stat` (Linux).
fn proc_stat(pid: u32) -> Option<ProcStat> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (head, rest) = stat.rsplit_once(") ")?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    Some(ProcStat {
        comm: head.split_once(" (")?.1.to_string(),
        parent: f.get(1)?.parse().ok()?,
        cpu_ns: ticks * (1_000_000_000 / 100), // USER_HZ
    })
}

/// `acola-agent --bench-sink`: counts stdin until it ends, then prints bytes and nanoseconds from
/// the first byte.
pub fn sink(r: impl Read, mut w: impl Write) -> std::io::Result<()> {
    let (n, first) = count(r)?;
    writeln!(w, "{n} {}", first.map_or(0, |f| f.elapsed().as_nanos()))
}

/// `acola-agent --bench-source SECS`: writes random bytes for SECS seconds.
pub fn source(secs: f64, mut w: impl Write) -> std::io::Result<()> {
    let block = random(256 << 10, 0xb10c);
    let end = Instant::now() + dur(secs);
    while Instant::now() < end {
        w.write_all(&block)?;
    }
    w.flush()
}

// ---- the local side ----

enum LocalEvent {
    Hello { aes: bool },
    Exit(HashMap<String, u64>),
}

struct LocalShared {
    wdata: Window,
    tx: Sender<LocalEvent>,
}

fn local_frame(h: &Handle, s: &LocalShared, ty: u8, body: &[u8]) -> Result<()> {
    match RemoteMsg::decode(ty, body)? {
        RemoteMsg::Hello(hello) => {
            acola_proto::hello::settle::<LocalMsg>(&hello.head, hello.decodes)?;
            let _ = s.tx.send(LocalEvent::Hello {
                aes: hello.cpu & cpu::AES != 0,
            });
        }
        RemoteMsg::GetAttr(g) => h.send(Job::message(&LocalMsg::Attr(AttrReply {
            req: g.req,
            node: g.node,
            attr: attr(),
        }))),
        RemoteMsg::WData(w) => s.wdata.add(w.bytes.len()),
        RemoteMsg::Exit(e) => {
            let stats = e
                .stats
                .iter()
                .map(|s| (String::from_utf8_lossy(s.name).into_owned(), s.value))
                .collect();
            let _ = s.tx.send(LocalEvent::Exit(stats));
        }
        m => return Err(Error::Peer(format!("unexpected {}", m.name()))),
    }
    Ok(())
}

fn wait<T>(rx: &Receiver<T>, link: &Link, what: &str, secs: f64) -> Result<T> {
    rx.recv_timeout(dur(secs)).map_err(|_| {
        Error::Peer(match link.error() {
            Some(e) => format!("waiting for {what}: {e}"),
            None => format!("{what} did not come within {secs} s"),
        })
    })
}

/// Keeps C4 full of pushed data until stopped.
struct Pusher {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Pusher {
    fn start(h: &Handle, random: &Arc<Vec<u8>>) -> Pusher {
        let stop = Arc::new(AtomicBool::new(false));
        let (h, random, flag) = (h.clone(), random.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let mut node = 1u64;
            while !flag.load(Ordering::SeqCst) {
                while h.queued(Class::C4) < QUEUED {
                    node += 1;
                    h.send(Job::data(DataOut {
                        req: None,
                        node: NodeRef(node),
                        version: 1,
                        offset: 0,
                        eof: true,
                        raw: true,
                        bytes: random.to_vec(),
                    }));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        Pusher {
            stop,
            thread: Some(thread),
        }
    }

    /// Returns once the thread queues nothing more.
    fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Pusher {
    /// An early return ends the thread too, without waiting for it.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Runs the phases over a lane already started on `r` and `w` (the agent's stdout and stdin).
pub fn drive<R: Read + Send + 'static, W: Write + Send + 'static>(
    r: R,
    w: W,
    opt: &Options,
    started: Instant,
    on_hello: impl FnOnce(),
) -> Result<(Report, Link)> {
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(LocalShared {
        wdata: Window::default(),
        tx,
    });
    let s = shared.clone();
    let link = Link::start(lane(true), r, w, move |h, ty, body| {
        local_frame(h, &s, ty, body)
    })?;
    let h = link.handle();
    h.send(Job::message(&LocalMsg::Hello(LocalHello {
        head: HelloHead::ours(OFFER),
        session_token: Secret::default(),
        tree_id: [0; 16],
        cache_key: Secret::default(),
        root: NodeRef(1),
        root_attr: attr(),
        journal: None,
        decodes: acola_proto::hello::decodes::<RemoteMsg>(),
        store_size: None,
        fuse_queues: None,
        lanes: None,
    })));
    let mut report = Report::default();
    match wait(&rx, &link, "the agent's HELLO", 60.0)? {
        LocalEvent::Hello { aes } => {
            report.hello = started.elapsed();
            report.host_aes = aes;
            on_hello();
        }
        LocalEvent::Exit(_) => return Err(Error::Peer("EXIT before HELLO".into())),
    }
    let random = Arc::new(random(CHUNK, 0xda7a));
    let mut phases = [
        ("idle", opt.idle_secs, Phase::default()),
        ("down", opt.secs, Phase::default()),
        ("up", opt.secs, Phase::default()),
    ];
    for (name, secs, phase) in &mut phases {
        let (name, secs) = (*name, *secs);
        let run_at = Instant::now();
        let warm = opt.warm.min(secs / 2.0);
        shared.wdata.open(run_at + dur(warm));
        let pusher = (name == "down").then(|| Pusher::start(&h, &random));
        let argv: Vec<String> = vec![
            name.into(),
            secs.to_string(),
            warm.to_string(),
            opt.every.as_secs_f64().to_string(),
        ];
        h.send(Job::message(&LocalMsg::Run(Run {
            argv: argv.iter().map(|a| a.as_bytes()).collect(),
            cwd: NodeRef(1),
            env: vec![],
            umask: None,
            log_waits: None,
            git_index: None,
            same_path: None,
            same_path_explicit: None,
            host_overlay: None,
            overlay_explicit: None,
            outputs: None,
            pull_files: None,
            overlay: None,
            output_globs: None,
        })));
        let stats = match wait(&rx, &link, "the end of a phase", secs + 30.0)? {
            LocalEvent::Exit(s) => s,
            LocalEvent::Hello { .. } => return Err(Error::Peer("a second HELLO".into())),
        };
        if let Some(p) = pusher {
            p.stop();
            h.discard(Class::C4);
        }
        // Each side measures what it receives.
        let up_rate = shared.wdata.close();
        *phase = Phase {
            rtts: Rtts::from_stats(&stats),
            rate: match name {
                "down" => stats.get("rate").copied().unwrap_or(0) as f64,
                "up" => up_rate,
                _ => 0.0,
            },
        };
        if let Some(ns) = stats.get("sshd_cpu_ns") {
            *report.sshd_cpu_per_gb.get_or_insert(0.0) += *ns as f64 / 1e9;
        }
    }
    [report.idle, report.down, report.up] = phases.map(|p| p.2);
    h.with(|o| {
        report.link_rtt = o.pacer().rtt();
        report.link_rate = o.pacer().rate();
    });
    h.send(Job::message(&LocalMsg::Bye(Bye {})));
    h.close();
    Ok((report, link))
}

/// Bytes of the lane in both directions, for CPU per GB.
fn lane_bytes(link: &Link) -> u64 {
    link.handle()
        .with(|o| o.pacer().sent() + o.received_bytes())
}

/// CPU seconds of a local process: `/proc` on Linux (`ps` there counts whole seconds), else
/// `ps -o time=`.
fn cpu_secs(pid: u32) -> Option<f64> {
    if let Some(s) = proc_stat(pid) {
        return Some(s.cpu_ns as f64 / 1e9);
    }
    let o = std::process::Command::new("ps")
        .args(["-o", "time=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let t = String::from_utf8_lossy(&o.stdout);
    let t = t.trim();
    let (days, t) = t
        .split_once('-')
        .map_or((0.0, t), |(d, r)| (d.parse().unwrap_or(0.0), r));
    let secs = t
        .split(':')
        .try_fold(0.0, |acc, p| p.parse::<f64>().ok().map(|v| acc * 60.0 + v))?;
    Some(days * 86400.0 + secs)
}

/// The whole benchmark against the host `launcher` reaches, with `agent` as the agent's path.
pub fn run(launcher: &Launcher, agent: &str, opt: &Options) -> Result<Report> {
    let started = Instant::now();
    let mut session = launcher.spawn(&words::command(agent, "--bench-link"), Terminal::Shared)?;
    // The master is up once the agent has answered.
    let (mut master, mut cpu0) = (None, None);
    let (mut report, link) = drive(session.stdout, session.stdin, opt, started, || {
        master = launcher.master_pid();
        cpu0 = master.and_then(cpu_secs);
    })?;
    let bytes = lane_bytes(&link);
    link.join()?;
    let _ = session.child.wait();
    report.cipher = launcher.cipher();
    report.ssh_version = launcher.ssh_version().map(Into::into);
    if let (Some(a), Some(b)) = (cpu0, master.and_then(cpu_secs)) {
        report.ssh_cpu_per_gb = Some((b - a) / (bytes as f64 / 1e9));
    }
    if let Some(s) = report.sshd_cpu_per_gb.as_mut() {
        *s /= bytes as f64 / 1e9;
    }
    report.ssh_down = ssh_down(launcher, agent, opt.secs)?;
    report.ssh_up = ssh_up(launcher, agent, opt.secs)?;
    Ok(report)
}

/// ssh's rate to the host: random bytes into `--bench-sink` for `secs`.
fn ssh_down(launcher: &Launcher, agent: &str, secs: f64) -> Result<f64> {
    let mut s = launcher.spawn(&words::command(agent, "--bench-sink"), Terminal::Shared)?;
    let block = random(CHUNK, 0x51);
    let end = Instant::now() + dur(secs);
    while Instant::now() < end {
        s.stdin.write_all(&block)?;
    }
    drop(s.stdin);
    let mut line = String::new();
    BufReader::new(s.stdout).read_line(&mut line)?;
    let _ = s.child.wait();
    let mut it = line
        .split_whitespace()
        .map(|v| v.parse::<f64>().unwrap_or(0.0));
    let (n, ns) = (it.next().unwrap_or(0.0), it.next().unwrap_or(0.0));
    Ok(per_sec(n, ns / 1e9))
}

/// ssh's rate from the host: `--bench-source` for `secs`.
fn ssh_up(launcher: &Launcher, agent: &str, secs: f64) -> Result<f64> {
    let mut s = launcher.spawn(
        &words::command(agent, &format!("--bench-source {secs}")),
        Terminal::Shared,
    )?;
    drop(s.stdin);
    let (n, first) = count(s.stdout)?;
    let _ = s.child.wait();
    Ok(per_sec(
        n as f64,
        first.map_or(0.0, |f| f.elapsed().as_secs_f64()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both ends in one process, joined by pipes.
    #[test]
    fn phases_over_pipes() {
        let (r1, w1) = std::io::pipe().unwrap();
        let (r2, w2) = std::io::pipe().unwrap();
        let agent = std::thread::spawn(move || agent(r1, w2));
        let opt = Options {
            secs: 1.0,
            idle_secs: 0.5,
            warm: 0.2,
            every: Duration::from_millis(100),
        };
        let (report, link) = drive(r2, w1, &opt, Instant::now(), || {}).unwrap();
        link.join().unwrap();
        agent.join().unwrap().unwrap();
        assert!(report.idle.rtts.n >= 2, "{report:?}");
        assert!(
            report.down.rtts.n >= 6 && report.up.rtts.n >= 6,
            "{report:?}"
        );
        // Any rate: a slow CI runner moves well under 1 MB/s through the paced link here.
        assert!(report.down.rate > 0.0 && report.up.rate > 0.0, "{report:?}");
        assert!(
            report.down.rtts.max < Duration::from_millis(500),
            "{report:?}"
        );
        let mut text = Vec::new();
        report.print(&mut text).unwrap();
        assert!(String::from_utf8(text).unwrap().contains("down"));
    }

    #[test]
    fn sink_and_source() {
        let mut out = Vec::new();
        sink(&[7u8; 100_000][..], &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().starts_with("100000 "));
        let mut out = Vec::new();
        source(0.01, &mut out).unwrap();
        assert!(!out.is_empty());
    }

    #[test]
    fn run_args_reject_what_overflows() {
        fn run_of<'a>(a: &[&'a str; 4]) -> Run<'a> {
            Run {
                argv: a.iter().map(|w| w.as_bytes()).collect(),
                cwd: NodeRef(1),
                env: vec![],
                umask: None,
                log_waits: None,
                git_index: None,
                same_path: None,
                same_path_explicit: None,
                host_overlay: None,
                overlay_explicit: None,
                outputs: None,
                pull_files: None,
                overlay: None,
                output_globs: None,
            }
        }
        let run = |a: [&str; 4]| run_args(&run_of(&a));
        let ok = run(["down", "1", "0.5", "0.1"]).unwrap();
        assert_eq!(ok, ("down".into(), 1.0, 0.5, Duration::from_millis(100)));
        for bad in ["NaN", "-1", "inf", "1e20"] {
            assert!(run(["down", bad, "0", "1"]).is_err(), "{bad}");
            assert!(run(["down", "1", bad, "1"]).is_err(), "{bad}");
            assert!(run(["down", "1", "0", bad]).is_err(), "{bad}");
        }
    }

    #[test]
    fn secs_arg_and_dur_are_bounded() {
        assert_eq!(secs_arg("2.5"), Some(2.5));
        for bad in ["1e20", "NaN", "inf", "-1", "0", "x"] {
            assert_eq!(secs_arg(bad), None, "{bad}");
        }
        assert_eq!(dur(1e20), Duration::from_secs(86_460));
        // A phase of MAX_SECS is waited for MAX_SECS + 30 s: not cut short.
        assert_eq!(dur(MAX_SECS + 30.0), Duration::from_secs(86_430));
        assert_eq!(dur(f64::NAN), Duration::ZERO);
        assert_eq!(dur(-3.0), Duration::ZERO);
    }

    #[test]
    fn percentiles() {
        let r = Rtts::of((1..=100).map(Duration::from_millis).collect());
        assert_eq!(
            (r.n, r.p50, r.p95, r.max),
            (
                100,
                Duration::from_millis(51),
                Duration::from_millis(95),
                Duration::from_millis(100)
            )
        );
        assert_eq!(Rtts::of(vec![]), Rtts::default());
    }
}
