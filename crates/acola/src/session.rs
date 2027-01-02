//! `acola HOST CMD`: the client's side of a session (design.md D2, D13, D21). It sends HELLO, the
//! listings down to the working directory and RUN, serves the tree, applies the build's results,
//! writes its output, forwards signals, and ends after EXIT with the build's status.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, LineWriter, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use acola_link::io::Link;
use acola_link::lane::Config;
use acola_link::lanes::Router;
use acola_link::{DataOut, Error, Job, Result, codec};
use acola_local::platform::{self, name_bytes, path_bytes};
use acola_local::serve::Reply;
use acola_local::{Applier, Breadth, Failure, Op, Pool, Request, Transport, TreeEntry};
use acola_local::{Tree, breadth, push_path, root_attr};
use acola_proto::Secret;
use acola_proto::hello::OFFER;
use acola_proto::{
    Bye, Class, Cred, DELETED_TREES_MAX, Data, DeletedTrees, EnvVar, GitSource, HelloHead,
    LocalHello, LocalMsg, Login, Message, PullFile, PullKind, RemoteMsg, Run, SecretBytes, SigNum,
    Signal, Stream, Wait,
};

use crate::lanes::{Extra, MakeDial, Report};
use crate::queue::Bounded;

/// The scheduler key that keeps pushed listings in order.
const PUSH_KEY: u64 = u64::MAX;
/// Results (content and journal operations) waiting for the applier thread before the lane's
/// reader waits for it.
const APPLY_QUEUE: usize = 64 << 20;
/// Output bytes waiting for the output thread before the lane's reader waits for it (D21): the
/// agent's own limit, so a stdout that blocks stops the build as a slow terminal would.
const OUTPUT_QUEUE: usize = 1 << 20;
/// DATA replies queued ahead of the link before a large read waits for room.
const DATA_ROOM: usize = 4 << 20;
/// Pushed listings (C3), and pushed contents (C4), queued ahead of the link before the breadth
/// walk waits for room.
const PUSH_ROOM: usize = 256 << 10;

/// What to run where.
pub struct Params {
    pub tree: Arc<Tree>,
    pub entry: TreeEntry,
    /// The working directory, relative to the tree root.
    pub cwd: PathBuf,
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// The umask the build runs under.
    pub umask: u32,
    /// `--trace-out`: a line per message.
    pub trace: Option<File>,
    /// `-R`: the agent serves the tree read-only, so a result from it is a protocol error.
    pub read_only: bool,
    /// `--keep-setid`: setuid and setgid in the build's modes are applied, not dropped.
    pub keep_setid: bool,
    /// Threads of the breadth walk (D12, source 5); 0 turns it off.
    pub breadth: usize,
    /// In-tree output directories, relative to the tree root: the walk skips them.
    pub output_dirs: Vec<PathBuf>,
    /// The files whose contents the walk pushes (D12, source 6).
    pub push_files: Option<breadth::Matcher>,
    /// The agent logs the build's waits on the link and sends them (push hints).
    pub log_waits: bool,
    /// `.acola`'s pull rules: what of the output directories comes back (changes pull-files,
    /// pull-list).
    pub pull_files: Vec<acola_tools::Pull>,
    /// The agent's content store in bytes, from the host's `store_size` setting; none: the
    /// agent's default.
    pub store_size: Option<u64>,
    /// Readers of `/dev/fuse`, from the host's `fuse_queues` setting; none: the agent's default.
    pub fuse_queues: Option<u32>,
    /// `git_index` in `.acola` (change git-index GI6).
    pub git_index: Option<bool>,
    /// Bulk lanes beside lane 0, at least 1, when there is a `dial` (D4, separate-flows F2).
    pub lanes: u32,
    /// The client's path for the build (change same-path); none: the host path.
    pub same_path: Option<PathBuf>,
    /// `same_path` was set in `.acola` or `config.toml`.
    pub same_path_explicit: bool,
    /// `overlay = true` in the host's entry of `config.toml` (change freebsd-overlay G7).
    pub host_overlay: bool,
    /// Reaches the agent's lane socket; none: no extra lanes.
    pub dial: Option<MakeDial>,
    /// What `.acola` keeps on the host and whether it asks for the overlay mode
    /// (change overlay-mode V1, V2).
    pub outputs: Outputs,
    /// Durable applies, with their temporary files' directories recorded here (overlay-mode V5).
    pub temp_log: Option<acola_local::templog::TempLog>,
    /// A commit the agent fetches and builds in its checkout, with this tree its results
    /// directory (change git-source).
    pub git: Option<GitStart>,
    /// Finds the client's trees whose folder is deleted (change deleted-trees C4).
    pub deleted: Option<FindDeleted>,
}

/// Ids of the client's deleted trees; it may take long or never return.
pub type FindDeleted = Box<dyn FnOnce() -> Vec<[u8; 16]> + Send>;

/// The commit of a git build and what the client answers for it (change git-source G6, G7).
pub struct GitStart {
    pub url: String,
    pub rev: String,
    /// The build host, for messages.
    pub host: String,
    /// The credential for the repository's server, when the agent asks.
    pub credential: Box<dyn Fn() -> std::result::Result<Option<crate::git::Login>, String> + Send>,
    /// RUN's plan from the commit's `.acola`.
    pub plan: PlanGit,
}

/// Plans RUN from a commit's `.acola`.
pub type PlanGit =
    Box<dyn FnOnce(Option<&[u8]>) -> std::result::Result<crate::git::Plan, String> + Send>;

/// COMMIT: the commit and its `.acola`, or why the build cannot run.
type CommitReply = std::result::Result<(crate::git::Built, Option<Vec<u8>>), String>;

/// `.acola`'s overlay setting and what stays on the build host, for RUN.
#[derive(Debug, Default, Clone)]
pub struct Outputs {
    /// `.acola` loaded: what it keeps on the host is known. Otherwise RUN names no outputs and
    /// the agent leaves the host state alone, as for a client before the mode.
    pub known: bool,
    /// The overlay mode is asked for, and whether `.acola` set it (overlay-mode V1).
    pub overlay: bool,
    pub overlay_explicit: bool,
    /// In-tree output directories, resolved, relative to the tree root.
    pub dirs: Vec<PathBuf>,
    /// `!` file globs of `pull_files` outside output directories (change pull-list L2).
    pub globs: Vec<String>,
}

fn pull_kind(k: acola_tools::Kind) -> PullKind {
    match k {
        acola_tools::Kind::Any => PullKind::Any,
        acola_tools::Kind::Executable => PullKind::Executable,
        acola_tools::Kind::Library => PullKind::Library,
        acola_tools::Kind::Artifact => PullKind::Artifact,
    }
}

/// How the build ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    Exit {
        code: Option<i32>,
        signal: Option<u32>,
    },
    /// The connection ended first.
    Lost(String),
    /// The session stopped before the build: a commit that could not be fetched or checked out
    /// (change git-source).
    Refused(String),
}

#[derive(Debug)]
pub struct Outcome {
    pub end: End,
    /// The agent's counters (EXIT).
    pub stats: Vec<(String, u64)>,
    /// Results that could not be applied.
    pub failures: Vec<Failure>,
    /// Per class: messages sent and their bytes on the wire, messages received and their body
    /// bytes. Only classes with traffic.
    pub classes: Vec<ClassCount>,
    /// Smoothed round-trip time and delivery rate in bytes per second, as the link measured them.
    pub rtt: Option<Duration>,
    pub rate: Option<f64>,
    /// The session ended without waiting for the agent: the caller stops ssh.
    pub gave_up: bool,
    /// The first error writing the build's output, other than a closed pipe.
    pub output_error: Option<String>,
    /// The breadth walk's counters, when it ran.
    pub breadth: Option<breadth::Stats>,
    /// The build's waits on the link (push-hints H1); none from an agent that sends none.
    pub waits: Option<Vec<Wait>>,
    /// From RUN to EXIT, or to the end of the session without one.
    pub elapsed: Duration,
    /// The extra lanes, when the session asked for them.
    pub lanes: Option<Report>,
    /// The build host's clock against this machine's; none from an agent that sends no time.
    pub skew: Option<Skew>,
    /// The commit a git build built (change git-source G9).
    pub built: Option<crate::git::Built>,
}

/// The build host's clock against this machine's, from HELLO (change clock-skew K2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Skew {
    /// The host's clock minus this machine's, in nanoseconds.
    pub offset: i64,
    /// The measurement's error: half the HELLO round trip, in nanoseconds.
    pub bound: i64,
}

impl Skew {
    /// Above this beyond the bound, the client warns (K2).
    const WARN: u64 = 1_000_000_000;

    /// From this machine's clock when HELLO went and when the agent's came, and the agent's
    /// clock in between (all `wire_time`).
    fn measure(sent: i64, received: i64, host: i64) -> Skew {
        let half = received.saturating_sub(sent) / 2;
        Skew {
            offset: host.saturating_sub(sent.saturating_add(half)),
            bound: half.saturating_abs(),
        }
    }

    /// The warning for stderr (K3), when the clocks are a second or more apart for certain.
    fn warning(&self) -> Option<String> {
        let off = self.offset.unsigned_abs();
        (off.saturating_sub(self.bound.unsigned_abs()) > Self::WARN).then(|| {
            format!(
                "acola: the build host's clock is {:.1} s {} this machine's: builds that compare mtimes (make, cargo) can miss edits or rebuild too much; sync both clocks (NTP)\n",
                off as f64 / 1e9,
                if self.offset > 0 { "ahead of" } else { "behind" }
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassCount {
    pub class: Class,
    pub sent: u64,
    pub sent_bytes: u64,
    pub received: u64,
    pub received_bytes: u64,
}

/// Messages and bytes per class, counted as they pass.
#[derive(Default)]
struct Counts {
    sent: [AtomicU64; Class::ALL.len()],
    received: [AtomicU64; Class::ALL.len()],
    received_bytes: [AtomicU64; Class::ALL.len()],
}

impl Outcome {
    /// The agent's counter `name`; 0 when it sent none.
    pub fn stat(&self, name: &str) -> u64 {
        self.stats
            .iter()
            .find(|(n, _)| n == name)
            .map_or(0, |&(_, v)| v)
    }

    /// Results the agent could not send back, in the copy-back or the pull; its stderr lines
    /// name them.
    fn unsent(&self) -> bool {
        self.stat("overlay_failed") > 0 || self.stat("pull_failed") > 0
    }

    /// acola's exit status (D13, D21): 255 for a lost connection, 70 when results failed to
    /// come back or apply or the build's output could not be written, else the build's status,
    /// 128 + N for signal N; 255 for a status outside 0–255 or none.
    pub fn code(&self) -> u8 {
        match self.end {
            End::Lost(_) | End::Refused(_) => 255,
            _ if !self.failures.is_empty() || self.output_error.is_some() || self.unsent() => 70,
            End::Exit {
                code: Some(c),
                signal: _,
            } => u8::try_from(c).unwrap_or(255),
            End::Exit {
                code: None,
                signal: Some(s),
            } => (128 + s.min(127)) as u8,
            End::Exit { .. } => 255,
        }
    }
}

/// `--trace-out` (D15): each message's time in seconds, direction, type, name and body length.
struct Trace {
    start: Instant,
    /// Line by line, so a session that hangs or is killed leaves its trace.
    file: Mutex<LineWriter<File>>,
}

impl Trace {
    fn note<'a>(&self, dir: &str, msg: &impl Message<'a>) {
        let t = self.start.elapsed().as_secs_f64();
        let (ty, name, len) = (msg.ty(), msg.name(), msg.body_len());
        let mut f = lock(&self.file);
        let _ = writeln!(f, "{t:.6} {dir} 0x{ty:02x} {name} {len}");
    }
}

/// The link as the tree server's and applier's transport.
#[derive(Clone)]
struct Out {
    /// Lane 0, and the extra lanes for pushed contents.
    lanes: Router,
    trace: Option<Arc<Trace>>,
    counts: Arc<Counts>,
    room: Arc<Room>,
    /// Both sides offered PACED_READS: bulk replies are cut and may use an extra lane.
    parts: Arc<AtomicBool>,
}

/// Whole READs waiting for room on the link.
#[derive(Default)]
struct Room {
    /// The session is ending: reads waiting for room give up.
    closing: AtomicBool,
    waiting: AtomicUsize,
    /// At most this many wait at once, so LOOKUP and GETATTR always find a free worker.
    max: usize,
}

impl Room {
    fn new(workers: usize) -> Room {
        Room {
            max: (workers / 2).max(1),
            ..Room::default()
        }
    }

    /// Takes a waiting place; false when all are taken, and then the read sends on.
    fn enter(&self) -> bool {
        if self.waiting.fetch_add(1, Ordering::SeqCst) < self.max {
            return true;
        }
        self.leave();
        false
    }

    fn leave(&self) {
        self.waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Out {
    fn send(&self, msg: &LocalMsg<'_>) {
        let class = msg.priority();
        self.note(msg, class);
        match msg {
            LocalMsg::Data(_) | LocalMsg::Signature(_) => self.lanes.lane(class),
            // The agent takes only file contents on the extra lanes.
            _ => self.lanes.zero.clone(),
        }
        .send(job_for(msg));
    }

    fn note(&self, msg: &LocalMsg<'_>, class: Class) {
        if let Some(t) = &self.trace {
            t.note(">", msg);
        }
        self.counts.sent[class as usize].fetch_add(1, Ordering::Relaxed);
    }

    fn ending(&self) -> bool {
        self.lanes.zero.stopped() || self.room.closing.load(Ordering::SeqCst)
    }
}

fn session_ending() -> io::Error {
    io::Error::other("the session is ending")
}

/// How a message is queued. Pushed listings keep their order: a directory's after its parent's
/// (D2). The DATA pieces answering one READ keep theirs: shortest first would send a whole
/// file's short tail, with eof, ahead of its other pieces (D7).
fn job_for(msg: &LocalMsg<'_>) -> Job {
    match msg {
        LocalMsg::Dir(d) if d.req.is_none() => Job::ordered(msg, PUSH_KEY),
        LocalMsg::Data(Data { req: Some(req), .. }) => Job::ordered(msg, *req),
        _ => Job::message(msg),
    }
}

impl Transport for Out {
    fn send(&self, msg: &LocalMsg<'_>) -> io::Result<()> {
        Out::send(self, msg);
        Ok(())
    }

    fn wait_room(&self) -> io::Result<()> {
        if !self.room.enter() {
            return match self.ending() {
                true => Err(session_ending()),
                false => Ok(()),
            };
        }
        let r = loop {
            if self.ending() {
                break Err(session_ending());
            }
            // Replies in both classes, on every lane (separate-flows F5).
            if self
                .lanes
                .wait_replies(DATA_ROOM, Duration::from_millis(50))
            {
                break Ok(());
            }
        };
        self.room.leave();
        r
    }

    fn push_room(&self, class: Class, wait: Duration) -> io::Result<bool> {
        if self.ending() {
            return Err(session_ending());
        }
        Ok(self.lanes.lane(class).wait_below(class, PUSH_ROOM, wait))
    }

    fn reply(&self, length: u64) -> Reply {
        let parts = self.parts.load(Ordering::Relaxed);
        Reply(self.lanes.reply(length, parts).map(|h| h.lane()))
    }

    fn send_reply(&self, msg: &LocalMsg<'_>, reply: Reply) -> io::Result<()> {
        let (Some(lane), LocalMsg::Data(d)) = (reply.0, msg) else {
            return Transport::send(self, msg);
        };
        let job = match self.parts.load(Ordering::Relaxed) {
            true => cut_reply(d),
            false => job_for(msg),
        };
        self.note(msg, Class::C2L);
        self.lanes.numbered(lane).send(job.with_class(Class::C2L));
        Ok(())
    }
}

/// A piece of a READ's reply cut into frames, for a peer that takes parts (PACED_READS), in
/// order among its READ's pieces (D7, separate-flows F5).
fn cut_reply(d: &Data<'_>) -> Job {
    Job::data(DataOut {
        req: d.req,
        node: d.node,
        version: d.version,
        offset: d.offset,
        eof: d.eof,
        raw: d.raw,
        bytes: d.bytes.to_vec(),
    })
    .in_order(d.req.unwrap_or(PUSH_KEY))
}

/// What EXIT brought.
struct Exited {
    end: End,
    stats: Vec<(String, u64)>,
    waits: Option<Vec<Wait>>,
}

struct State {
    exit: Option<Exited>,
    /// The agent's lane socket and token, from its HELLO (D4).
    lane_offer: Option<(String, Secret<32>)>,
    /// This machine's clock when HELLO went (`wire_time`), and the skew the agent's HELLO gave.
    hello_sent: Option<i64>,
    skew: Option<Skew>,
    /// Why the agent's frames were refused: the session ends as lost, even after EXIT.
    refused: Option<String>,
    /// The capabilities agreed at the agent's HELLO.
    agreed: Option<u64>,
    /// The build host's system, from the agent's HELLO.
    system: String,
    /// The agent decodes DELETED_TREES.
    takes_deleted: bool,
    /// CRED_NEEDED's server, until it is answered (change git-source G7).
    cred_needed: Option<String>,
    /// COMMIT: what the agent built, or why not (G6).
    commit: Option<CommitReply>,
}

impl Shared {
    /// A line of acola's on stderr, in order with the build's output.
    fn say(&self, line: String) {
        let cost = size_of::<(Stream, Vec<u8>)>() + line.len();
        self.output.push((Stream::Stderr, line.into_bytes()), cost);
    }
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
    read_only: bool,
    /// The build's output, for the output thread, in the order it arrived.
    output: Bounded<(Stream, Vec<u8>)>,
    /// The build's results, for the applier thread, in the order they arrived.
    apply: Bounded<Work>,
    /// Results after this journal operation need no sync: the build ran without the overlay it
    /// asked for (PLAIN, overlay-mode V5).
    plain_after: Arc<AtomicU64>,
    /// `.acola` keeps something on the host, which an agent before the overlay mode does not
    /// read from `pull_files` (change pull-list).
    keeps: bool,
    /// Both sides offered PACED_READS ([`Out::parts`]).
    parts: Arc<AtomicBool>,
}

/// Why an agent without [`acola_proto::hello::caps::GIT`] builds no commit: only Linux agents
/// do so far (change git-source), and an old one needs an update.
fn no_git(host: &str, system: &str) -> String {
    let system = match system {
        "macos" => "macOS",
        "freebsd" => "FreeBSD",
        _ => {
            return format!(
                "the agent on {host} does not build commits; update it with acola --install {host}"
            );
        }
    };
    format!("--git needs a Linux build host; {host} runs {system}")
}

/// The warning for an agent of a release before `pull_files` named what stays on the host: it
/// reads `!` entries as exclusions only, so everything the build writes comes back.
fn old_agent_warning(agreed: &acola_proto::hello::Agreed, keeps: bool) -> Option<&'static str> {
    (keeps && !agreed.has(acola_proto::hello::caps::OVERLAY)).then_some(
        "acola: the agent predates `!` directories in pull_files: everything the build writes \
         comes back; update it with `acola --install HOST`",
    )
}

/// A result for the applier thread.
enum Work {
    Op(Op),
    Data {
        content: u64,
        offset: u64,
        bytes: Vec<u8>,
    },
    Delta {
        content: u64,
        offset: u64,
        parts: Vec<acola_local::delta::Part>,
    },
}

impl Work {
    /// The result `msg` carries: a journal operation, WDATA or DELTA.
    fn from_msg(msg: &RemoteMsg<'_>) -> Option<Work> {
        match msg {
            RemoteMsg::WData(w) => Some(Work::Data {
                content: w.content,
                offset: w.offset,
                bytes: w.bytes.to_vec(),
            }),
            RemoteMsg::Delta(d) => Some(Work::Delta {
                content: d.content,
                offset: d.offset,
                parts: d.pieces.iter().map(Into::into).collect(),
            }),
            m => Op::from_msg(m).map(Work::Op),
        }
    }
}

/// The applier thread (D13): applies the results in the order they arrived, so journal
/// operations keep their sequence, and reports progress as it goes. Hashing a large output or
/// rewriting a file in place happens here, not on the lane's reader, so the build's requests
/// and output are not held up behind it. Returns the applier once the queue is closed and
/// empty.
#[cfg_attr(
    not(test),
    allow(unused_variables, reason = "`hooks` is read only by the test hooks")
)]
fn apply_results(q: &Bounded<Work>, mut applier: Applier, out: &Out, hooks: &Hooks) -> Applier {
    let _guard = q.abandon_on_panic();
    #[cfg(test)]
    let stop = applier.stopper();
    while let Some(w) = q.pop() {
        #[cfg(test)]
        if let Some(h) = &hooks.before_apply {
            h(&stop);
        }
        match w {
            Work::Op(op) => applier.journal(op),
            Work::Data {
                content,
                offset,
                bytes,
            } => applier.data(content, offset, &bytes),
            Work::Delta {
                content,
                offset,
                parts,
            } => applier.delta(content, offset, &parts),
        }
        if applier.has_news() {
            let _ = applier.report().send(out);
        }
    }
    applier
}

/// Places for tests to hold the session's threads.
#[derive(Default)]
struct Hooks {
    /// Called on the applier thread before each result, with the applier's stop flag: it can
    /// hold the applier as a long hash would.
    #[cfg(test)]
    before_apply: Option<Box<StopHook>>,
}

#[cfg(test)]
type StopHook = dyn Fn(&std::sync::atomic::AtomicBool) + Send + Sync;

/// Locks `m` even if a thread panicked while holding it: the session still ends, as lost, and
/// reports what was not applied.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Closes the output and result queues when dropped, so their threads end.
struct CloseQueues(Arc<Shared>);

impl Drop for CloseQueues {
    fn drop(&mut self) {
        self.0.output.close();
        self.0.apply.close();
    }
}

/// The output thread: writes the build's output as it arrives, until the queue is closed and
/// empty. One thread for both streams keeps the order across them (D21); the lane's reader
/// never writes to a terminal itself, so a stdout that blocks holds up neither signals nor the
/// session's lock.
///
/// A stream that fails takes no more output and the build goes on. A closed pipe (`| head`) is
/// how a reader says it has seen enough, so it is not an error; any other failure is, and the
/// first one is returned.
fn write_output(
    q: &Bounded<(Stream, Vec<u8>)>,
    mut stdout: Box<dyn Write + Send>,
    mut stderr: Box<dyn Write + Send>,
) -> Option<String> {
    let _guard = q.abandon_on_panic();
    let mut open = [true, true];
    let mut error = None;
    while let Some((stream, bytes)) = q.pop() {
        let (i, w, name) = match stream {
            Stream::Stdout => (0, &mut stdout, "stdout"),
            Stream::Stderr => (1, &mut stderr, "stderr"),
        };
        if !open[i] {
            continue;
        }
        if let Err(e) = write_fully(w, &bytes).and_then(|()| w.flush()) {
            open[i] = false;
            if e.kind() != io::ErrorKind::BrokenPipe {
                error.get_or_insert_with(|| format!("writing the build's {name}: {e}"));
            }
        }
    }
    error
}

/// `write_all` that also waits out a descriptor left non-blocking by another process sharing
/// it (D21): `write_all` fails on EAGAIN without saying how much it wrote.
fn write_fully(w: &mut dyn Write, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match w.write(buf) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Waits until `done` disconnects, as its thread ends. A signal meanwhile is not forwarded (the
/// build is gone or has had one) but counts: true, to give up, for one after `forwarded`.
fn interrupted_before(
    done: &Receiver<()>,
    signal: &impl Fn() -> Option<SigNum>,
    forwarded: &mut bool,
) -> bool {
    while let Err(RecvTimeoutError::Timeout) = done.recv_timeout(Duration::from_millis(20)) {
        if signal().is_some() {
            if *forwarded {
                return true;
            }
            *forwarded = true;
        }
    }
    false
}

/// Runs a session over `reader` and `writer` (the agent's stdout and stdin). `signal` is polled
/// for a signal to forward.
pub fn run(
    p: Params,
    reader: impl Read + Send + 'static,
    writer: impl Write + Send + 'static,
    stdout: Box<dyn Write + Send>,
    stderr: Box<dyn Write + Send>,
    signal: impl Fn() -> Option<SigNum>,
) -> Result<Outcome> {
    run_with(p, reader, writer, stdout, stderr, signal, Hooks::default())
}

fn run_with(
    mut p: Params,
    reader: impl Read + Send + 'static,
    writer: impl Write + Send + 'static,
    stdout: Box<dyn Write + Send>,
    stderr: Box<dyn Write + Send>,
    signal: impl Fn() -> Option<SigNum>,
    hooks: Hooks,
) -> Result<Outcome> {
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            exit: None,
            lane_offer: None,
            hello_sent: None,
            skew: None,
            refused: None,
            agreed: None,
            system: String::new(),
            takes_deleted: false,
            cred_needed: None,
            commit: None,
        }),
        cv: Condvar::new(),
        read_only: p.read_only,
        output: Bounded::new(OUTPUT_QUEUE),
        apply: Bounded::new(APPLY_QUEUE),
        plain_after: Arc::new(AtomicU64::new(u64::MAX)),
        keeps: !p.outputs.dirs.is_empty() || !p.outputs.globs.is_empty(),
        parts: Arc::default(),
    });
    // Ends when the queue is closed and drained; `written` disconnects then.
    let (done, written) = channel::<()>();
    let s = shared.clone();
    let output = std::thread::Builder::new()
        .name("acola-output".into())
        .spawn(move || {
            let error = write_output(&s.output, stdout, stderr);
            drop(done);
            error
        })?;
    // An early return below still ends the output and applier threads.
    let _close = CloseQueues(shared.clone());
    let trace = p.trace.map(|f| {
        Arc::new(Trace {
            start: Instant::now(),
            file: Mutex::new(LineWriter::new(f)),
        })
    });
    let pool: Arc<Mutex<Option<Pool>>> = Arc::default();
    let counts = Arc::new(Counts::default());
    let threads = Pool::default_threads();
    let room = Arc::new(Room::new(threads));
    let (s, pl, tr, c) = (shared.clone(), pool.clone(), trace.clone(), counts.clone());
    let rm = room.clone();
    let extra = Arc::new(Extra::default());
    let set = extra.set.clone();
    let link = Link::start(
        Config::new(true, codec::Config::default()),
        reader,
        writer,
        move |h, ty, body| {
            let out = Out {
                lanes: Router::new(h.clone(), set.clone()),
                trace: tr.clone(),
                counts: c.clone(),
                room: rm.clone(),
                parts: s.parts.clone(),
            };
            frame(&out, &s, &pl, ty, body)
        },
    )?;
    let h = link.handle();
    let out = Out {
        lanes: Router::new(h.clone(), extra.set.clone()),
        trace: trace.clone(),
        counts: counts.clone(),
        room: room.clone(),
        parts: shared.parts.clone(),
    };
    let mut walk = (p.breadth > 0).then(|| {
        Breadth::new(
            p.tree.clone(),
            &p.cwd,
            p.output_dirs.clone(),
            p.push_files,
            breadth::CAP,
        )
    });
    // The tree's answers and pushes go through the walk's tap, so it knows what the agent has.
    let to_agent: Arc<dyn Transport> = Arc::new(out.clone());
    let served = walk
        .as_ref()
        .map_or(to_agent.clone(), |w| w.tap(to_agent.clone()));
    let new_pool = Pool::new(p.tree.clone(), served.clone(), threads)?;
    let waiting = new_pool.waiting();
    *lock(&pool) = Some(new_pool);
    let durable = p.temp_log.is_some();
    let applier = Applier::new(p.tree.clone())
        .keep_setid(p.keep_setid)
        .durable(p.temp_log.take(), shared.plain_after.clone());
    let (s, o) = (shared.clone(), out.clone());
    let stop_applying = applier.stopper();
    // Ends when the queue is closed and applied; `applied` disconnects then.
    let (done, applied) = channel::<()>();
    let applying = std::thread::Builder::new()
        .name("acola-apply".into())
        .spawn(move || {
            let applier = apply_results(&s.apply, applier, &o, &hooks);
            drop(done);
            applier
        })?;

    let mut session_token = [0u8; 32];
    acola_local::platform::random_bytes(&mut session_token)?;
    lock(&shared.state).hello_sent = Some(acola_proto::wire_time(SystemTime::now()));
    out.send(&LocalMsg::Hello(LocalHello {
        head: HelloHead::ours(OFFER),
        session_token: Secret(session_token),
        tree_id: p.entry.id,
        cache_key: p.entry.key,
        root: p.tree.root(),
        root_attr: root_attr(&p.tree)?,
        journal: None,
        decodes: acola_proto::hello::decodes::<RemoteMsg>(),
        store_size: p.store_size,
        fuse_queues: p.fuse_queues,
        lanes: p.dial.is_some().then_some(p.lanes),
    }));
    let mut dial = p.dial;
    // A commit: fetched and checked out before RUN, which follows its `.acola`.
    let mut built = None;
    if let Some(g) = p.git.take() {
        match git_start(&out, &shared, &h, g, &signal) {
            Ok((b, plan)) => {
                p.outputs = plan.outputs;
                p.pull_files = plan.pull_files;
                if let Some(on) = plan.same_path {
                    p.same_path_explicit = true;
                    if !on {
                        p.same_path = None;
                    }
                }
                built = Some(b);
            }
            // The session ends as an EXIT would end it.
            Err(why) => {
                lock(&shared.state).exit = Some(Exited {
                    end: End::Refused(why),
                    stats: Vec::new(),
                    waits: None,
                })
            }
        }
    }
    let cwd = push_path(&p.tree, &*served, &p.cwd)?;
    let argv: Vec<_> = p.argv.iter().map(|a| name_bytes(a)).collect();
    let env: Vec<_> = (p.env.iter())
        .map(|(k, v)| (name_bytes(k), name_bytes(v)))
        .collect();
    let same_path = p.same_path.as_deref().map(path_bytes);
    let output_dirs: Vec<_> = p.outputs.dirs.iter().map(|d| path_bytes(d)).collect();
    let pull_text: Vec<(String, PullKind)> = (p.pull_files.iter())
        .map(|f| (f.text(), pull_kind(f.kind)))
        .collect();
    let started = Instant::now();
    let mut deleted = None;
    if lock(&shared.state).exit.is_none() {
        out.send(&LocalMsg::Run(Run {
            argv: argv.iter().map(|a| &a[..]).collect(),
            cwd,
            env: (env.iter())
                .map(|(name, value)| EnvVar { name, value })
                .collect(),
            umask: Some(p.umask),
            log_waits: p.log_waits.then_some(true),
            git_index: p.git_index,
            same_path: same_path.as_deref(),
            same_path_explicit: p.same_path_explicit.then_some(true),
            host_overlay: p.host_overlay.then_some(true),
            // Sent whenever `.acola` loaded: it tells the agent this client sends its outputs.
            overlay: p.outputs.known.then_some(p.outputs.overlay),
            overlay_explicit: p.outputs.overlay_explicit.then_some(true),
            outputs: (!output_dirs.is_empty())
                .then(|| output_dirs.iter().map(|d| &d[..]).collect()),
            output_globs: (!p.outputs.globs.is_empty())
                .then(|| p.outputs.globs.iter().map(|g| g.as_bytes()).collect()),
            pull_files: (!pull_text.is_empty()).then(|| {
                (pull_text.iter())
                    .map(|(t, kind)| PullFile {
                        pattern: t.as_bytes(),
                        kind: *kind,
                    })
                    .collect()
            }),
        }));
        if let Some(w) = &mut walk {
            w.start(to_agent, waiting, p.breadth)?;
        }
        deleted = p.deleted.take().and_then(find_deleted);
    }

    // Until EXIT or the end of the link, forwarding signals. A second signal ends the session
    // here, for a link that no longer answers.
    let mut g = lock(&shared.state);
    let mut forwarded = false;
    let mut gave_up = false;
    let mut lane_failed = None;
    while g.exit.is_none() && !h.stopped() {
        if let Some((socket, token)) = g.lane_offer.take()
            && let Some(make) = dial.take()
        {
            let start = extra_lane_start(&out, &shared, &pool);
            extra.open(make, socket, token, p.lanes, start);
        }
        if let Some(why) = extra.failed() {
            lane_failed = Some(why);
            break;
        }
        if let Some(sig) = signal() {
            if forwarded {
                gave_up = true;
                break;
            }
            out.send(&LocalMsg::Signal(Signal { signal: sig }));
            forwarded = true;
        }
        if g.takes_deleted
            && let Some(ids) = deleted.as_ref().and_then(|d| d.try_recv().ok())
        {
            send_deleted(&out, &ids);
        }
        g = shared
            .cv
            .wait_timeout(g, Duration::from_millis(20))
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    // Lanes asked for that never opened: the session ended first, or the agent offered none.
    if dial.is_some() {
        extra.not_opened(match g.lane_offer.take() {
            Some(_) => acola_link::lanes::ENDED_FIRST,
            None => "the agent opened no lane socket",
        });
    }
    // A second signal makes it "interrupted twice", below.
    let elapsed = started.elapsed();
    let Exited {
        mut end,
        stats,
        waits,
    } = g.exit.take().unwrap_or_else(|| Exited {
        end: End::Lost(lane_failed.unwrap_or_else(|| {
            link.error()
                .unwrap_or_else(|| "the connection ended".into())
        })),
        stats: Vec::new(),
        waits: None,
    });
    drop(g);
    // The extra lanes' result data comes before their ends, which the agent sends before EXIT:
    // once each has ended, every result is queued (change ssh-lanes L7).
    if !gave_up && matches!(end, End::Exit { .. }) {
        gave_up =
            !extra.drain(&mut || signal().is_some() && std::mem::replace(&mut forwarded, true));
        if let Some(why) = extra.failed() {
            end = End::Lost(why);
        }
    }
    // Every listing the build could use has been asked for.
    let breadth = walk.as_mut().map(Breadth::stop);
    // Every output frame before EXIT is queued (the reader handles frames in order): it is
    // written before the session goes on, so the output is complete before the exit code. A
    // second signal stops waiting for a stdout that does not drain; with output thrown away,
    // the session ends as interrupted, not with the build's status.
    if !gave_up {
        shared.output.close();
        gave_up = interrupted_before(&written, &signal, &mut forwarded);
    }
    let output_error = if gave_up {
        // The thread may be stuck in a write; it is left behind.
        shared.output.abandon();
        None
    } else {
        output
            .join()
            .unwrap_or_else(|_| Some("writing the build's output: the thread panicked".into()))
    };
    // Every result before EXIT is queued: it is applied before the session goes on. A second
    // signal, before or during that wait, stops applying: the queue is dropped and a hash in
    // progress stops, so the wait is for at most one short step; temporary files then go with
    // finish(), and the session ends as interrupted.
    if !gave_up {
        shared.apply.close();
        gave_up = interrupted_before(&applied, &signal, &mut forwarded);
    }
    if gave_up {
        stop_applying.store(true, Ordering::Relaxed);
        shared.apply.abandon();
        end = End::Lost("interrupted twice".into());
    }
    let mut applier = applying.join().ok();
    let failures = match &mut applier {
        Some(a) => a.finish().to_vec(),
        None => vec![Failure {
            seq: 0,
            errno: platform::linux_errno(&platform::err(platform::errno::EIO)),
            detail: "applying the results: the applier thread panicked".into(),
            kept: false,
        }],
    };
    // Answers still queued (readahead the build never used) are of no use now: the pool stops,
    // reads waiting for room give up, and what was queued goes.
    room.closing.store(true, Ordering::SeqCst);
    // Wakes the reads waiting for room now; they see the session ending.
    for c in acola_link::lanes::REPLIES {
        h.discard(c);
        extra.set.handles().iter().for_each(|e| e.discard(c));
    }
    let pool = lock(&pool).take();
    drop(pool);
    for &c in &Class::ALL[1..] {
        h.discard(c);
    }
    if !matches!(end, End::Lost(_)) {
        if let Some(a) = &mut applier {
            let _ = a.report().send(&out);
        }
        if confirms(
            durable,
            shared.plain_after.load(Ordering::Relaxed),
            &failures,
        ) {
            out.send(&LocalMsg::Bye(Bye {}));
        }
    }
    h.close();
    // Ends when the agent closes its side after BYE, or the connection goes; a signal now gives
    // up waiting. A link given up on ends when the caller stops ssh.
    while !gave_up && !link.finished() {
        gave_up = signal().is_some();
        std::thread::sleep(Duration::from_millis(20));
    }
    if !gave_up {
        let _ = link.join();
    }
    let lanes = extra.end(if gave_up {
        Duration::ZERO
    } else {
        Duration::from_secs(10)
    });
    // A refusal ends the session as lost, also when it came after EXIT.
    let (end, skew) = {
        let mut g = lock(&shared.state);
        let end = match g.refused.take() {
            Some(why) => End::Lost(why),
            None => end,
        };
        (end, g.skew)
    };
    let (mut wire, rtt, rate) = h.with(|o| (o.stats().wire, o.pacer().rtt(), o.pacer().rate()));
    for (_, sent, _) in lanes.iter().flat_map(|r| &r.lanes) {
        for (w, s) in wire.iter_mut().zip(sent) {
            *w += s;
        }
    }
    let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let classes = Class::ALL
        .iter()
        .map(|&c| ClassCount {
            class: c,
            sent: n(&counts.sent[c as usize]),
            sent_bytes: wire[c as usize],
            received: n(&counts.received[c as usize]),
            received_bytes: n(&counts.received_bytes[c as usize]),
        })
        .filter(|c| c.sent + c.received > 0)
        .collect();
    if let Some(t) = trace {
        let _ = lock(&t.file).flush();
    }
    Ok(Outcome {
        end,
        stats,
        failures,
        classes,
        rtt,
        rate,
        gave_up,
        output_error,
        breadth,
        waits,
        elapsed,
        lanes,
        skew,
        built,
    })
}

/// Runs `find` on a thread of its own that nothing waits for: a path on a dead network mount may
/// hold it forever (change deleted-trees C4).
fn find_deleted(find: FindDeleted) -> Option<Receiver<Vec<[u8; 16]>>> {
    let (found, deleted) = channel();
    std::thread::Builder::new()
        .name("acola-deleted".into())
        .spawn(move || found.send(find()))
        .ok()?;
    Some(deleted)
}

/// DELETED_TREES for `ids`.
fn send_deleted(out: &Out, ids: &[[u8; 16]]) {
    for ids in ids.chunks(DELETED_TREES_MAX) {
        out.send(&LocalMsg::DeletedTrees(DeletedTrees { ids: ids.to_vec() }));
    }
}

/// Starts a git build (change git-source G6, G7): GIT once the agent's HELLO agreed on it, a
/// credential when the agent asks for one for the repository's server, then the plan from
/// COMMIT's `.acola`. The error is why the build does not start.
fn git_start(
    out: &Out,
    shared: &Shared,
    h: &acola_link::io::Handle,
    g: GitStart,
    signal: &impl Fn() -> Option<SigNum>,
) -> std::result::Result<(crate::git::Built, crate::git::Plan), String> {
    let server = crate::git::server_of(&g.url)?.to_string();
    let lost = |h: &acola_link::io::Handle| {
        h.stopped()
            .then(|| "the connection ended before the build".to_string())
    };
    let mut st = lock(&shared.state);
    let mut sent = false;
    loop {
        if let Some(why) = lost(h) {
            return Err(why);
        }
        if signal().is_some() {
            return Err("interrupted before the build".into());
        }
        match st.agreed {
            None => {}
            Some(caps) if caps & acola_proto::hello::caps::GIT == 0 => {
                return Err(no_git(&g.host, &st.system));
            }
            Some(_) if !sent => {
                out.send(&LocalMsg::Git(GitSource {
                    url: g.url.as_bytes(),
                    rev: g.rev.as_bytes(),
                }));
                sent = true;
            }
            Some(_) => {}
        }
        if let Some(asked) = st.cred_needed.take() {
            drop(st);
            // Only the repository's server gets one.
            let login = match asked == server {
                true => (g.credential)()?,
                false => None,
            };
            out.send(&LocalMsg::Cred(Cred {
                server: asked.as_bytes(),
                login: login.as_ref().map(|l| Login {
                    user: &l.user,
                    secret: SecretBytes(&l.secret),
                }),
            }));
            drop(login);
            st = lock(&shared.state);
            continue;
        }
        if let Some(reply) = st.commit.take() {
            drop(st);
            let (built, config) = reply?;
            let plan = (g.plan)(config.as_deref())?;
            // A branch or tag: the commit it named now (G1).
            if built.hash != g.rev.to_ascii_lowercase() {
                shared.say(format!("acola: {} is {}\n", g.rev, built.hash));
            }
            return Ok((built, plan));
        }
        st = shared
            .cv
            .wait_timeout(st, Duration::from_millis(20))
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
}

/// Starts an extra lane: its frames are result data only (D4), handled as lane 0's are.
fn extra_lane_start(
    out: &Out,
    s: &Arc<Shared>,
    pool: &Arc<Mutex<Option<Pool>>>,
) -> crate::lanes::StartLane {
    let (out, s, pool) = (out.clone(), s.clone(), pool.clone());
    Arc::new(move |n, stream| {
        let (out, s, pool) = (out.clone(), s.clone(), pool.clone());
        let cfg = Config {
            lane: n,
            ..Config::new(true, codec::Config::default())
        };
        Link::start(
            cfg,
            stream.reader,
            stream.writer,
            move |_, ty, body| match RemoteMsg::decode(ty, body)? {
                RemoteMsg::WData(_) | RemoteMsg::Delta(_) => frame(&out, &s, &pool, ty, body),
                m => Err(Error::Peer(format!("{} on lane {n}", m.name()))),
            },
        )
    })
}

fn frame(out: &Out, s: &Shared, pool: &Mutex<Option<Pool>>, ty: u8, body: &[u8]) -> Result<()> {
    let msg = RemoteMsg::decode(ty, body)?;
    if let Some(t) = &out.trace {
        t.note("<", &msg);
    }
    let class = msg.priority() as usize;
    out.counts.received[class].fetch_add(1, Ordering::Relaxed);
    out.counts.received_bytes[class].fetch_add(body.len() as u64, Ordering::Relaxed);
    if let Some(r) = Request::from_msg(&msg) {
        if let Some(p) = lock(pool).as_ref() {
            p.submit(r);
        }
        return Ok(());
    }
    if let RemoteMsg::Io(io) = &msg {
        // Waits while the queue is full, holding no lock: the agent gets no ACK for what is
        // not read, stops sending and then stops reading the build's pipes (D21). After the end
        // (a closed queue) output is dropped.
        let cost = size_of::<(Stream, Vec<u8>)>() + io.bytes.len();
        s.output.push((io.stream, io.bytes.to_vec()), cost);
        return Ok(());
    }
    if let Some(work) = Work::from_msg(&msg) {
        // A read-only session has no results: whatever the agent sends, nothing is applied.
        // The error ends the lane, and the session as lost.
        if s.read_only {
            let why = format!(
                "the agent sent a result ({}) in a read-only session",
                msg.name()
            );
            lock(&s.state).refused.get_or_insert(why.clone());
            return Err(Error::Peer(why));
        }
        // Results go to the applier thread, a full queue waits as output does (no lock held);
        // after the end (a closed queue) they are dropped. Every item counts its owned form as
        // well as its bytes, so a burst of operations (rm -rf of a large tree) or of empty
        // WDATA is bounded too.
        s.apply.push(work, size_of::<Work>() + body.len());
        return Ok(());
    }
    match msg {
        RemoteMsg::Hello(hello) => {
            let (agreed, codes) =
                acola_proto::hello::settle::<LocalMsg>(&hello.head, hello.decodes)?;
            let deleted = LocalMsg::DeletedTrees(DeletedTrees { ids: Vec::new() }).ty();
            {
                let mut st = lock(&s.state);
                st.agreed = Some(agreed.capabilities);
                st.system = String::from_utf8_lossy(hello.system).into_owned();
                st.takes_deleted = codes.has(deleted);
            }
            s.cv.notify_all();
            // An agent without the mode runs every build plain and never says so: no result
            // needs a sync (journal operations start at 1).
            if !agreed.has(acola_proto::hello::caps::OVERLAY) {
                s.plain_after.store(0, Ordering::Relaxed);
            }
            s.parts.store(
                agreed.has(acola_proto::hello::caps::PACED_READS),
                Ordering::Relaxed,
            );
            if let Some(w) = old_agent_warning(&agreed, s.keeps) {
                eprintln!("{w}");
            }
            // A socket path that is not UTF-8 could not be named to ssh: no extra lanes.
            if let (true, Some(Ok(socket)), Some(token)) = (
                agreed.has(acola_proto::hello::caps::LANES),
                hello.lane_socket.map(std::str::from_utf8),
                &hello.lane_token,
            ) {
                lock(&s.state).lane_offer = Some((socket.to_string(), *token));
            }
            if let Some(time) = hello.time {
                let now = acola_proto::wire_time(SystemTime::now());
                let skew = {
                    let mut g = lock(&s.state);
                    g.skew = g.hello_sent.map(|sent| Skew::measure(sent, now, time));
                    g.skew
                };
                // Before the build's output, which comes after HELLO.
                if let Some(w) = skew.and_then(|k| k.warning()) {
                    s.say(w);
                }
            }
        }
        RemoteMsg::Plain(p) => s.plain_after.store(p.after, Ordering::Relaxed),
        RemoteMsg::CredNeeded(c) => {
            lock(&s.state).cred_needed = Some(String::from_utf8_lossy(c.server).into_owned());
            s.cv.notify_all();
        }
        RemoteMsg::Commit(c) => {
            let reply = match c.error {
                Some(e) => Err(String::from_utf8_lossy(e).into_owned()),
                None => Ok((
                    crate::git::Built {
                        hash: String::from_utf8_lossy(c.hash).into_owned(),
                        fetched: c.fetched,
                        fetch_ms: c.fetch_ms,
                        checkout_ms: c.checkout_ms,
                        rewritten: c.rewritten,
                    },
                    c.config.map(<[u8]>::to_vec),
                )),
            };
            lock(&s.state).commit = Some(reply);
            s.cv.notify_all();
        }
        RemoteMsg::Exit(e) => {
            let mut g = lock(&s.state);
            let stats = e
                .stats
                .iter()
                .map(|s| (String::from_utf8_lossy(s.name).into_owned(), s.value))
                .collect();
            g.exit = Some(Exited {
                end: End::Exit {
                    code: e.code,
                    signal: e.signal,
                },
                stats,
                waits: e.waits,
            });
            s.cv.notify_all();
        }
        _ => {}
    }
    Ok(())
}

/// Whether BYE goes: it confirms that every result is on disk here (overlay-mode V5). After a
/// result that could not be applied the agent keeps them for the next session's reconcile; a
/// file changed here and kept is decided, so it does not hold them back, nor does one after
/// `plain_after` (PLAIN): the build ran without the overlay, and its results are not kept.
fn confirms(durable: bool, plain_after: u64, failures: &[Failure]) -> bool {
    !durable || failures.iter().all(|f| f.kept || f.seq > plain_after)
}

// On socket pairs.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use acola_link::io::Handle;
    use acola_proto::{
        CloseWrite, Exit, Io, NewNode, NodeRef, Read as ReadReq, RemoteHello, WData,
    };
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU32;
    use std::sync::mpsc;

    #[test]
    fn old_agents_are_warned_of_when_outputs_stay_on_the_host() {
        use acola_proto::hello::{Agreed, caps};
        let with = |capabilities| Agreed {
            version: 1,
            capabilities,
        };
        assert!(old_agent_warning(&with(caps::ZSTD), true).is_some());
        assert!(old_agent_warning(&with(caps::ZSTD), false).is_none());
        assert!(old_agent_warning(&with(caps::OVERLAY), true).is_none());
    }

    /// separate-flows 2.1: a peer without PACED_READS gets a bulk reply's pieces whole (as
    /// `job_for`); with it, cut into frames.
    #[test]
    fn a_bulk_reply_is_cut_only_for_a_peer_that_takes_parts() {
        use acola_link::sched::Scheduler;
        let bytes = vec![5u8; 100 << 10];
        let msg = LocalMsg::Data(Data {
            req: Some(3),
            node: NodeRef(9),
            version: 1,
            offset: 0,
            eof: true,
            raw: false,
            bytes: &bytes,
        });
        let LocalMsg::Data(d) = &msg else {
            unreachable!()
        };
        for (job, frames) in [(job_for(&msg), 1), (cut_reply(d), 7)] {
            let mut s = Scheduler::new();
            s.push(job.with_class(Class::C2L));
            let got: Vec<_> = std::iter::from_fn(|| s.pop(|_| true, 16 << 10)).collect();
            assert_eq!(got.len(), frames);
            assert!(got.iter().all(|p| p.class == Class::C2L));
        }
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Sink {
        fn bytes(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    /// A stdout that takes 1 ms a write, so output queues up behind it.
    struct Slow(Sink);

    impl Write for Slow {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            std::thread::sleep(Duration::from_millis(1));
            self.0.write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct Gate {
        entered: bool,
        released: bool,
        data: Vec<u8>,
    }

    /// A stdout whose writes block until it is released: a paused terminal, a pipe nobody reads.
    #[derive(Clone, Default)]
    struct Blocking(Arc<(Mutex<Gate>, Condvar)>);

    impl Blocking {
        /// Waits until a write is blocked.
        fn wait_entered(&self) {
            let (m, cv) = &*self.0;
            let g = cv
                .wait_timeout_while(m.lock().unwrap(), Duration::from_secs(10), |g| !g.entered)
                .unwrap()
                .0;
            assert!(g.entered, "no output reached stdout");
        }

        fn release(&self) {
            self.0.0.lock().unwrap().released = true;
            self.0.1.notify_all();
        }

        fn bytes(&self) -> Vec<u8> {
            self.0.0.lock().unwrap().data.clone()
        }
    }

    impl Write for Blocking {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            let (m, cv) = &*self.0;
            let mut g = m.lock().unwrap();
            g.entered = true;
            cv.notify_all();
            let mut g = cv.wait_while(g, |g| !g.released).unwrap();
            g.data.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A signal source: SIGINT once for each count in `n`, as Ctrl-C would give.
    fn ctrl_c(n: &Arc<AtomicU32>) -> impl Fn() -> Option<SigNum> + Send + 'static {
        let n = n.clone();
        move || {
            let k = n.load(Ordering::SeqCst);
            (k > 0).then(|| {
                n.store(k - 1, Ordering::SeqCst);
                SigNum::Int
            })
        }
    }

    /// `frames` IO frames of 16 KiB, alternating stdout and stderr, each frame its own bytes.
    fn output(frames: usize) -> Vec<(Stream, Vec<u8>)> {
        (0..frames)
            .map(|i| {
                let stream = [Stream::Stdout, Stream::Stderr][i % 2];
                (stream, vec![(i % 251) as u8; 16 << 10])
            })
            .collect()
    }

    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A fake agent: everything the client sends, owned, and a handle to answer with.
    fn agent(
        reader: io::PipeReader,
        writer: io::PipeWriter,
    ) -> (Handle, mpsc::Receiver<(u8, Vec<u8>)>, Link) {
        let (tx, rx) = mpsc::channel();
        let link = Link::start(
            Config::new(false, codec::Config::default()),
            reader,
            writer,
            move |_, ty, body| {
                let _ = tx.send((ty, body.to_vec()));
                Ok(())
            },
        )
        .unwrap();
        (link.handle(), rx, link)
    }

    fn next(rx: &mpsc::Receiver<(u8, Vec<u8>)>, name: &str) -> Vec<u8> {
        loop {
            let (ty, body) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
            if LocalMsg::decode(ty, &body).unwrap().name() == name {
                return body;
            }
        }
    }

    fn decode<'a>(name: &str, body: &'a [u8]) -> LocalMsg<'a> {
        let ty = LocalMsg::MESSAGES
            .iter()
            .find(|m| m.name == name)
            .unwrap()
            .code;
        LocalMsg::decode(ty, body).unwrap()
    }

    #[test]
    fn data_replies_leave_in_order() {
        const CHUNK: usize = acola_proto::CHUNK as usize;
        let (whole, tail) = (vec![1u8; CHUNK], [2u8; 10]);
        let data = |req, offset, eof, bytes| {
            job_for(&LocalMsg::Data(Data {
                req: Some(req),
                node: NodeRef(5),
                version: 1,
                offset,
                eof,
                raw: false,
                bytes,
            }))
        };
        let mut s = acola_link::sched::Scheduler::new();
        s.push(data(9, 0, false, &whole));
        s.push(data(9, CHUNK as u64, false, &whole));
        s.push(data(9, 2 * CHUNK as u64, true, &tail));
        s.push(data(8, 0, true, &tail));
        let mut got = vec![];
        while let Some(p) = s.pop(|_| true, 16 << 10) {
            match LocalMsg::decode(p.ty, &p.body).unwrap() {
                LocalMsg::Data(d) if d.req == Some(9) => got.push((d.offset, d.eof)),
                LocalMsg::Data(_) => {}
                m => panic!("{m:?}"),
            }
        }
        let c = CHUNK as u64;
        assert_eq!(got, vec![(0, false), (c, false), (2 * c, true)]);
    }

    /// A client session against a fake agent, past the handshake: HELLO answered, the
    /// listings down to `sub` and RUN received.
    struct Harness {
        h: Handle,
        rx: mpsc::Receiver<(u8, Vec<u8>)>,
        link: Link,
        client: std::thread::JoinHandle<Outcome>,
        root: NodeRef,
        /// HELLO's store size and FUSE queues.
        store_size: Option<u64>,
        fuse_queues: Option<u32>,
        /// HELLO's extra lanes.
        lanes: Option<u32>,
        /// The pushed listings: each directory and its entries' nodes.
        dirs: Vec<(NodeRef, Vec<NodeRef>)>,
        run_body: Vec<u8>,
    }

    impl Harness {
        fn send(&self, m: RemoteMsg<'_>) {
            self.h.send(Job::message(&m));
        }

        /// As the agent does: EXIT once everything before it has left.
        /// The wait ends early when the lane stops, as it does when the client refuses a frame.
        fn exit(&self, code: Option<i32>, signal: Option<u32>, stats: Vec<acola_proto::Stat<'_>>) {
            self.exit_waits(code, signal, stats, None);
        }

        fn exit_waits(
            &self,
            code: Option<i32>,
            signal: Option<u32>,
            stats: Vec<acola_proto::Stat<'_>>,
            waits: Option<Vec<Wait>>,
        ) {
            self.drained();
            self.send(RemoteMsg::Exit(Exit {
                code,
                signal,
                stats,
                cache: None,
                waits,
            }));
        }

        /// Waits until what was sent has left the agent's queues, or the lane has stopped.
        fn drained(&self) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !self.h.stopped()
                && [Class::U1, Class::U3, Class::U4]
                    .iter()
                    .any(|&c| self.h.queued(c) > 0)
            {
                assert!(
                    Instant::now() < deadline,
                    "the agent's queues did not drain"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        /// For a client that ends on its own (a second Ctrl-C): its outcome and the names of
        /// the messages it sent that were not read yet. Closes the agent's side.
        fn give_up(self) -> (Outcome, Vec<&'static str>) {
            let outcome = self.client.join().unwrap();
            let sent = self
                .rx
                .try_iter()
                .map(|(ty, body)| LocalMsg::decode(ty, &body).unwrap().name())
                .collect();
            self.h.close();
            let _ = self.link.join();
            (outcome, sent)
        }

        /// Closes the agent's side and waits for the client.
        fn end(self) -> Outcome {
            self.h.close();
            let outcome = self.client.join().unwrap();
            let _ = self.link.join();
            outcome
        }
    }

    #[test]
    fn half_the_workers_at_most_wait_for_room() {
        let room = Room::new(8);
        assert!((0..4).all(|_| room.enter()));
        assert!(!room.enter(), "the fifth sends on");
        room.leave();
        assert!(room.enter());
        assert!(Room::new(1).enter(), "one worker may wait");
    }

    /// A tree with the working directory `sub`.
    fn tree() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("sub")).unwrap();
        t
    }

    /// The parameters for a session in `tree` that runs `make` in `sub`.
    fn params(tree: &Path, read_only: bool) -> Params {
        let reg = tempfile::tempdir().unwrap();
        let entry = acola_local::Registry::at(reg.path())
            .identify(tree, 1)
            .unwrap();
        Params {
            tree: Arc::new(Tree::open(tree).unwrap()),
            entry,
            cwd: "sub".into(),
            argv: vec!["make".into()],
            env: vec![("LANG".into(), "C".into())],
            umask: 0o027,
            trace: None,
            read_only,
            keep_setid: false,
            breadth: 0,
            output_dirs: Vec::new(),
            push_files: None,
            log_waits: false,
            pull_files: Vec::new(),
            store_size: None,
            fuse_queues: None,
            git_index: None,
            lanes: 1,
            same_path: None,
            same_path_explicit: false,
            host_overlay: false,
            dial: None,
            outputs: Outputs::default(),
            temp_log: None,
            git: None,
            deleted: None,
        }
    }

    fn start(
        params: Params,
        stdout: Box<dyn Write + Send>,
        stderr: Box<dyn Write + Send>,
        signal: impl Fn() -> Option<SigNum> + Send + 'static,
    ) -> Harness {
        start_with(params, stdout, stderr, signal, Hooks::default())
    }

    fn start_with(
        params: Params,
        stdout: Box<dyn Write + Send>,
        stderr: Box<dyn Write + Send>,
        signal: impl Fn() -> Option<SigNum> + Send + 'static,
        hooks: Hooks,
    ) -> Harness {
        let decodes = acola_proto::hello::decodes::<LocalMsg>();
        start_as(params, stdout, stderr, signal, hooks, decodes)
    }

    /// [`start_with`] an agent whose HELLO lists `decodes`.
    fn start_as(
        params: Params,
        stdout: Box<dyn Write + Send>,
        stderr: Box<dyn Write + Send>,
        signal: impl Fn() -> Option<SigNum> + Send + 'static,
        hooks: Hooks,
        decodes: Option<[u8; 32]>,
    ) -> Harness {
        let (from_agent, to_client) = io::pipe().unwrap();
        let (from_client, to_agent) = io::pipe().unwrap();
        let (h, rx, link) = agent(from_client, to_client);
        // An agent asked for lanes offers its socket.
        let offer = params.lanes > 1;
        let client = std::thread::spawn(move || {
            run_with(params, from_agent, to_agent, stdout, stderr, signal, hooks).unwrap()
        });

        // RUN may overtake HELLO (both C0); what comes first is kept.
        let recv = || rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut early = std::collections::VecDeque::new();
        let body = loop {
            let (ty, body) = recv();
            if LocalMsg::decode(ty, &body).unwrap().name() == "HELLO" {
                break body;
            }
            early.push_back((ty, body));
        };
        let LocalMsg::Hello(hello) = decode("HELLO", &body) else {
            unreachable!()
        };
        h.send(Job::message(&RemoteMsg::Hello(RemoteHello {
            head: HelloHead::ours(OFFER),
            system: b"linux",
            arch: b"x86_64",
            cpu: 0,
            cache: None,
            staging_free: 1 << 30,
            lane_token: offer.then_some(LANE_TOKEN),
            decodes,
            lane_socket: offer.then_some(&b"/run/x.sock"[..]),
            time: Some(acola_proto::wire_time(SystemTime::now())),
        })));
        // The listings down to the working directory, and RUN naming it.
        let (mut dirs, mut run_body) = (Vec::new(), None);
        while run_body.is_none() || dirs.len() < 2 {
            let (ty, body) = early.pop_front().unwrap_or_else(recv);
            match LocalMsg::decode(ty, &body).unwrap() {
                LocalMsg::Dir(d) => {
                    dirs.push((d.dir, d.entries.iter().map(|e| e.node).collect::<Vec<_>>()))
                }
                LocalMsg::Run(_) => run_body = Some(body),
                m => panic!("{m:?} before RUN"),
            }
        }
        Harness {
            root: hello.root,
            store_size: hello.store_size,
            fuse_queues: hello.fuse_queues,
            lanes: hello.lanes,
            h,
            rx,
            link,
            client,
            dirs,
            run_body: run_body.unwrap(),
        }
    }

    #[test]
    fn a_build_runs_reads_writes_and_exits() {
        let t = tree();
        std::fs::write(t.path().join("sub/f"), "source").unwrap();
        let (stdout, stderr) = (Sink::default(), Sink::default());
        let a = start(
            Params {
                log_waits: true,
                store_size: Some(1 << 30),
                fuse_queues: Some(0),
                git_index: Some(false),
                same_path: Some("/Users/u/proj".into()),
                same_path_explicit: true,
                host_overlay: true,
                outputs: Outputs {
                    known: true,
                    overlay: true,
                    overlay_explicit: true,
                    ..Default::default()
                },
                ..params(t.path(), false)
            },
            Box::new(stdout.clone()),
            Box::new(stderr.clone()),
            || None,
        );
        let (rx, dirs) = (&a.rx, &a.dirs);
        let send = |m: RemoteMsg<'_>| a.send(m);
        assert_eq!(
            (dirs[0].0, a.store_size, a.fuse_queues),
            (a.root, Some(1 << 30), Some(0))
        );
        let sub = dirs[0].1[0];
        let LocalMsg::Run(r) = decode("RUN", &a.run_body) else {
            unreachable!()
        };
        assert_eq!(
            (r.cwd, r.argv[0], r.env[0].name, r.umask, r.log_waits),
            (sub, &b"make"[..], &b"LANG"[..], Some(0o027), Some(true))
        );
        assert_eq!(
            (
                r.same_path,
                r.same_path_explicit,
                r.host_overlay,
                r.git_index
            ),
            (
                Some(&b"/Users/u/proj"[..]),
                Some(true),
                Some(true),
                Some(false)
            )
        );
        assert_eq!((r.overlay, r.overlay_explicit), (Some(true), Some(true)));

        // A read of sub/f, output, and a new file sub/new.
        let f = dirs[1].1[0];
        send(RemoteMsg::Read(ReadReq {
            req: 9,
            node: f,
            version: 0,
            offset: 0,
            length: 1 << 20,
            whole: true,
        }));
        let data = next(rx, "DATA");
        let LocalMsg::Data(d) = decode("DATA", &data) else {
            unreachable!()
        };
        assert_eq!((d.req, d.bytes), (Some(9), &b"source"[..]));
        send(RemoteMsg::Io(Io {
            stream: Stream::Stdout,
            bytes: b"out\n",
        }));
        send(RemoteMsg::Io(Io {
            stream: Stream::Stderr,
            bytes: b"err\n",
        }));
        let obj = NodeRef::remote(1);
        send(RemoteMsg::Create(NewNode {
            seq: 1,
            parent: sub,
            name: b"new",
            object: obj,
            mode: 0o644,
        }));
        send(RemoteMsg::CloseWrite(CloseWrite {
            seq: 2,
            object: obj,
            content: 7,
            size: 5,
            hash: None,
            delta: None,
        }));
        send(mtime(3, obj));
        send(RemoteMsg::WData(WData {
            content: 7,
            offset: 0,
            bytes: b"hello",
        }));
        let waited = Wait {
            node: sub,
            kind: acola_proto::ItemKind::Data,
            start_us: 5,
            wait_us: 113_000,
        };
        a.exit_waits(
            Some(3),
            None,
            vec![acola_proto::Stat {
                name: b"uploads",
                value: 1,
            }],
            Some(vec![waited.clone()]),
        );
        next(rx, "BYE");
        let outcome = a.end();
        assert_eq!(outcome.code(), 3);
        assert_eq!(outcome.stats, [("uploads".to_string(), 1)]);
        assert_eq!(outcome.waits, Some(vec![waited]));
        // The fake agent's clock is this one: no warning on stderr.
        let skew = outcome.skew.unwrap();
        assert!(
            skew.offset.unsigned_abs() <= skew.bound as u64 + 1,
            "{skew:?}"
        );
        assert_eq!(*stdout.0.lock().unwrap(), b"out\n");
        assert_eq!(*stderr.0.lock().unwrap(), b"err\n");
        assert_eq!(std::fs::read(t.path().join("sub/new")).unwrap(), b"hello");
    }

    const LANE_TOKEN: Secret<32> = Secret([5; 32]);

    /// Extra lanes over socket pairs: the agent's ends go to the test. The forward fails, or
    /// its lanes close before the agent answers, when told to.
    struct PairDial {
        to_agent: mpsc::Sender<std::os::unix::net::UnixStream>,
        forward: bool,
        streamlocal_closes: bool,
    }

    impl acola_link::lanes::Dial for PairDial {
        fn forward(&mut self) -> std::result::Result<(), String> {
            match self.forward {
                true => Ok(()),
                false => Err("refused".into()),
            }
        }
        fn streamlocal(&mut self) -> io::Result<acola_link::lanes::Stream> {
            let (a, b) = std::os::unix::net::UnixStream::pair()?;
            if !self.streamlocal_closes {
                let _ = self.to_agent.send(b);
            }
            acola_link::lanes::Stream::socket(a)
        }
        fn stub(&mut self) -> io::Result<acola_link::lanes::Stream> {
            let (a, b) = std::os::unix::net::UnixStream::pair()?;
            let _ = self.to_agent.send(b);
            acola_link::lanes::Stream::socket(a)
        }
        fn cancel(&mut self) {}
    }

    fn lane_params(t: &Path, forward: bool, streamlocal_closes: bool) -> (Params, LaneConns) {
        let (tx, rx) = mpsc::channel();
        let p = Params {
            lanes: 2,
            dial: Some(Box::new(move |socket: &str| {
                assert_eq!(socket, "/run/x.sock");
                Box::new(PairDial {
                    to_agent: tx,
                    forward,
                    streamlocal_closes,
                }) as Box<dyn acola_link::lanes::Dial + Send>
            })),
            ..params(t, false)
        };
        (p, rx)
    }

    type LaneConns = mpsc::Receiver<std::os::unix::net::UnixStream>;

    /// The agent's side of the next extra lane: its number and link.
    fn agent_lane(conns: &LaneConns) -> (u32, Link) {
        join_lane(asked_lane(conns))
    }

    /// The next extra lane's CONNECT, not answered yet.
    fn asked_lane(conns: &LaneConns) -> (u32, std::os::unix::net::UnixStream) {
        let mut c = conns.recv_timeout(Duration::from_secs(10)).unwrap();
        let n = acola_link::lanes::read_connect(&mut c, &LANE_TOKEN).unwrap();
        (n, c)
    }

    /// Answers a lane's CONNECT: its number and link.
    fn join_lane((n, c): (u32, std::os::unix::net::UnixStream)) -> (u32, Link) {
        let r = c.try_clone().unwrap();
        let cfg = Config {
            lane: n,
            ..Config::new(false, codec::Config::default())
        };
        let link =
            Link::start(cfg, r, acola_link::lanes::SocketWriter(c), |_, _, _| Ok(())).unwrap();
        (n, link)
    }

    /// separate-flows 2.3: once the bulk lanes are up, a large READ's reply goes on them, cut,
    /// and lane 0 carries no byte of it.
    #[test]
    fn a_large_reply_goes_on_a_bulk_lane() {
        let t = tree();
        // Over 50 ms at a LAN's 1 GB/s: bulk whatever the pipes measured.
        let size: u64 = 96 << 20;
        std::fs::write(t.path().join("big"), vec![3u8; size as usize]).unwrap();
        let (p, conns) = lane_params(t.path(), true, false);
        let a = start(p, Box::new(io::sink()), Box::new(io::sink()), || None);
        let got = Arc::new(AtomicU64::new(0));
        let lane = |conns: &LaneConns| {
            let c = conns.recv_timeout(Duration::from_secs(10)).unwrap();
            let mut r = c.try_clone().unwrap();
            let n = acola_link::lanes::read_connect(&mut r, &LANE_TOKEN).unwrap();
            let cfg = Config {
                lane: n,
                ..Config::new(false, codec::Config::default())
            };
            let got = got.clone();
            Link::start(
                cfg,
                r,
                acola_link::lanes::SocketWriter(c),
                move |_, ty, body| {
                    if let LocalMsg::Data(d) = LocalMsg::decode(ty, body).unwrap() {
                        assert_eq!(d.req, Some(2));
                        got.fetch_add(d.bytes.len() as u64, Ordering::SeqCst);
                    }
                    Ok(())
                },
            )
            .unwrap()
        };
        let lanes = [lane(&conns), lane(&conns)];
        a.send(RemoteMsg::Lookup(acola_proto::Lookup {
            req: 1,
            dir: a.root,
            name: b"big",
        }));
        let body = next(&a.rx, "ENTRY");
        let LocalMsg::Entry(e) = decode("ENTRY", &body) else {
            unreachable!()
        };
        let node = e.found.unwrap().node;
        a.send(RemoteMsg::Read(ReadReq {
            req: 2,
            node,
            version: 0,
            offset: 0,
            length: size,
            whole: false,
        }));
        let end = Instant::now() + Duration::from_secs(60);
        while got.load(Ordering::SeqCst) < size {
            assert!(Instant::now() < end, "{} bytes", got.load(Ordering::SeqCst));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(got.load(Ordering::SeqCst), size);
        for (ty, body) in a.rx.try_iter() {
            let m = LocalMsg::decode(ty, &body).unwrap();
            assert!(!matches!(m, LocalMsg::Data(_)), "DATA on lane 0");
        }
        a.exit(Some(0), None, vec![]);
        for l in &lanes {
            l.handle().close();
        }
        let outcome = a.end();
        assert_eq!(outcome.code(), 0, "{:?}", outcome.end);
        let r = outcome.lanes.unwrap();
        let bulk: u64 = r.lanes.iter().map(|l| l.1[Class::C2L as usize]).sum();
        // Compressed on the wire: counted in C2L, none on lane 0 (no DATA came there).
        assert!(bulk > 0, "{r:?}");
    }

    /// A result whose content comes in two halves on the two extra lanes, after EXIT has left
    /// on lane 0: the client applies it whole, since it waits for the lanes' ends.
    fn results_on_extra_lanes(forward: bool, streamlocal_closes: bool) -> Outcome {
        let t = tree();
        let (p, conns) = lane_params(t.path(), forward, streamlocal_closes);
        let a = start(p, Box::new(io::sink()), Box::new(io::sink()), || None);
        assert_eq!(a.lanes, Some(2));
        let mut lanes = vec![agent_lane(&conns), agent_lane(&conns)];
        lanes.sort_by_key(|l| l.0);
        assert_eq!(lanes.iter().map(|l| l.0).collect::<Vec<_>>(), [1, 2]);
        let sub = a.dirs[0].1[0];
        let obj = NodeRef::remote(1);
        a.send(RemoteMsg::Create(NewNode {
            seq: 1,
            parent: sub,
            name: b"new",
            object: obj,
            mode: 0o644,
        }));
        a.send(RemoteMsg::CloseWrite(CloseWrite {
            seq: 2,
            object: obj,
            content: 7,
            size: 10,
            hash: None,
            delta: None,
        }));
        a.send(mtime(3, obj));
        a.exit(Some(0), None, vec![]);
        std::thread::sleep(Duration::from_millis(200));
        for ((_, l), (offset, bytes)) in lanes.iter().zip([(0, b"hello"), (5, b"world")]) {
            l.handle().send(Job::wdata(acola_link::WDataOut {
                content: 7,
                offset,
                bytes: bytes.to_vec(),
            }));
            l.handle().close();
        }
        next(&a.rx, "BYE");
        let outcome = a.end();
        assert_eq!(
            outcome.code(),
            0,
            "{:?} {:?}",
            outcome.end,
            outcome.failures
        );
        assert_eq!(
            std::fs::read(t.path().join("sub/new")).unwrap(),
            b"helloworld"
        );
        for (_, l) in lanes {
            l.join().unwrap();
        }
        outcome
    }

    #[test]
    fn results_on_extra_lanes_over_streamlocal() {
        let o = results_on_extra_lanes(true, false);
        let r = o.lanes.unwrap();
        assert_eq!(
            (r.mechanism, r.why.len()),
            (acola_link::lanes::Mechanism::Streamlocal, 0)
        );
        // Result data came on lanes 1 and 2, none of the client's demand traffic went there.
        assert!(r.lanes.iter().all(|l| l.2 > 0), "{r:?}");
        for (_, sent, _) in &r.lanes {
            assert_eq!(sent[Class::C1 as usize] + sent[Class::C2 as usize], 0);
        }
    }

    #[test]
    fn the_stub_after_a_refused_forward_or_a_closed_first_lane() {
        let r = results_on_extra_lanes(false, false).lanes.unwrap();
        assert_eq!(r.mechanism, acola_link::lanes::Mechanism::Stub);
        assert_eq!(r.why, ["streamlocal: refused"]);
        let r = results_on_extra_lanes(true, true).lanes.unwrap();
        assert_eq!(r.mechanism, acola_link::lanes::Mechanism::Stub);
        assert_eq!(r.why, ["streamlocal: closed before the agent answered"]);
    }

    /// The build ends while a lane joins: results the agent sent on it are applied.
    #[test]
    fn results_on_a_lane_answered_after_exit() {
        let t = tree();
        let (p, conns) = lane_params(t.path(), true, false);
        let a = start(p, Box::new(io::sink()), Box::new(io::sink()), || None);
        let asked = asked_lane(&conns);
        let obj = NodeRef::remote(1);
        a.send(RemoteMsg::Create(NewNode {
            seq: 1,
            parent: a.dirs[0].1[0],
            name: b"new",
            object: obj,
            mode: 0o644,
        }));
        a.send(RemoteMsg::CloseWrite(CloseWrite {
            seq: 2,
            object: obj,
            content: 7,
            size: 5,
            hash: None,
            delta: None,
        }));
        a.send(mtime(3, obj));
        a.exit(Some(0), None, vec![]);
        std::thread::sleep(Duration::from_millis(300));
        let (_, l) = join_lane(asked);
        l.handle().send(Job::wdata(acola_link::WDataOut {
            content: 7,
            offset: 0,
            bytes: b"hello".to_vec(),
        }));
        l.handle().close();
        next(&a.rx, "BYE");
        let outcome = a.end();
        assert_eq!(outcome.code(), 0, "{:?}", outcome.failures);
        assert_eq!(std::fs::read(t.path().join("sub/new")).unwrap(), b"hello");
    }

    #[test]
    fn a_failed_extra_lane_loses_the_session() {
        let t = tree();
        let (p, conns) = lane_params(t.path(), true, false);
        let a = start(p, Box::new(io::sink()), Box::new(io::sink()), || None);
        let (_, l1) = agent_lane(&conns);
        let (_, _l2) = agent_lane(&conns);
        // The agent sends a demand request on an extra lane: the client refuses it.
        l1.handle()
            .send(Job::message(&RemoteMsg::GetAttr(acola_proto::GetAttr {
                req: 1,
                node: a.root,
            })));
        // The client ends the session itself; closing lane 0 only lets it finish.
        std::thread::sleep(Duration::from_secs(1));
        let outcome = a.end();
        match &outcome.end {
            End::Lost(why) => assert!(why.contains("GETATTR on lane"), "{why}"),
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn the_walk_pushes_the_other_listings_after_run() {
        let t = tree();
        for d in ["sub/x", "other", "out"] {
            std::fs::create_dir(t.path().join(d)).unwrap();
        }
        let mut p = params(t.path(), false);
        (p.breadth, p.output_dirs) = (1, vec!["out".into()]);
        let a = start(p, Box::new(io::sink()), Box::new(io::sink()), || None);
        let pushed: Vec<NodeRef> = (0..2)
            .map(|_| {
                let body = next(&a.rx, "DIR");
                let LocalMsg::Dir(d) = decode("DIR", &body) else {
                    unreachable!()
                };
                assert_eq!(d.req, None);
                d.dir
            })
            .collect();
        // `sub/x`, in the working directory, before `other`.
        assert_eq!(pushed[0], a.dirs[1].1[0]);
        assert_ne!(pushed[1], pushed[0]);
        a.exit(Some(0), None, vec![]);
        let outcome = a.end();
        let b = outcome.breadth.unwrap();
        // The root's 3 entries and `sub`'s 1, pushed before RUN; `sub/x` and `other` are empty.
        assert_eq!((b.listings, b.entries), (2, 4));
    }

    #[test]
    fn the_walk_pushes_named_files() {
        let t = tree();
        std::fs::write(t.path().join("sub/Kconfig"), "config X").unwrap();
        std::fs::write(t.path().join("sub/other"), "x").unwrap();
        let mut p = params(t.path(), false);
        p.breadth = 1;
        p.push_files = Some(Arc::new(|p: &Path| p.ends_with("Kconfig")));
        let a = start(p, Box::new(io::sink()), Box::new(io::sink()), || None);
        let body = next(&a.rx, "DATA");
        let LocalMsg::Data(d) = decode("DATA", &body) else {
            unreachable!()
        };
        assert_eq!((d.req, d.bytes), (None, &b"config X"[..]));
        a.exit(Some(0), None, vec![]);
        let b = a.end().breadth.unwrap();
        assert_eq!((b.files, b.file_bytes), (1, 8));
    }

    #[test]
    fn a_read_only_session_refuses_results() {
        // Results before EXIT, and results after it.
        for exit_first in [false, true] {
            let t = tree();
            // A stdout that blocks keeps the client from ending the session after EXIT, as the
            // agent stops sending once the client closes its side.
            let stdout = Blocking::default();
            let a = start(
                params(t.path(), true),
                Box::new(stdout.clone()),
                Box::new(Sink::default()),
                || None,
            );
            if exit_first {
                a.send(RemoteMsg::Io(Io {
                    stream: Stream::Stdout,
                    bytes: b"out\n",
                }));
                stdout.wait_entered();
                a.exit(Some(0), None, vec![]);
            } else {
                stdout.release();
            }
            let sub = a.dirs[0].1[0];
            let obj = NodeRef(NodeRef::REMOTE | 1);
            a.send(RemoteMsg::Create(NewNode {
                seq: 1,
                parent: sub,
                name: b"new",
                object: obj,
                mode: 0o644,
            }));
            a.send(RemoteMsg::CloseWrite(CloseWrite {
                seq: 2,
                object: obj,
                content: 7,
                size: 5,
                hash: None,
                delta: None,
            }));
            a.send(mtime(3, obj));
            a.send(RemoteMsg::WData(WData {
                content: 7,
                offset: 0,
                bytes: b"hello",
            }));
            if exit_first {
                // The results reach the client before it sends BYE.
                a.drained();
                std::thread::sleep(Duration::from_millis(100));
                stdout.release();
            } else {
                a.exit(Some(0), None, vec![]);
            }
            let outcome = a.end();
            let End::Lost(why) = &outcome.end else {
                panic!("exit first {exit_first}: {:?}", outcome.end)
            };
            assert!(why.contains("read-only"), "{why}");
            assert_eq!(outcome.code(), 255);
            // Nothing applied, not even a temporary file.
            let names = |d: &Path| -> Vec<_> {
                std::fs::read_dir(d)
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect()
            };
            assert_eq!(names(t.path()), ["sub"]);
            assert!(names(&t.path().join("sub")).is_empty());
        }
    }

    /// stdout blocks with more than the queue's worth of output on its way: the first Ctrl-C
    /// still goes to the agent, and once stdout drains every byte comes out before the exit.
    #[test]
    fn ctrl_c_is_forwarded_while_stdout_is_blocked() {
        let t = tree();
        let (stdout, stderr) = (Blocking::default(), Sink::default());
        let signals = Arc::new(AtomicU32::new(0));
        let a = start(
            params(t.path(), false),
            Box::new(stdout.clone()),
            Box::new(stderr.clone()),
            ctrl_c(&signals),
        );
        let out: Vec<_> = output(256)
            .into_iter()
            .map(|(_, b)| (Stream::Stdout, b))
            .collect();
        for (stream, bytes) in &out {
            a.send(RemoteMsg::Io(Io {
                stream: *stream,
                bytes,
            }));
        }
        stdout.wait_entered();
        // Time for the reader to fill the queue and wait behind it.
        std::thread::sleep(Duration::from_millis(300));
        signals.store(1, Ordering::SeqCst);
        let body = next(&a.rx, "SIGNAL");
        let LocalMsg::Signal(sig) = decode("SIGNAL", &body) else {
            unreachable!()
        };
        assert_eq!(sig.signal, SigNum::Int);

        stdout.release();
        a.exit(None, Some(2), vec![]);
        next(&a.rx, "BYE");
        let outcome = a.end();
        assert_eq!(outcome.code(), 130);
        assert!(!outcome.gave_up);
        assert_eq!(stdout.bytes(), concat(&out));
        assert!(stderr.bytes().is_empty());
    }

    /// A second Ctrl-C ends the session even though stdout never drains.
    #[test]
    fn a_second_ctrl_c_ends_the_session_while_stdout_is_blocked() {
        let t = tree();
        let stdout = Blocking::default();
        let signals = Arc::new(AtomicU32::new(0));
        let a = start(
            params(t.path(), false),
            Box::new(stdout.clone()),
            Box::new(Sink::default()),
            ctrl_c(&signals),
        );
        for (_, bytes) in &output(256) {
            a.send(RemoteMsg::Io(Io {
                stream: Stream::Stdout,
                bytes,
            }));
        }
        stdout.wait_entered();
        signals.store(2, Ordering::SeqCst);
        next(&a.rx, "SIGNAL");
        let (outcome, _) = a.give_up();
        assert!(outcome.gave_up);
        assert_eq!(outcome.end, End::Lost("interrupted twice".into()));
        assert_eq!(outcome.code(), 255);
        stdout.release();
    }

    /// After EXIT, with stdout blocked: two Ctrl-Cs stop waiting for it. Output is lost, so
    /// the session ends as interrupted (255) without BYE, not with the build's status.
    #[test]
    fn two_ctrl_cs_after_exit_end_the_session_while_stdout_is_blocked() {
        let t = tree();
        let stdout = Blocking::default();
        // The trace shows when the client has read EXIT.
        let traces = tempfile::tempdir().unwrap();
        let (p, trace) = traced(t.path(), traces.path());
        let signals = Arc::new(AtomicU32::new(0));
        let a = start(
            p,
            Box::new(stdout.clone()),
            Box::new(Sink::default()),
            ctrl_c(&signals),
        );
        a.send(RemoteMsg::Io(Io {
            stream: Stream::Stdout,
            bytes: b"out\n",
        }));
        stdout.wait_entered();
        a.exit(Some(0), None, vec![]);
        // Once the client has read EXIT, signals only count; none is forwarded.
        wait_read(&trace, "EXIT");
        signals.store(2, Ordering::SeqCst);
        let (outcome, sent) = a.give_up();
        assert!(outcome.gave_up);
        assert_eq!(outcome.end, End::Lost("interrupted twice".into()));
        assert_eq!(outcome.code(), 255);
        assert!(
            !sent.contains(&"SIGNAL"),
            "EXIT was not read first: {sent:?}"
        );
        assert!(!sent.contains(&"BYE"), "{sent:?}");
        stdout.release();
    }

    /// 4 MiB of interleaved stdout and stderr, four times the queue, to a stdout slower than
    /// the link: all of it is written, in the order sent, before the session returns.
    #[test]
    fn large_output_is_complete_and_in_order() {
        let t = tree();
        let both = Sink::default();
        let a = start(
            params(t.path(), false),
            Box::new(Slow(both.clone())),
            Box::new(Slow(both.clone())),
            || None,
        );
        let out = output(256);
        for (stream, bytes) in &out {
            a.send(RemoteMsg::Io(Io {
                stream: *stream,
                bytes,
            }));
        }
        a.exit(Some(0), None, vec![]);
        next(&a.rx, "BYE");
        let outcome = a.end();
        assert_eq!(outcome.code(), 0);
        let got = both.bytes();
        assert_eq!(got.len(), 4 << 20);
        assert!(got == concat(&out), "output out of order");
    }

    /// The bytes of `frames`, in order.
    fn concat(frames: &[(Stream, Vec<u8>)]) -> Vec<u8> {
        frames.iter().flat_map(|(_, b)| b.iter().copied()).collect()
    }

    /// A stream that fails every write with `errno`.
    struct Failing(i32);

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(self.0))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Sends `frames` of output, then EXIT with `code`, and ends the session.
    fn output_then_exit(
        stdout: Box<dyn Write + Send>,
        stderr: Box<dyn Write + Send>,
        frames: &[(Stream, &[u8])],
        code: i32,
    ) -> Outcome {
        let t = tree();
        let a = start(params(t.path(), false), stdout, stderr, || None);
        for &(stream, bytes) in frames {
            a.send(RemoteMsg::Io(Io { stream, bytes }));
        }
        a.exit(Some(code), None, vec![]);
        next(&a.rx, "BYE");
        a.end()
    }

    /// `| head`: stdout closes early. The rest of stdout goes, stderr is still written, and the
    /// build's status stands.
    #[test]
    fn a_closed_stdout_keeps_the_build_status() {
        let stderr = Sink::default();
        let outcome = output_then_exit(
            Box::new(Failing(libc::EPIPE)),
            Box::new(stderr.clone()),
            &[
                (Stream::Stdout, b"a"),
                (Stream::Stderr, b"b"),
                (Stream::Stdout, b"c"),
                (Stream::Stderr, b"d"),
            ],
            3,
        );
        assert_eq!(outcome.output_error, None);
        assert_eq!(outcome.code(), 3);
        assert_eq!(stderr.bytes(), b"bd");
    }

    /// Any other error writing the output (here EIO) is reported and exits 70; the other
    /// stream is still written.
    #[test]
    fn an_output_error_exits_70() {
        let stderr = Sink::default();
        let outcome = output_then_exit(
            Box::new(Failing(libc::EIO)),
            Box::new(stderr.clone()),
            &[
                (Stream::Stdout, b"a"),
                (Stream::Stderr, b"b"),
                (Stream::Stdout, b"c"),
                (Stream::Stderr, b"d"),
            ],
            0,
        );
        let e = outcome.output_error.as_deref().unwrap();
        assert!(e.starts_with("writing the build's stdout: "), "{e}");
        assert_eq!(outcome.code(), 70);
        assert_eq!(stderr.bytes(), b"bd");
    }

    /// A rewritten output comes back as a delta against the client's file (delta-copy-back):
    /// the client answers with its signature, builds the file and says it is done.
    #[test]
    fn a_delta_rebuilds_the_file() {
        use acola_local::delta;
        let t = tree();
        let old = acola_proto::fuzz::Rng(1).bytes(2 << 20);
        std::fs::write(t.path().join("sub/big"), &old).unwrap();
        let mut new = old.clone();
        new.splice(1 << 20..1 << 20, *b"inserted");
        let a = start(
            params(t.path(), false),
            Box::new(Sink::default()),
            Box::new(Sink::default()),
            || None,
        );
        let big = a.dirs[1].1[0];
        a.send(RemoteMsg::CloseWrite(CloseWrite {
            seq: 1,
            object: big,
            content: 7,
            size: new.len() as u64,
            hash: Some(*blake3::hash(&new).as_bytes()),
            delta: Some(true),
        }));
        a.send(mtime(2, big));
        let sig = loop {
            let (ty, body) = a.rx.recv_timeout(Duration::from_secs(30)).unwrap();
            match LocalMsg::decode(ty, &body).unwrap() {
                LocalMsg::Signature(s) => break (s.size, s.block, s.sums.to_vec()),
                LocalMsg::Applied(r) => assert!(r.hashed.is_empty(), "no hash answer"),
                _ => {}
            }
        };
        assert_eq!(sig.0, old.len() as u64);
        let ix = delta::Index::new(sig.0, sig.1, &sig.2).unwrap();
        let mut f = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut f, &new).unwrap();
        let mut parts = Vec::new();
        delta::scan(&ix, &f, new.len() as u64, &mut |p| {
            delta::add(&mut parts, p);
            true
        })
        .unwrap();
        let pieces = parts.iter().map(delta::Part::piece).collect();
        a.send(RemoteMsg::Delta(acola_proto::Delta {
            content: 7,
            offset: 0,
            pieces,
        }));
        loop {
            let (ty, body) = a.rx.recv_timeout(Duration::from_secs(30)).unwrap();
            if let LocalMsg::DeltaEnd(e) = LocalMsg::decode(ty, &body).unwrap() {
                assert_eq!((e.content, e.refetch), (7, false));
                break;
            }
        }
        a.exit(Some(0), None, vec![]);
        next(&a.rx, "BYE");
        let outcome = a.end();
        assert_eq!(outcome.code(), 0, "{:?}", outcome.failures);
        assert!(std::fs::read(t.path().join("sub/big")).unwrap() == new);
    }

    /// The applier hashes a file the build announced, to see whether it may keep it; a READ
    /// sent after that CLOSE_WRITE is answered while the applier is busy with it.
    #[test]
    fn a_read_is_answered_while_a_large_file_is_hashed() {
        const SIZE: usize = 4 << 20;
        let t = tree();
        std::fs::write(t.path().join("sub/big"), vec![7u8; SIZE]).unwrap();
        // The applier is held on the CLOSE_WRITE, as a long hash would hold it, until the
        // READ is answered (at most 10 s): the order does not depend on how fast it hashes.
        let answered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ans = answered.clone();
        let hooks = Hooks {
            before_apply: Some(Box::new(move |_| {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !ans.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
            })),
        };
        let a = start_with(
            params(t.path(), false),
            Box::new(Sink::default()),
            Box::new(Sink::default()),
            || None,
            hooks,
        );
        let big = a.dirs[1].1[0];
        // The build rewrote big; its hash is not big's, so the whole file is hashed to find out.
        a.send(RemoteMsg::CloseWrite(CloseWrite {
            seq: 1,
            object: big,
            content: 7,
            size: SIZE as u64,
            hash: Some([0; 32]),
            delta: None,
        }));
        // On the wire before the READ, which would overtake it in the agent's queue.
        while a.h.queued(Class::U3) > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        a.send(RemoteMsg::Read(ReadReq {
            req: 9,
            node: big,
            version: 0,
            offset: 0,
            length: 16,
            whole: false,
        }));
        let mut seen = Vec::new();
        while seen.len() < 2 {
            let (ty, body) = a.rx.recv_timeout(Duration::from_secs(30)).unwrap();
            match LocalMsg::decode(ty, &body).unwrap() {
                LocalMsg::Data(d) if d.req == Some(9) => {
                    seen.push("DATA");
                    answered.store(true, Ordering::SeqCst);
                }
                LocalMsg::Applied(r) if !r.hashed.is_empty() => {
                    assert!(!r.hashed[0].have);
                    seen.push("APPLIED");
                }
                _ => {}
            }
        }
        assert_eq!(seen, ["DATA", "APPLIED"]);
        // The content never comes: the file stays as it was, and that is a failure.
        a.exit(Some(0), None, vec![]);
        next(&a.rx, "BYE");
        let outcome = a.end();
        assert_eq!(outcome.code(), 70);
        assert!(
            outcome.failures[0].detail.contains("content never arrived"),
            "{:?}",
            outcome.failures
        );
        assert_eq!(
            std::fs::metadata(t.path().join("sub/big")).unwrap().len(),
            SIZE as u64
        );
    }

    /// Parameters as [`params`] gives, with a trace file: it shows what the client has read.
    fn traced(tree: &Path, traces: &Path) -> (Params, PathBuf) {
        let trace = traces.join("trace");
        let mut p = params(tree, false);
        p.trace = Some(File::create(&trace).unwrap());
        (p, trace)
    }

    /// The SETATTR an agent sends after each CLOSE_WRITE.
    fn mtime(seq: u64, object: NodeRef) -> RemoteMsg<'static> {
        RemoteMsg::SetAttr(acola_proto::SetAttr {
            seq,
            object,
            mode: None,
            size: None,
            atime: None,
            mtime: Some(1),
        })
    }

    /// Waits until the client has read a message named `name`.
    fn wait_read(trace: &Path, name: &str) {
        let line = format!("< 0x{:02x} {name} ", remote_code(name));
        wait_until(&format!("the client reads {name}"), || {
            std::fs::read_to_string(trace).unwrap().contains(&line)
        });
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "not in time: {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn remote_code(name: &str) -> u8 {
        RemoteMsg::MESSAGES
            .iter()
            .find(|m| m.name == name)
            .unwrap()
            .code
    }

    /// Two Ctrl-Cs: the first goes to the build as SIGNAL, the second ends the session without
    /// waiting for the agent (no BYE), as interrupted.
    #[test]
    fn a_second_ctrl_c_ends_the_session() {
        let t = tree();
        let signals = Arc::new(AtomicU32::new(0));
        let a = start(
            params(t.path(), false),
            Box::new(Sink::default()),
            Box::new(Sink::default()),
            ctrl_c(&signals),
        );
        signals.store(2, Ordering::SeqCst);
        let (outcome, sent) = a.give_up();
        assert!(outcome.gave_up);
        assert_eq!(outcome.end, End::Lost("interrupted twice".into()));
        assert_eq!(outcome.code(), 255);
        assert!(sent.contains(&"SIGNAL"), "{sent:?}");
        assert!(!sent.contains(&"BYE"), "{sent:?}");
    }

    /// One Ctrl-C after EXIT, while the output is still being written, is not forwarded (the
    /// build is gone) and keeps the build's status.
    #[test]
    fn a_ctrl_c_after_exit_keeps_the_build_status() {
        let t = tree();
        let traces = tempfile::tempdir().unwrap();
        let (p, trace) = traced(t.path(), traces.path());
        let stdout = Blocking::default();
        let signals = Arc::new(AtomicU32::new(0));
        let a = start(
            p,
            Box::new(stdout.clone()),
            Box::new(Sink::default()),
            ctrl_c(&signals),
        );
        a.send(RemoteMsg::Io(Io {
            stream: Stream::Stdout,
            bytes: b"out\n",
        }));
        stdout.wait_entered();
        a.exit(Some(3), None, vec![]);
        wait_read(&trace, "EXIT");
        signals.store(1, Ordering::SeqCst);
        wait_until("the signal is polled", || {
            signals.load(Ordering::SeqCst) == 0
        });
        stdout.release();
        next(&a.rx, "BYE");
        let outcome = a.end();
        assert!(!outcome.gave_up);
        assert_eq!(outcome.code(), 3);
        assert_eq!(stdout.bytes(), b"out\n");
    }

    /// The applier, held on its first result.
    #[derive(Default)]
    struct Hold {
        held: std::sync::atomic::AtomicBool,
        /// The stop let it go.
        released: std::sync::atomic::AtomicBool,
    }

    impl Hold {
        /// Waits until the applier took its first result: a stop before that drops the result.
        fn wait(&self) {
            wait_until("the applier takes a result", || {
                self.held.load(Ordering::SeqCst)
            });
        }
    }

    /// Hooks that hold the applier on its first result, as a long hash would, until it is
    /// stopped (at most 10 s).
    fn hold_the_applier(hold: &Arc<Hold>) -> Hooks {
        let hold = hold.clone();
        Hooks {
            before_apply: Some(Box::new(move |stop| {
                if hold.held.swap(true, Ordering::SeqCst) {
                    return;
                }
                let deadline = Instant::now() + Duration::from_secs(10);
                while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                (hold.released).store(stop.load(Ordering::SeqCst), Ordering::SeqCst);
            })),
        }
    }

    fn create_new(a: &Harness) {
        a.send(RemoteMsg::Create(NewNode {
            seq: 1,
            parent: a.dirs[0].1[0],
            name: b"new",
            object: NodeRef(NodeRef::REMOTE | 1),
            mode: 0o644,
        }));
    }

    /// A second Ctrl-C while the applier is busy stops it and does not wait for it.
    #[test]
    fn a_second_ctrl_c_does_not_wait_for_the_applier() {
        let t = tree();
        let traces = tempfile::tempdir().unwrap();
        let (p, trace) = traced(t.path(), traces.path());
        let signals = Arc::new(AtomicU32::new(0));
        let hold = Arc::<Hold>::default();
        let a = start_with(
            p,
            Box::new(Sink::default()),
            Box::new(Sink::default()),
            ctrl_c(&signals),
            hold_the_applier(&hold),
        );
        create_new(&a);
        wait_read(&trace, "CREATE");
        hold.wait();
        signals.store(2, Ordering::SeqCst);
        let (outcome, _) = a.give_up();
        assert!(
            hold.released.load(Ordering::SeqCst),
            "the applier was not stopped"
        );
        assert!(outcome.gave_up);
        assert_eq!(outcome.code(), 255);
        assert!(!t.path().join("sub/new").exists());
    }

    /// The same once EXIT has come: Ctrl-C before it, a second one while the results before it
    /// are still being applied.
    #[test]
    fn a_second_ctrl_c_after_exit_does_not_wait_for_the_applier() {
        let t = tree();
        let traces = tempfile::tempdir().unwrap();
        let (p, trace) = traced(t.path(), traces.path());
        let signals = Arc::new(AtomicU32::new(0));
        let hold = Arc::<Hold>::default();
        let a = start_with(
            p,
            Box::new(Sink::default()),
            Box::new(Sink::default()),
            ctrl_c(&signals),
            hold_the_applier(&hold),
        );
        signals.store(1, Ordering::SeqCst);
        next(&a.rx, "SIGNAL");
        create_new(&a);
        a.exit(None, Some(2), vec![]);
        wait_read(&trace, "EXIT");
        hold.wait();
        signals.store(1, Ordering::SeqCst);
        let (outcome, sent) = a.give_up();
        assert!(
            hold.released.load(Ordering::SeqCst),
            "the applier was not stopped"
        );
        assert!(outcome.gave_up);
        assert_eq!(outcome.end, End::Lost("interrupted twice".into()));
        assert_eq!(outcome.code(), 255);
        assert!(!sent.contains(&"BYE"), "{sent:?}");
        assert!(!t.path().join("sub/new").exists());
    }

    #[test]
    fn a_kept_local_file_does_not_hold_back_the_confirmation() {
        let f = |kept| Failure {
            seq: 1,
            errno: 5,
            detail: "x".into(),
            kept,
        };
        let all = u64::MAX;
        assert!(confirms(false, all, &[f(false)]));
        assert!(confirms(true, all, &[]));
        assert!(confirms(true, all, &[f(true)]));
        assert!(!confirms(true, all, &[f(true), f(false)]));
        // After PLAIN only the start's results need the confirmation.
        assert!(confirms(true, 0, &[f(false)]));
        assert!(!confirms(true, 1, &[f(false)]));
    }

    /// A session of `make` whose search for deleted trees is `find`, with an agent that lists
    /// `decodes`.
    fn with_deleted(
        t: &Path,
        find: impl FnOnce() -> Vec<[u8; 16]> + Send + 'static,
        decodes: Option<[u8; 32]>,
    ) -> Harness {
        let p = Params {
            deleted: Some(Box::new(find)),
            ..params(t, false)
        };
        let sink = || Box::new(Sink::default());
        start_as(p, sink(), sink(), || None, Hooks::default(), decodes)
    }

    fn ids(n: u32) -> Vec<[u8; 16]> {
        (0..n).map(|i| u128::from(i).to_be_bytes()).collect()
    }

    #[test]
    fn deleted_trees_are_reported_in_messages_of_1024() {
        let t = tree();
        let a = with_deleted(
            t.path(),
            || ids(1025),
            acola_proto::hello::decodes::<LocalMsg>(),
        );
        let mut got = Vec::new();
        // The scheduler sends the shorter one first.
        let mut lens = Vec::new();
        for _ in 0..2 {
            let body = next(&a.rx, "DELETED_TREES");
            let LocalMsg::DeletedTrees(d) = decode("DELETED_TREES", &body) else {
                unreachable!()
            };
            lens.push(d.ids.len());
            got.extend(d.ids);
        }
        lens.sort_unstable();
        got.sort_unstable();
        assert_eq!((lens, got), (vec![1, 1024], ids(1025)));
        a.exit(Some(0), None, vec![]);
        next(&a.rx, "BYE");
        assert_eq!(a.end().code(), 0);
    }

    #[test]
    fn deleted_trees_are_not_reported_to_an_agent_that_does_not_decode_them() {
        let t = tree();
        let all = acola_proto::hello::Codes::table(LocalMsg::MESSAGES);
        let code = LocalMsg::DeletedTrees(DeletedTrees { ids: vec![] }).ty();
        let but: Vec<u8> = (0..=255).filter(|&c| all.has(c) && c != code).collect();
        for decodes in [Some(acola_proto::hello::Codes::of(&but).0), None] {
            let (found, searched) = mpsc::channel();
            let find = move || {
                let _ = found.send(());
                ids(3)
            };
            let a = with_deleted(t.path(), find, decodes);
            searched.recv_timeout(Duration::from_secs(10)).unwrap();
            // Several turns of the client's loop.
            std::thread::sleep(Duration::from_millis(100));
            a.exit(Some(0), None, vec![]);
            loop {
                let (ty, body) = a.rx.recv_timeout(Duration::from_secs(10)).unwrap();
                match LocalMsg::decode(ty, &body).unwrap().name() {
                    "BYE" => break,
                    name => assert_ne!(name, "DELETED_TREES"),
                }
            }
            assert_eq!(a.end().code(), 0);
        }
    }

    /// A path on a dead network mount.
    #[test]
    fn a_search_for_deleted_trees_that_never_returns_holds_nothing_up() {
        let t = tree();
        let (_never, wait) = mpsc::channel::<()>();
        let a = with_deleted(
            t.path(),
            move || {
                let _ = wait.recv();
                ids(1)
            },
            acola_proto::hello::decodes::<LocalMsg>(),
        );
        let start = Instant::now();
        a.exit(Some(3), None, vec![]);
        next(&a.rx, "BYE");
        assert_eq!(a.end().code(), 3);
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn exit_codes() {
        let o = |end, failures: Vec<Failure>| Outcome {
            end,
            stats: Vec::new(),
            failures,
            classes: Vec::new(),
            rtt: None,
            rate: None,
            gave_up: false,
            output_error: None,
            breadth: None,
            waits: None,
            elapsed: Duration::ZERO,
            lanes: None,
            skew: None,
            built: None,
        };
        let exit = |code, signal| End::Exit { code, signal };
        assert_eq!(o(exit(Some(2), None), vec![]).code(), 2);
        assert_eq!(o(exit(None, Some(9)), vec![]).code(), 137);
        assert_eq!(o(End::Lost("x".into()), vec![]).code(), 255);
        assert_eq!(o(End::Refused("x".into()), vec![]).code(), 255);
        let f = Failure {
            seq: 1,
            errno: 5,
            detail: "x".into(),
            kept: false,
        };
        assert_eq!(o(exit(Some(0), None), vec![f.clone()]).code(), 70);
        assert_eq!(o(exit(Some(0), None), vec![]).code(), 0);
        assert_eq!(o(exit(Some(1), None), vec![]).code(), 1);
        assert_eq!(o(exit(Some(255), None), vec![]).code(), 255);
        // Out of range: not truncated (256 would read as success).
        assert_eq!(o(exit(Some(256), None), vec![]).code(), 255);
        assert_eq!(o(exit(Some(-1), None), vec![]).code(), 255);
        assert_eq!(o(exit(None, None), vec![]).code(), 255);
        assert_eq!(o(exit(None, Some(1)), vec![]).code(), 129);
        assert_eq!(o(exit(None, Some(127)), vec![]).code(), 255);
        assert_eq!(o(exit(None, Some(200)), vec![]).code(), 255);
        assert_eq!(o(End::Lost("x".into()), vec![f.clone()]).code(), 255);
        assert_eq!(o(exit(None, Some(9)), vec![f]).code(), 70);
        // So do results the agent could not send back.
        let unsent = |end, name: &str, n| Outcome {
            stats: vec![(name.into(), n)],
            ..o(end, vec![])
        };
        for name in ["overlay_failed", "pull_failed"] {
            assert_eq!(unsent(exit(Some(0), None), name, 1).code(), 70);
            assert_eq!(unsent(exit(Some(3), None), name, 2).code(), 70);
            assert_eq!(unsent(exit(Some(0), None), name, 0).code(), 0);
            assert_eq!(unsent(End::Lost("x".into()), name, 1).code(), 255);
        }
        // Output that could not be written counts as a result that could not be applied.
        let unwritten = |end| Outcome {
            output_error: Some("writing the build's stdout: x".into()),
            ..o(end, vec![])
        };
        assert_eq!(unwritten(exit(Some(0), None)).code(), 70);
        assert_eq!(unwritten(exit(Some(3), None)).code(), 70);
        assert_eq!(unwritten(exit(None, Some(9))).code(), 70);
        assert_eq!(unwritten(End::Lost("x".into())).code(), 255);
    }

    #[test]
    fn skew_from_hello() {
        const S: i64 = 1_000_000_000;
        // Sent at 100 s, the reply at 100.2 s, the host's clock read in between.
        let at = |host| Skew::measure(100 * S, 100 * S + S / 5, host);
        let k = at(105 * S + S / 10);
        assert_eq!((k.offset, k.bound), (5 * S, S / 10));
        assert_eq!(
            k.warning().unwrap(),
            "acola: the build host's clock is 5.0 s ahead of this machine's: builds that compare mtimes (make, cargo) can miss edits or rebuild too much; sync both clocks (NTP)\n"
        );
        let behind = at(97 * S).warning().unwrap();
        assert!(behind.contains("3.1 s behind this machine's"), "{behind}");
        // In step, or apart by no more than a second beyond the bound: no warning.
        assert_eq!(at(100 * S + S / 10).warning(), None);
        assert_eq!(at(101 * S + S / 5).warning(), None);
        // A slow round trip widens the bound: 2 s off within ±1.5 s is not certain enough.
        let slow = Skew::measure(100 * S, 103 * S, 103 * S + S / 2);
        assert_eq!(
            (slow.offset, slow.bound, slow.warning()),
            (2 * S, 3 * S / 2, None)
        );
        // A clock stepped back between HELLOs, or a host's nonsense time, does not overflow.
        assert_eq!(Skew::measure(100 * S, 99 * S, 100 * S).bound, S / 2);
        assert!(Skew::measure(0, 0, i64::MIN).warning().is_some());
    }

    /// A writer that takes at most 3 bytes a call, and fails with EINTR and EAGAIN in between.
    struct Fussy {
        calls: usize,
        got: Vec<u8>,
    }

    impl Write for Fussy {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            match self.calls % 3 {
                1 => Err(io::ErrorKind::Interrupted.into()),
                2 => Err(io::ErrorKind::WouldBlock.into()),
                _ => {
                    let n = b.len().min(3);
                    self.got.extend_from_slice(&b[..n]);
                    Ok(n)
                }
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_fully_retries_and_keeps_the_count() {
        let mut w = Fussy {
            calls: 0,
            got: Vec::new(),
        };
        write_fully(&mut w, b"0123456789").unwrap();
        assert_eq!(w.got, b"0123456789");
        let e = write_fully(&mut Sink0, b"x").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::WriteZero);
    }

    /// A writer that takes nothing.
    struct Sink0;

    impl Write for Sink0 {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Ok(0)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A git build against a fake agent (change git-source): the client's half of HELLO, GIT,
    /// CRED_NEEDED and COMMIT, then RUN from the commit's plan.
    struct GitRun {
        h: Handle,
        rx: mpsc::Receiver<(u8, Vec<u8>)>,
        link: Link,
        client: std::thread::JoinHandle<Outcome>,
    }

    const MARKER: &[u8] = b"tok-MARKER-4711";

    fn git_run(tree: &Path, trace: Option<File>, stderr: Sink, agent_caps: u64) -> GitRun {
        let mut p = params(tree, false);
        p.cwd = PathBuf::new();
        p.trace = trace;
        p.git = Some(GitStart {
            url: "https://h:1/o/r".into(),
            rev: "main".into(),
            host: "bh".into(),
            credential: Box::new(|| {
                Ok(Some(crate::git::Login {
                    user: b"u".to_vec().into(),
                    secret: MARKER.to_vec().into(),
                }))
            }),
            plan: Box::new(|config| {
                assert_eq!(config, Some(&b"x = 1"[..]));
                Ok(crate::git::Plan {
                    outputs: Outputs {
                        known: true,
                        dirs: vec!["target".into()],
                        ..Outputs::default()
                    },
                    ..Default::default()
                })
            }),
        });
        let (from_agent, to_client) = io::pipe().unwrap();
        let (from_client, to_agent) = io::pipe().unwrap();
        let (h, rx, link) = agent(from_client, to_client);
        let client = std::thread::spawn(move || {
            run_with(
                p,
                from_agent,
                to_agent,
                Box::new(Sink::default()),
                Box::new(stderr),
                || None,
                Hooks::default(),
            )
            .unwrap()
        });
        next(&rx, "HELLO");
        h.send(Job::message(&RemoteMsg::Hello(RemoteHello {
            head: HelloHead::ours(agent_caps),
            system: b"linux",
            arch: b"x86_64",
            cpu: 0,
            cache: None,
            staging_free: 1 << 30,
            lane_token: None,
            decodes: acola_proto::hello::decodes::<LocalMsg>(),
            lane_socket: None,
            time: None,
        })));
        GitRun {
            h,
            rx,
            link,
            client,
        }
    }

    fn commit<'a>(hash: &'a [u8], error: Option<&'a [u8]>) -> RemoteMsg<'a> {
        RemoteMsg::Commit(acola_proto::Commit {
            hash,
            config: Some(b"x = 1"),
            error,
            fetched: Some(5),
            fetch_ms: 7,
            checkout_ms: 3,
            rewritten: 2,
        })
    }

    #[test]
    fn a_git_build_asks_for_its_commit_then_runs() {
        let t = tempfile::tempdir().unwrap();
        let trace_path = t.path().join("trace");
        let tree = t.path().join("r");
        std::fs::create_dir(&tree).unwrap();
        let stderr = Sink::default();
        let g = git_run(
            &tree,
            Some(File::create(&trace_path).unwrap()),
            stderr.clone(),
            OFFER,
        );
        let body = next(&g.rx, "GIT");
        let LocalMsg::Git(src) = decode("GIT", &body) else {
            unreachable!()
        };
        assert_eq!((src.url, src.rev), (&b"https://h:1/o/r"[..], &b"main"[..]));
        // Another server gets no credential; the repository's gets it.
        for (server, has) in [(&b"evil:1"[..], false), (&b"h:1"[..], true)] {
            g.h.send(Job::message(&RemoteMsg::CredNeeded(
                acola_proto::CredNeeded { server },
            )));
            let body = next(&g.rx, "CRED");
            let LocalMsg::Cred(c) = decode("CRED", &body) else {
                unreachable!()
            };
            assert_eq!(c.server, server);
            assert_eq!(c.login.is_some(), has);
            if let Some(l) = c.login {
                assert_eq!((l.user, l.secret.0), (&b"u"[..], MARKER));
            }
        }
        let hash = "ab".repeat(20);
        g.h.send(Job::message(&commit(hash.as_bytes(), None)));
        let body = next(&g.rx, "RUN");
        let LocalMsg::Run(run) = decode("RUN", &body) else {
            unreachable!()
        };
        assert_eq!(run.outputs, Some(vec![&b"target"[..]]));
        assert_eq!(run.argv, [&b"make"[..]]);
        g.h.send(Job::message(&RemoteMsg::Exit(Exit {
            code: Some(0),
            signal: None,
            stats: vec![],
            cache: None,
            waits: None,
        })));
        g.h.close();
        let o = g.client.join().unwrap();
        let _ = g.link.join();
        assert_eq!(o.code(), 0);
        let built = o.built.unwrap();
        assert_eq!(
            (built.hash, built.fetched, built.rewritten),
            (hash.clone(), Some(5), 2)
        );
        let err = String::from_utf8(stderr.bytes()).unwrap();
        assert!(err.contains(&format!("acola: main is {hash}")), "{err}");
        // The trace names CRED, never its contents.
        let trace = std::fs::read(&trace_path).unwrap();
        let text = String::from_utf8_lossy(&trace);
        assert!(text.contains(" CRED "), "{text}");
        assert!(!trace.windows(MARKER.len()).any(|w| w == MARKER));
    }

    #[test]
    fn a_commit_the_agent_could_not_get_stops_before_run() {
        let t = tempfile::tempdir().unwrap();
        let g = git_run(t.path(), None, Sink::default(), OFFER);
        next(&g.rx, "GIT");
        g.h.send(Job::message(&commit(
            b"",
            Some(b"h:1 has no branch or tag main"),
        )));
        let o = g.client.join().unwrap();
        let sent: Vec<&str> = (g.rx.try_iter())
            .map(|(ty, b)| LocalMsg::decode(ty, &b).unwrap().name())
            .collect();
        g.h.close();
        let _ = g.link.join();
        assert_eq!(o.end, End::Refused("h:1 has no branch or tag main".into()));
        assert_eq!(o.code(), 255);
        assert!(!sent.contains(&"RUN"), "{sent:?}");
    }

    #[test]
    fn git_on_another_system_needs_a_linux_host_not_an_update() {
        for (system, name) in [("macos", "macOS"), ("freebsd", "FreeBSD")] {
            assert_eq!(
                no_git("bh", system),
                format!("--git needs a Linux build host; bh runs {name}")
            );
        }
        assert!(no_git("bh", "linux").contains("acola --install bh"));
    }

    #[test]
    fn an_agent_without_git_is_named_with_its_update() {
        let t = tempfile::tempdir().unwrap();
        let g = git_run(
            t.path(),
            None,
            Sink::default(),
            OFFER & !acola_proto::hello::caps::GIT,
        );
        let o = g.client.join().unwrap();
        let sent: Vec<&str> = (g.rx.try_iter())
            .map(|(ty, b)| LocalMsg::decode(ty, &b).unwrap().name())
            .collect();
        g.h.close();
        let _ = g.link.join();
        let End::Refused(why) = &o.end else {
            panic!("{:?}", o.end)
        };
        assert!(why.contains("acola --install bh"), "{why}");
        assert!(!sent.contains(&"GIT") && !sent.contains(&"RUN"), "{sent:?}");
    }
}
