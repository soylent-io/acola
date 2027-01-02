//! `acola-agent session`: the build host's side of a session (design.md D2, D13, D21). It
//! answers HELLO, mounts the tree for the build in its namespaces, runs RUN's command with its
//! output in IO frames, forwards SIGNAL, uploads results, and sends EXIT after the last of them.

use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use acola_link::io::{Handle, Link};
use acola_link::lane::Config;
use acola_link::lanes::{LaneSet, Router};
use acola_link::{Error, Job, Result, WDataOut, codec};
use acola_proto::hello::{OFFER, caps, cpu};
use acola_proto::{
    Class, Commit, Exit, HelloHead, Io, LocalMsg, Message, NodeRef, Plain, RemoteHello, RemoteMsg,
    Secret, SigNum, Stat, Stream,
};

#[cfg(target_os = "macos")]
use crate::feed::Fed;
use crate::feed::Feed;
use crate::fs::{CopyThread, Fs, Inval, Upstream};
use crate::git::cred::Credential;
use crate::lanes::LaneSocket;
use crate::overlay::{self, Host, Keep, RealDisk};
use crate::platform::{self, Launch};
use crate::replay::Replay;
use crate::staging::{OPEN_CAP, Staging};
use crate::stream;
use crate::{samepath, store, workdir};
use acola_proto::PullKind;
use acola_tools::{Kind, Pull, PullRules};

/// IO frames hold at most this much (D21).
/// Result bytes copy-back stages ahead of the uploads (overlay-mode V3).
const COPY_BACK_AHEAD: u64 = 16 << 20;
const IO_FRAME: usize = 16 << 10;
/// The pipes are read while less than this much output waits to be sent (D21).
const IO_QUEUE: usize = 1 << 20;
/// IO frames of both streams keep the order the agent read them in.
const IO_KEY: u64 = u64::MAX;
/// Upload data queued ahead of the link; the uploader refills it once half has left.
const UPLOAD_ROOM: usize = 2 << 20;
/// The uploader looks for files due to upload this often (D13).
const UPLOAD_TICK: Duration = Duration::from_millis(10);

pub struct Options {
    pub home: PathBuf,
    /// The agent's own binary.
    pub agent: PathBuf,
    pub read_only: bool,
    /// Added to git's environment (change git-source): a test server's CA file.
    pub git_env: Vec<(OsString, OsString)>,
    /// Starts the removal of these deleted trees' state ([`crate::sweep::start`]).
    pub sweep: crate::sweep::Start,
}

/// git as the agent runs it (change git-source G8).
fn git_for(opts: &Options) -> crate::git::Git {
    crate::git::Git {
        agent: opts.agent.clone(),
        extra_env: opts.git_env.clone(),
        cancel: None,
    }
}

/// What this agent offers: builds of a commit where it runs them (change git-source).
fn offer() -> u64 {
    if cfg!(target_os = "linux") {
        OFFER
    } else {
        OFFER & !caps::GIT
    }
}

/// The lanes as the file system's upstream: result data on the extra lanes, when there are.
impl Upstream for Router {
    fn send(&self, msg: &RemoteMsg<'_>) {
        self.zero.send(Job::message(msg));
    }
    fn wdata(&self, content: u64, offset: u64, bytes: Vec<u8>) {
        self.lane(Class::U4).send(Job::wdata(WDataOut {
            content,
            offset,
            bytes,
        }));
    }
    fn bulk(&self, msg: &RemoteMsg<'_>) {
        self.lane(Class::U4).send(Job::message(msg));
    }
    fn queued(&self, class: Class) -> usize {
        self.lane(class).queued(class)
    }
    fn wait_below(&self, class: Class, limit: usize, timeout: Duration) -> bool {
        self.lane(class).wait_below(class, limit, timeout)
    }
    fn link_rate(&self) -> f64 {
        Router::link_rate(self)
    }
}

/// RUN, owned.
struct RunCmd {
    argv: Vec<OsString>,
    cwd: NodeRef,
    env: Vec<(OsString, OsString)>,
    umask: Option<u32>,
    log_waits: bool,
    git_index: bool,
    /// The client's path for the build, and whether the setting was explicit (change
    /// same-path).
    same_path: Option<PathBuf>,
    same_path_explicit: bool,
    /// RUN's output directories and pull rules (change pull-files), and whether it named any
    /// rule.
    rules: PullRules,
    pulls: bool,
    /// The client asks for the overlay mode, and whether `.acola` set it (overlay-mode V1).
    overlay: bool,
    overlay_explicit: bool,
    /// The host's entry in the client's `config.toml` has `overlay = true` (freebsd-overlay G7).
    host_overlay: bool,
    /// The client sends its outputs (it sent `overlay`): the host state is kept (V12).
    host_state: bool,
    /// Output directories and file globs of `.acola` (overlay-mode V2).
    outputs: Vec<Vec<u8>>,
    output_globs: Vec<Vec<u8>>,
}

impl RunCmd {
    /// The rules with `.acola`'s file globs of host outputs (pull-files P8, git-source G5).
    fn rules_with_globs(&self) -> PullRules {
        let globs: Vec<String> = (self.output_globs.iter())
            .filter_map(|g| String::from_utf8(g.clone()).ok())
            .collect();
        self.rules.clone().with_globs(&globs).unwrap_or_else(|e| {
            warn(format!("pull: outputs: {e}"));
            self.rules.clone()
        })
    }
}

#[derive(Default)]
struct Shared {
    /// Set once the rest of HELLO's state is.
    fs: OnceLock<Arc<Fs>>,
    work: OnceLock<PathBuf>,
    /// Keeps the tree from removal while the session runs (D24).
    tree: OnceLock<workdir::TreeLock>,
    run: Mutex<Option<RunCmd>>,
    /// The process group to signal, once the build runs, and the signal waiting for it.
    signal: Mutex<(Option<u32>, Option<i32>)>,
    /// Readers of `/dev/fuse`, from HELLO's `fuse_queues`.
    fuse_queues: OnceLock<usize>,
    bye: AtomicBool,
    cv: Condvar,
    lock: Mutex<()>,
    /// The extra lanes that joined (D4), their links, and the socket they join on.
    extra: LaneSet,
    /// The extra lanes were closed at the end: their stop no longer means a lost session.
    extra_closed: AtomicBool,
    extra_links: Mutex<Vec<(u32, Link)>>,
    lane_socket: OnceLock<LaneSocket>,
    /// The client decodes PLAIN (D5).
    client_plain: AtomicBool,
    /// GIT: the repository's URL and the revision (change git-source G6).
    git: Mutex<Option<(String, String)>>,
    /// CRED's server and credential, until the fetch takes it (G7).
    cred: Mutex<Option<(Vec<u8>, Option<Credential>)>>,
    /// DELETED_TREES: the client's trees whose folder is deleted.
    deleted: Arc<crate::sweep::Reported>,
}

impl Shared {
    fn notify(&self) {
        let _g = self.lock.lock().unwrap();
        self.cv.notify_all();
    }

    /// Waits until `ready` holds or a lane has stopped; false if one stopped first.
    fn wait(&self, h: &Handle, timeout: Duration, ready: impl Fn() -> bool) -> bool {
        let end = Instant::now() + timeout;
        let mut g = self.lock.lock().unwrap();
        while !ready() {
            if self.lost(h) || Instant::now() >= end {
                return false;
            }
            g = self
                .cv
                .wait_timeout(g, Duration::from_millis(20))
                .unwrap()
                .0;
        }
        true
    }

    /// Lane 0 has stopped, or an extra lane that took results: they may be gone, so the session
    /// is. An extra lane that stops before carrying any (the client gave up on it) is not.
    fn lost(&self, h: &Handle) -> bool {
        h.stopped() || (!self.extra_closed.load(Ordering::SeqCst) && self.extra.lost(Class::U4))
    }

    fn close_extra(&self) {
        let _links = self.extra_links.lock().unwrap();
        self.extra_closed.store(true, Ordering::SeqCst);
        self.extra.close();
    }

    /// Opens the lane socket for up to `wanted` extra lanes; its path and the lane token.
    fn open_lanes(self: &Arc<Self>, home: &Path, wanted: u32) -> io::Result<(Vec<u8>, Secret<32>)> {
        let mut token = [0u8; 32];
        crate::lanes::random(&mut token)?;
        let socket = LaneSocket::bind(home)?;
        let path = socket.path.as_os_str().as_encoded_bytes().to_vec();
        let weak = Arc::downgrade(self);
        let key = Secret(token);
        let token = key;
        socket.serve(move |conn| {
            let Ok((n, (r, w))) = crate::lanes::accept(conn, &key) else {
                return;
            };
            let Some(s) = weak.upgrade() else { return };
            if n > wanted {
                return;
            }
            let cfg = Config {
                lane: n,
                ..Config::new(false, codec::Config::default())
            };
            // Under the links' lock: a lane joins before the lanes close, or not at all; a lane
            // number is taken again only once its lane has stopped (the client gave up on it).
            let mut links = s.extra_links.lock().unwrap();
            if s.extra_closed.load(Ordering::SeqCst)
                || links.iter().any(|(m, l)| *m == n && !l.handle().stopped())
            {
                return;
            }
            let s2 = Arc::downgrade(&s);
            match Link::start(cfg, r, w, move |_, ty, body| extra_frame(&s2, n, ty, body)) {
                Ok(link) => {
                    s.extra.add(link.handle());
                    links.push((n, link));
                    drop(links);
                    s.notify();
                }
                Err(e) => warn(format!("lane {n}: {e}")),
            }
        })?;
        let _ = self.lane_socket.set(socket);
        Ok((path, token))
    }

    /// Ends the extra lanes after the session: no more joins, the socket removed, and their
    /// links joined once the client has closed them (at most 10 s).
    fn end_lanes(&self) {
        if let Some(s) = self.lane_socket.get() {
            s.close();
        }
        self.close_extra();
        let links = std::mem::take(&mut *self.extra_links.lock().unwrap());
        let end = Instant::now() + Duration::from_secs(10);
        for (_, l) in links {
            let _ = l.join_until(end);
        }
    }
}

/// A frame on an extra lane: pushed contents and signatures (D4), and READ replies, which this
/// agent takes there as it offers PACED_READS (separate-flows F5).
fn extra_frame(s: &std::sync::Weak<Shared>, lane: u32, ty: u8, body: &[u8]) -> Result<()> {
    let msg = LocalMsg::decode(ty, body)?;
    match (&msg, s.upgrade().and_then(|s| s.fs.get().cloned())) {
        (LocalMsg::Data(_) | LocalMsg::Signature(_), Some(fs)) => {
            fs.on_msg(&msg);
            Ok(())
        }
        _ => Err(Error::Peer(format!("{} on lane {lane}", msg.name()))),
    }
}

/// Runs a session on `input` and `output` (the agent's stdin and stdout).
pub fn run(
    opts: Options,
    input: impl Read + Send + 'static,
    output: impl io::Write + Send + 'static,
) -> Result<()> {
    if let Err(e) = platform::raise_nofile() {
        warn(format!("open files limit: {e}"));
    }
    let shared = Arc::new(Shared::default());
    let s = shared.clone();
    let opts = Arc::new(opts);
    let o = opts.clone();
    let link = Link::start(
        Config::new(false, codec::Config::default()),
        input,
        output,
        move |h, ty, body| frame(h, &s, &o, ty, body),
    )?;
    let h = link.handle();
    let result = session(&h, &shared, &opts);
    shared.end_lanes();
    // The staged files go now, not with the last reference to the file system.
    if let Some(fs) = shared.fs.get() {
        fs.remove_staging();
    }
    if let Some(Err(e)) = shared.tree.get().map(|t| t.touch()) {
        warn(format!("the tree's last use: {e}"));
    }
    crate::sweep::after_session(&opts, &shared.deleted);
    h.close();
    match &result {
        Ok(()) => {
            let joined = link.join();
            // No session started, e.g. HELLO refused (D5): the lane's error says why.
            if shared.fs.get().is_none() {
                return joined;
            }
            // A session the lane ended, e.g. by a panic: say why on stderr, which ssh shows.
            if let Err(e) = joined {
                warn(e);
            }
        }
        // The client waits for EXIT, so its end of the stream never comes: exiting (the
        // caller reports the error) ends the ssh channel, and with it the client's session.
        Err(_) => {
            let end = Instant::now() + Duration::from_secs(10);
            while !h.stopped() && Instant::now() < end {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    result
}

fn frame(h: &Handle, s: &Arc<Shared>, opts: &Options, ty: u8, body: &[u8]) -> Result<()> {
    let msg = LocalMsg::decode(ty, body)?;
    match &msg {
        LocalMsg::Hello(hello) => {
            let (agreed, codes) =
                acola_proto::hello::settle::<RemoteMsg>(&hello.head, hello.decodes)?;
            let plain = RemoteMsg::Plain(Plain { after: 0 }).ty();
            s.client_plain.store(codes.has(plain), Ordering::Relaxed);
            let root = workdir::work_root(&opts.home);
            let (work, tree) = workdir::open_tree(&root, &hello.tree_id)?;
            let root = root.clone();
            let (home, git) = (opts.home.clone(), git_for(opts));
            // Other trees' state unused for long goes now (D24), then the repository caches
            // no tree uses (git-source G3), off the lane's thread.
            thread::spawn(move || {
                let now = std::time::SystemTime::now();
                let _ = workdir::expire(&root, now, workdir::MAX_AGE);
                crate::git::expire_all(&git, &home, now);
            });
            let staging = Staging::new(&work, OPEN_CAP)?;
            let free = platform::free_space(staging.dir());
            let fs = Fs::new(
                hello.root,
                &hello.root_attr,
                staging,
                store::cap(hello.store_size),
                opts.read_only,
                Arc::new(Router::new(h.clone(), s.extra.clone())),
                Arc::new(CopyThread::new("acola-copy")?),
                Arc::new(CopyThread::new("acola-delta")?),
            );
            fs.take_deltas(agreed.has(caps::DELTA));
            let cpus = thread::available_parallelism().map_or(1, |n| n.get());
            let _ = s.fuse_queues.set(fuse_queues(hello.fuse_queues, cpus));
            let _ = s.work.set(work);
            let _ = s.tree.set(tree);
            let wanted = hello.lanes.unwrap_or(0).min(acola_proto::LANES_MAX - 1);
            let lanes = if agreed.has(caps::LANES) && wanted > 0 {
                s.open_lanes(&opts.home, wanted)
                    .inspect_err(|e| warn(format!("no extra lanes: {e}")))
                    .ok()
            } else {
                None
            };
            let (lane_socket, lane_token) = lanes.unzip();
            // Last: RUN may come before HELLO, and the session starts once both are here.
            let _ = s.fs.set(fs);
            h.send(Job::message(&RemoteMsg::Hello(RemoteHello {
                head: HelloHead::ours(offer()),
                system: std::env::consts::OS.as_bytes(),
                arch: std::env::consts::ARCH.as_bytes(),
                cpu: if acola_link::cipher::cpu_has_aes() {
                    cpu::AES
                } else {
                    0
                },
                cache: None,
                staging_free: free,
                lane_token,
                decodes: acola_proto::hello::decodes::<LocalMsg>(),
                lane_socket: lane_socket.as_deref(),
                time: Some(acola_proto::wire_time(std::time::SystemTime::now())),
            })));
        }
        LocalMsg::Run(r) => {
            let rules = pull_rules(r).map_err(Error::Peer)?;
            *s.run.lock().unwrap() = Some(RunCmd {
                argv: r
                    .argv
                    .iter()
                    .map(|a| OsString::from_vec(a.to_vec()))
                    .collect(),
                cwd: r.cwd,
                env: r
                    .env
                    .iter()
                    .map(|e| {
                        (
                            OsString::from_vec(e.name.to_vec()),
                            OsString::from_vec(e.value.to_vec()),
                        )
                    })
                    .collect(),
                umask: r.umask,
                log_waits: r.log_waits == Some(true),
                git_index: r.git_index != Some(false),
                same_path: r
                    .same_path
                    .map(|p| PathBuf::from(OsString::from_vec(p.to_vec()))),
                same_path_explicit: r.same_path_explicit == Some(true),
                rules,
                pulls: r.pull_files.as_ref().is_some_and(|f| !f.is_empty()),
                overlay: r.overlay == Some(true),
                host_overlay: r.host_overlay == Some(true),
                overlay_explicit: r.overlay_explicit == Some(true),
                host_state: r.overlay.is_some(),
                outputs: r.outputs.iter().flatten().map(|d| d.to_vec()).collect(),
                output_globs: r
                    .output_globs
                    .iter()
                    .flatten()
                    .map(|g| g.to_vec())
                    .collect(),
            });
        }
        LocalMsg::Signal(sig) => {
            let n = match sig.signal {
                SigNum::Int => libc::SIGINT,
                SigNum::Term => libc::SIGTERM,
                SigNum::Hup => libc::SIGHUP,
            };
            let mut g = s.signal.lock().unwrap();
            g.1 = Some(n);
            if let Some(pgid) = g.0 {
                platform::signal_build(pgid, n);
            }
        }
        LocalMsg::Bye(_) => s.bye.store(true, Ordering::SeqCst),
        LocalMsg::DeletedTrees(d) => s.deleted.add(&opts.home, &d.ids),
        LocalMsg::Git(g) => {
            let text = |b: &[u8]| {
                String::from_utf8(b.to_vec()).map_err(|_| Error::Peer("GIT: not UTF-8".into()))
            };
            *s.git.lock().unwrap() = Some((text(g.url)?, text(g.rev)?));
        }
        LocalMsg::Cred(c) => {
            let cred = c.login.as_ref().map(|l| Credential {
                user: l.user.to_vec().into(),
                secret: l.secret.0.to_vec().into(),
            });
            *s.cred.lock().unwrap() = Some((c.server.to_vec(), cred));
        }
        _ => match s.fs.get() {
            Some(fs) => fs.on_msg(&msg),
            None => return Err(Error::Peer(format!("{} before HELLO", msg.name()))),
        },
    }
    s.notify();
    Ok(())
}

fn session(h: &Handle, s: &Arc<Shared>, opts: &Options) -> Result<()> {
    let ready = || {
        s.fs.get().is_some() && (s.run.lock().unwrap().is_some() || s.git.lock().unwrap().is_some())
    };
    if !s.wait(h, Duration::from_secs(600), ready) {
        return Ok(());
    }
    let git = s.git.lock().unwrap().take();
    if let Some((url, rev)) = git {
        return git_session(h, s, opts, &url, &rev);
    }
    let fs = s.fs.get().unwrap().clone();
    let run = s.run.lock().unwrap().take().unwrap();
    let log_waits = run.log_waits;
    if log_waits {
        fs.log_waits(crate::fs::WAIT_LOG_MAX);
    }
    // Only where the build sees the agent's inodes.
    fs.match_git_indexes(run.git_index && !platform::UNIONFS && !platform::AGENT_UNION);
    // The working directory, once the listings on its way have arrived (D2).
    let cwd = OnceLock::new();
    let found = s.wait(h, Duration::from_secs(60), || {
        fs.path_of(run.cwd).map(|p| cwd.set(p)).is_some()
    });
    if !found {
        return Err(Error::Peer(
            "RUN's working directory was never listed".into(),
        ));
    }
    let cwd: PathBuf = cwd
        .into_inner()
        .unwrap()
        .iter()
        .map(|n| OsString::from_vec(n.to_vec()))
        .collect();
    let work = s.work.get().unwrap().clone();
    let paths = overlay::Paths { work: work.clone() };
    let keep = Keep::new(&run.outputs, &run.output_globs).unwrap_or_else(|e| {
        say(h, &format!("acola: outputs: {e}"));
        Keep::none()
    });
    let by_default = platform::OVERLAY_BY_DEFAULT && !refused_before(&opts.home);
    let want_overlay = wants_overlay(
        run.overlay,
        run.overlay_explicit,
        opts.read_only,
        by_default,
    );
    // One build of the tree in the mode at a time; plain ones share it after their start (V8).
    let mut waited = false;
    let (tree_lock, settle) = overlay::lock_tree(&paths, want_overlay, || {
        waited = true;
        say(
            h,
            "acola: another build of this tree runs on this host; waiting for it to end",
        );
    })?;
    // The user may have edited the tree meanwhile.
    if waited {
        fs.relist();
    }

    let stop = Arc::new(AtomicBool::new(false));
    let finishing = Arc::new(AtomicBool::new(false));
    let uploader = uploader(h, s, &fs, &stop, &finishing)?;

    // What an earlier session left is settled before either mode mounts (V6, V7, V12), with no
    // union a killed agent left over the upper directory (freebsd-overlay G4). Held
    // exclusively, the tree has no other session's mounts.
    if settle {
        platform::clear_mounts(&work)?;
    }
    let disk = RealDisk;
    let opened = |rel: &[u8]| fs.opened_dir(rel);
    let below = |rel: &[u8]| fs.known_below(rel);
    let mut host = Host::new(&disk, paths.clone(), keep.clone());
    host.bases_below(&below);
    if platform::UNIONFS {
        host.guard_dirs(&opened);
    }
    let stopped = || h.stopped();
    let replay = || Replay::new(&fs, &stopped);
    // A client before the mode, or one whose `.acola` is invalid, names no outputs: its session
    // leaves the host state alone, and a read-only one settles nothing.
    let started = if run.host_state {
        host.start(&mut replay(), want_overlay, settle && !opts.read_only)?
    } else {
        overlay::Started::default()
    };
    for line in started.lines() {
        say(h, &line);
    }
    // Where the agent serves the overlay's union, the mode's upper layer holds output
    // directories too (change macos-overlay U7).
    let union = want_overlay && platform::AGENT_UNION;
    let stream_results = run.host_state && !opts.read_only && (want_overlay || run.pulls);
    let feed = Arc::new(match stream_results && platform::AGENT_UNION {
        true => Feed::open(),
        false => Feed::default(),
    });
    let host_outputs = match platform::KERNEL_OUTPUTS || union {
        true => Default::default(),
        false => {
            let dirs = output_dirs(h, &run.outputs, opts.read_only, &mut replay())?;
            crate::outdirs::OutDirs::new(&paths.upper(), &dirs, feed.clone())?
        }
    };
    // Where mounts are global, builds of one tree take turns (freebsd-host H5).
    if !want_overlay && platform::PRIVATE_MOUNTS {
        overlay::share_tree(&paths, &tree_lock)?;
    }
    // The start's results are the last ones that may need a sync (PLAIN).
    let plain_after = fs.journal_seq();
    // Results closed from here on are this build's; the clock files get may be a tick behind.
    let since = crate::fs::now_ns() - 20_000_000;
    // Before `launch` makes `src`: a tree with `src` was built before.
    samepath::begin(&work)?;

    let refusal = unionfs_refusal(want_overlay, run.host_overlay, platform::UNIONFS);
    if let Some(line) = refusal {
        say(h, line);
    }
    // Plain from the start: only the start's results, an overlay session's copy-back, need a
    // sync (V1, V5).
    if !want_overlay && s.client_plain.load(Ordering::Relaxed) {
        h.send(Job::message(&RemoteMsg::Plain(Plain {
            after: plain_after,
        })));
    }
    // In the overlay mode, files kept by file globs come back too (pull-files P8).
    let globbed = run.pulls.then(|| run.rules_with_globs());
    let launch = Launch {
        agent: opts.agent.clone(),
        work: work.clone(),
        cwd,
        argv: platform::with_profile(run.argv, &opts.home),
        env: run.env,
        umask: run.umask,
        // Refused here, the build runs plain, as when the script refuses the mode.
        overlay: want_overlay && refusal.is_none(),
        quiet: !run.overlay_explicit,
        same_path: samepath::Request::new(run.same_path, run.same_path_explicit),
    };
    let mut build = platform::launch(&launch)?;
    // What the build left ends, and where mounts outlive it they go, which ends the FUSE session;
    // also when the session fails from here on.
    let end = EndBuild {
        script: build.child.id(),
        work: &launch.work,
    };
    let queues = s.fuse_queues.get().copied().unwrap_or(1);
    let mut config = fuser::Config::default();
    config.n_threads = Some(queues);
    // Cloned queues are Linux's (`FUSE_DEV_IOC_CLONE`); elsewhere the threads share one.
    config.clone_fd = queues > 1 && cfg!(target_os = "linux");
    // FUSE over io_uring wherever the kernel offers it, one ring per reader; fuser falls back to
    // `/dev/fuse` on a Linux kernel without it, and refuses it on other systems. Compiled out
    // unless built with `acola_fuse_uring` (workspace Cargo.toml; change fuse-uring).
    #[cfg(acola_fuse_uring)]
    {
        config.io_uring = cfg!(target_os = "linux");
    }
    let fd = build.fuse.try_clone()?;
    // `kernel_nodes`: the kernel's inodes that show one of `fs`'s.
    let (served, kernel_nodes) = match union {
        true => serve_union(&fs, &paths.upper(), feed.clone(), fd, config)?,
        false => {
            let f = crate::fuse::Fuse::new(fs.clone(), host_outputs);
            let same: KernelNodes = Box::new(|ino| vec![ino]);
            (serve(f, fd, config)?, same)
        }
    };
    let Served {
        skipped: fuse_skipped,
        meter: fuse_meter,
        rings,
        notifier,
        thread: fuse,
    } = served;
    let got = Arc::new(OnceLock::<bool>::new());
    // Invalidations leave from a thread of their own: the kernel may hold the pages they drop
    // until a request is answered (fuse-no-open N5).
    let (inval, invals) = std::sync::mpsc::channel::<Inval>();
    fs.set_inval(inval);
    let (inval_fs, inval_h) = (Arc::downgrade(&fs), h.clone());
    thread::Builder::new()
        .name("acola-inval".into())
        .spawn(move || {
            for i in invals {
                let Some(fs) = inval_fs.upgrade() else { return };
                if i.torn {
                    say(&inval_h, &torn_line(fs.rel_path(i.ino)));
                }
                for ino in kernel_nodes(i.ino) {
                    let _ = notifier.inval_inode(fuser::INodeNo(ino), 0, -1);
                }
                fs.invalidated(i.ino);
            }
        })?;
    // The namespace script says which mode it mounted once the FUSE session serves the
    // overlay's lookups. A build refused the overlay runs as a plain one: it shares the tree's
    // lock, and its results need no sync on the client (V1, V5, V8).
    let mode_thread = {
        let mode = build.mode;
        let got = got.clone();
        // Only the kernel's own answer, where the mode is taken by default.
        let marker =
            (platform::OVERLAY_BY_DEFAULT && launch.overlay).then(|| refusal_marker(&opts.home));
        let refused = match want_overlay {
            true => Some((
                tree_lock.try_clone()?,
                paths.clone(),
                h.clone(),
                s.client_plain.load(Ordering::Relaxed),
            )),
            false => None,
        };
        thread::Builder::new()
            .name("acola-mode".into())
            .spawn(move || {
                let Some(mounted) = platform::mounted_mode(mode) else {
                    return;
                };
                let _ = got.set(mounted);
                // The kernel's answer, for the next builds that take the mode by default.
                if let Some(marker) = &marker {
                    let _ = match mounted {
                        false => std::fs::write(marker, kernel_release()),
                        true => std::fs::remove_file(marker),
                    };
                }
                if let Some((lock, paths, h, send)) = refused.filter(|_| !mounted) {
                    if platform::PRIVATE_MOUNTS {
                        let _ = overlay::share_tree(&paths, &lock);
                    }
                    if send {
                        h.send(Job::message(&RemoteMsg::Plain(Plain {
                            after: plain_after,
                        })));
                    }
                }
            })?
    };
    watch_group(s, build.child.id());
    let output = Output::start(h, &mut build.child)?;

    // Wait for the build; the end of the FUSE session kills it after KILL_AFTER.
    // The FUSE thread and its descriptor, until the session ends.
    let mut fuse = Some((fuse, build.fuse));
    let mut fuse_ended: Option<Instant> = None;
    let mut pulls = crate::pull::Streamed::new(&launch.work);
    // In the overlay mode, files kept by file globs come back too (change pull-files P8), once
    // the start's kept check ran: else a host copy older than the local file could win.
    let rules_for = |overlay: bool| match (overlay && started.kept_checked, &globbed) {
        (true, Some(g)) => g.clone(),
        _ => run.rules.clone(),
    };
    // Its sender goes when the build has ended.
    let (running, ended) = mpsc::channel::<()>();
    let streaming = Streaming {
        s,
        h,
        fs: &fs,
        upper: paths.upper(),
        feed,
        since,
        mode: want_overlay.then_some(&*got),
        ended,
        scope: &|overlay| stream::Scope {
            keep: keep.clone(),
            rules: run.pulls.then(|| rules_for(overlay)),
            overlay,
        },
    };
    let status = thread::scope(|scope| {
        let _running = running;
        if stream_results {
            let (host, pulls) = (&mut host, &mut pulls);
            let started = thread::Builder::new()
                .name("acola-stream".into())
                .spawn_scoped(scope, move || streaming.run(host, pulls));
            if let Err(e) = started {
                warn(format!("results wait for the build's end: {e}"));
            }
        }
        wait_build(s, h, &mut build.child, || {
            if let Some((f, fd)) = fuse.take_if(|(f, _)| f.is_finished()) {
                report(&fs, fuse_end(f.join()));
                // Nobody reads the kernel's requests now. With its last descriptor closed the
                // kernel aborts the connection, and the build's calls fail with ENOTCONN instead
                // of waiting forever.
                drop(fd);
                fuse_ended = Some(Instant::now());
            }
            let kill = fuse_ended.is_some_and(|t| t.elapsed() >= platform::KILL_AFTER);
            if kill {
                // Said even when the session ended cleanly, as after an abort through fusectl.
                let why = "the FUSE session ended during the build; killing it";
                report(&fs, Some(why.into()));
            }
            kill
        })
    })?;
    // A signal, during the build or after it, also stops the copy-back and the pull; the client
    // forwards only one.
    let signal = || s.signal.lock().unwrap().1;
    drop(end);
    output.drain(h);
    if let Some((f, fd)) = fuse {
        drop(fd);
        report(&fs, fuse_end(f.join()));
    }
    // The namespace has ended, and the overlay with it: its upper layer is the build's results
    // (V3). With the link gone they wait for the next session's reconcile. The script said which
    // mode it mounted before the build started; if the line never came, its file says.
    let _ = mode_thread.join();
    let mounted = got.get().copied().unwrap_or_else(|| {
        want_overlay && std::fs::read(paths.mounted()).is_ok_and(|m| m.trim_ascii() == b"overlay")
    });
    let mut back = None;
    if mounted {
        let bases = |rel: &[u8]| fs.base_of(rel);
        if h.stopped() {
            host.note_bases(&bases)?;
        } else {
            // Paced to the uploads, so a signal leaves at most a few seconds of them to finish.
            let stop = || loop {
                if signal().is_some() || h.stopped() {
                    break true;
                }
                if fs.upload_backlog() < COPY_BACK_AHEAD {
                    break false;
                }
                thread::sleep(Duration::from_millis(5));
            };
            let stopped = || signal().is_some() || h.stopped();
            pulls.remove_gone(&rules_for(true), &mut replay(), &stopped);
            let r = host.copy_back_until(&mut replay(), &bases, &stop)?;
            for line in r.lines() {
                say(h, &line);
            }
            back = Some(r);
        }
    }
    let Some(status) = status else {
        stop.store(true, Ordering::SeqCst);
        let _ = uploader.join();
        // Lane 0 still up: the client waits for EXIT, so the session ends with an error.
        if !h.stopped() {
            return Err(Error::Peer("an extra lane ended during the session".into()));
        }
        return Ok(());
    };

    // What `pull_files` names comes back as results of the build, before they finish.
    let pulled = (run.pulls && !opts.read_only)
        .then(|| rules_for(mounted))
        .map(|rules| {
            let stopped = || s.lost(h);
            let mut client = Replay::new(&fs, &stopped);
            let c = crate::pull::pull_until(
                &pulls,
                &rules,
                &started.kept_dropped,
                &mut client,
                &mut |w| warn(w),
                &|| signal().is_some(),
            );
            if let Some(n) = c.stopped {
                say(
                    h,
                    &format!("acola: pull stopped with {n} to go; the next build finishes it"),
                );
            }
            c
        });

    finish_results(h, s, &fs, &finishing, &stop, uploader)?;
    let stats = fs.stats();
    let mut list: Vec<(&str, u64)> = stats.list();
    list.extend(fuse_meter.list());
    list.push(("fuse_queues", queues as u64));
    list.push(("fuse_uring_rings", rings as u64));
    list.push(("fuse_no_open", fs.no_open() as u64));
    list.extend(pulled.iter().flat_map(|c| c.list()));
    list.extend(overlay::stats(mounted, &started, back.as_ref()));
    // Asked for in `.acola`, but the host refused the mount; ns.sh said why on stderr. A refusal
    // of the mode taken by default says nothing, here too.
    let refused = want_overlay && run.overlay_explicit && !mounted;
    list.push(("overlay_refused", refused as u64));
    list.push(("deleted_trees", s.deleted.ready()));
    // One entry per FUSE option the kernel did not grant; an older client ignores them.
    let skipped: Vec<String> = fuse_skipped
        .lock()
        .unwrap()
        .iter()
        .map(|s| format!("{}{s}", acola_proto::FUSE_SKIPPED))
        .collect();
    // What the build got for the client's path; nothing when the namespace never said.
    let same_path = samepath::outcome(&work).map(|got| format!("{}{got}", acola_proto::SAME_PATH));
    // Copy-back or the pull stopped by a signal: the session ends as interrupted, whatever
    // the build's own status.
    let cut = back.as_ref().is_some_and(|b| b.stopped)
        || pulled.as_ref().is_some_and(|c| c.stopped.is_some());
    let late = signal().filter(|_| cut);
    let names: Vec<&String> = skipped.iter().chain(&same_path).collect();
    send_exit(
        h,
        status,
        late,
        &list,
        &names,
        log_waits.then(|| fs.take_waits()),
    );
    // The session marker goes with BYE, whatever the pull left.
    let complete = pulled.as_ref().map(|c| c.complete());
    if complete == Some(false) {
        crate::pull::set_unsent(&work, true)?;
    }
    // BYE comes after the client applied every result, durably in the mode (V5): only then do
    // they leave the upper layer.
    if s.wait(h, Duration::from_secs(600), || s.bye.load(Ordering::SeqCst)) {
        if run.host_state
            && let Err(e) = host.confirm()
        {
            warn(format!("overlay: {e}"));
        }
        if complete == Some(true) {
            crate::pull::set_unsent(&work, false)?;
        }
    }
    drop(tree_lock);
    Ok(())
}

/// The watcher is asked this often: one sync of the host's state covers what is due by then.
const STREAM_TICK: Duration = Duration::from_millis(50);

/// What sends results while the build runs (overlay-mode V3, pull-files P4).
struct Streaming<'a> {
    s: &'a Shared,
    h: &'a Handle,
    fs: &'a Fs,
    upper: PathBuf,
    /// Where the agent's own file system serves every result, in either mode.
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "elsewhere the kernel serves them")
    )]
    feed: Arc<Feed>,
    /// When the build started, as a ctime.
    since: i64,
    /// Whether the build got the overlay mode it asked for, once known; none for a plain one.
    mode: Option<&'a OnceLock<bool>>,
    /// Disconnected once the build has ended.
    ended: mpsc::Receiver<()>,
    /// What is streamed, in the overlay mode or not.
    scope: &'a (dyn Fn(bool) -> stream::Scope + Sync),
}

impl Streaming<'_> {
    /// Until the build has ended. Failures only end the streaming: the copy-back and the pull
    /// send what is missing.
    fn run(&self, host: &mut Host<RealDisk>, pulls: &mut crate::pull::Streamed) {
        // Without one, results come back at the end.
        #[cfg(target_os = "macos")]
        let watcher = Fed::new(
            self.feed.clone(),
            self.upper.clone(),
            self.upper.with_file_name(platform::SRC_DIR),
        );
        #[cfg(not(target_os = "macos"))]
        let watcher = platform::Inotify::new(self.upper.clone());
        let Ok(watcher) = watcher else {
            return;
        };
        let ended = |within| self.ended.recv_timeout(within) != Err(RecvTimeoutError::Timeout);
        let overlay = match self.mode {
            None => false,
            Some(mode) => loop {
                match mode.get() {
                    Some(&overlay) => break overlay,
                    None if ended(STREAM_TICK) => return,
                    None => {}
                }
            },
        };
        #[cfg(not(target_os = "macos"))]
        let watcher = match overlay {
            true => watcher,
            false => watcher.through(self.upper.with_file_name(platform::SRC_DIR)),
        };
        let link_gone = || self.h.stopped();
        // A signal finds little to finish, as in the copy-back.
        let stop =
            || ended(Duration::ZERO) || self.s.signal.lock().unwrap().1.is_some() || link_gone();
        self.fs.stream(overlay);
        let scope = (self.scope)(overlay);
        let queue = stream::Queue::new(watcher, scope, self.since, Instant::now(), &stop);
        let mut streamer = stream::Streamer { queue, host, pulls };
        let bases = |rel: &[u8]| self.fs.base_of(rel);
        let mut failed = false;
        while !ended(STREAM_TICK) {
            let now = Instant::now();
            if failed || !streamer.poll(now, &stop) {
                continue;
            }
            let room = COPY_BACK_AHEAD.saturating_sub(self.fs.upload_backlog());
            let mut back = Replay::new(self.fs, &link_gone);
            let mut pull = Replay::new(self.fs, &link_gone);
            if let Err(e) = streamer.send(now, &mut back, &mut pull, &bases, room, &stop) {
                warn(format!("results wait for the build's end: {e}"));
                failed = true;
            }
        }
        streamer.finish(Instant::now());
    }
}

/// The uploader: the file system's results go up as the link has room (D13), until `stop`.
fn uploader(
    h: &Handle,
    s: &Arc<Shared>,
    fs: &Arc<Fs>,
    stop: &Arc<AtomicBool>,
    finishing: &Arc<AtomicBool>,
) -> io::Result<thread::JoinHandle<()>> {
    let (fs, stop, finishing, h) = (fs.clone(), stop.clone(), finishing.clone(), h.clone());
    let router = Router::new(h.clone(), s.extra.clone());
    thread::Builder::new()
        .name("acola-upload".into())
        .spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let full = fs.upload_step(finishing.load(Ordering::SeqCst), UPLOAD_ROOM);
                // A full class is refilled as soon as half of it has left, not at the next
                // tick: on a fast link 2 MiB leave in a few milliseconds. A stopped lane ends
                // the wait at once, so the tick is slept then.
                if full && !h.stopped() {
                    router
                        .lane(Class::U4)
                        .wait_below(Class::U4, UPLOAD_ROOM / 2, UPLOAD_TICK);
                } else {
                    thread::sleep(UPLOAD_TICK);
                }
            }
        })
}

/// Results: every written file journaled and uploaded, the uploader stopped and the extra
/// lanes closed, so EXIT can follow the last frame.
fn finish_results(
    h: &Handle,
    s: &Arc<Shared>,
    fs: &Fs,
    finishing: &AtomicBool,
    stop: &AtomicBool,
    uploader: thread::JoinHandle<()>,
) -> Result<()> {
    finishing.store(true, Ordering::SeqCst);
    let drained = || {
        fs.results_done()
            && [Class::U1, Class::U3, Class::U4]
                .iter()
                .all(|&c| h.queued(c) == 0)
            && s.extra.queued(Class::U4) == 0
    };
    let done = s.wait(h, Duration::from_secs(24 * 3600), drained);
    stop.store(true, Ordering::SeqCst);
    let _ = uploader.join();
    if !done && s.extra.lost(Class::U4) {
        return Err(Error::Peer("an extra lane ended during the session".into()));
    }
    // The extra lanes end before EXIT: the client takes the results as complete once each has
    // reached its end (change ssh-lanes L7).
    s.close_extra();
    Ok(())
}

#[cfg(target_os = "linux")]
/// Asks the client for a credential: CRED_NEEDED, then CRED (change git-source G7).
struct Ask<'a> {
    h: &'a Handle,
    s: &'a Arc<Shared>,
}

#[cfg(target_os = "linux")]
impl crate::git::Asker for Ask<'_> {
    fn ask(&mut self, server: &str) -> Option<Credential> {
        *self.s.cred.lock().unwrap() = None;
        self.h.send(Job::message(&RemoteMsg::CredNeeded(
            acola_proto::CredNeeded {
                server: server.as_bytes(),
            },
        )));
        let s = self.s;
        s.wait(self.h, Duration::from_secs(600), || {
            s.cred.lock().unwrap().is_some()
        });
        let (asked, cred) = s.cred.lock().unwrap().take()?;
        // An answer for another server is no answer.
        cred.filter(|_| asked == server.as_bytes())
    }
}

/// COMMIT with an error: the session ends before the build.
fn refuse_commit(h: &Handle, why: &str) {
    h.send(Job::message(&RemoteMsg::Commit(Commit {
        hash: b"",
        config: None,
        error: Some(why.as_bytes()),
        fetched: None,
        fetch_ms: 0,
        checkout_ms: 0,
        rewritten: 0,
    })));
}

/// A session that builds a commit in the tree's checkout (change git-source G4 to G7): under
/// the tree's exclusive lock, the agent fetches and checks out the commit and drops the
/// credential, says COMMIT, then runs RUN's command there and sends the results.
#[cfg(target_os = "linux")]
fn git_session(h: &Handle, s: &Arc<Shared>, opts: &Options, url: &str, rev: &str) -> Result<()> {
    use crate::git;
    if opts.read_only {
        refuse_commit(h, "-R does not build a commit");
        return Ok(());
    }
    let fs = s.fs.get().unwrap().clone();
    let work = s.work.get().unwrap().clone();
    let paths = overlay::Paths { work: work.clone() };
    let (tree_lock, _) = overlay::lock_tree(&paths, true, || {
        say(
            h,
            "acola: another build of this tree runs on this host; waiting for it to end",
        );
    })?;
    // A lost link or a signal kills the fetch and checkout, which hold the tree's lock.
    let cancel = Arc::new(AtomicBool::new(false));
    let prepared = {
        let g = git::Git {
            cancel: Some(cancel.clone()),
            ..git_for(opts)
        };
        let done = Arc::new(AtomicBool::new(false));
        let watch = {
            let (s, h, cancel, done) = (s.clone(), h.clone(), cancel.clone(), done.clone());
            thread::spawn(move || {
                while !done.load(Ordering::SeqCst) {
                    if s.lost(&h) || s.signal.lock().unwrap().1.is_some() {
                        cancel.store(true, Ordering::SeqCst);
                        return;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            })
        };
        let p = git::prepare(&g, &opts.home, &work, url, rev, &mut Ask { h, s });
        done.store(true, Ordering::SeqCst);
        let _ = watch.join();
        p
    };
    if cancel.load(Ordering::SeqCst) {
        refuse_commit(h, "interrupted before the build");
        return Ok(());
    }
    let g = git_for(opts);
    let p = match prepared {
        Ok(p) => p,
        Err(why) => {
            refuse_commit(h, &why);
            return Ok(());
        }
    };
    let ms = |d: Duration| d.as_millis() as u64;
    h.send(Job::message(&RemoteMsg::Commit(Commit {
        hash: p.fetched.hash.as_bytes(),
        config: p.config.as_deref(),
        error: None,
        fetched: p.fetched.bytes,
        fetch_ms: ms(p.fetched.took),
        checkout_ms: ms(p.checkout_took),
        rewritten: p.rewritten,
    })));
    if !s.wait(h, Duration::from_secs(600), || {
        s.run.lock().unwrap().is_some()
    }) {
        return Ok(());
    }
    let run = s.run.lock().unwrap().take().unwrap();
    let rules = run.rules_with_globs();
    let stop = Arc::new(AtomicBool::new(false));
    let finishing = Arc::new(AtomicBool::new(false));
    let uploader = uploader(h, s, &fs, &stop, &finishing)?;
    if s.client_plain.load(Ordering::Relaxed) {
        h.send(Job::message(&RemoteMsg::Plain(Plain {
            after: fs.journal_seq(),
        })));
    }
    samepath::begin(&work)?;
    let launch = Launch {
        agent: opts.agent.clone(),
        work: work.clone(),
        cwd: PathBuf::new(),
        argv: platform::with_profile(run.argv, &opts.home),
        env: run.env,
        umask: run.umask,
        overlay: false,
        quiet: true,
        same_path: samepath::Request::new(run.same_path, run.same_path_explicit),
    };
    crate::pull::set_unsent(&work, true)?;
    let mut child = platform::launch_checkout(&launch)?;
    watch_group(s, child.id());
    let output = Output::start(h, &mut child)?;
    let status = wait_build(s, h, &mut child, || false)?;
    output.drain(h);
    let Some(status) = status else {
        stop.store(true, Ordering::SeqCst);
        let _ = uploader.join();
        return Ok(());
    };
    let signal = || s.signal.lock().unwrap().1;
    let stopped = || s.lost(h);
    let mut client = Replay::new(&fs, &stopped);
    let sent = git::results::send(
        &g,
        &work,
        &rules,
        &mut client,
        &mut |w| say(h, &format!("acola: {w}")),
        &|| signal().is_some(),
    );
    let counts = match sent {
        Ok(c) => c,
        Err(e) => {
            say(h, &format!("acola: results: {e}"));
            crate::pull::Counts {
                failed: 1,
                ..Default::default()
            }
        }
    };
    if let Some(n) = counts.stopped {
        say(
            h,
            &format!("acola: results stopped with {n} to go; the next build finishes them"),
        );
    }
    finish_results(h, s, &fs, &finishing, &stop, uploader)?;
    let same_path = samepath::outcome(&work).map(|got| format!("{}{got}", acola_proto::SAME_PATH));
    let late = signal().filter(|_| counts.stopped.is_some());
    let names: Vec<&String> = same_path.iter().collect();
    let mut list = counts.list().to_vec();
    list.push(("deleted_trees", s.deleted.ready()));
    send_exit(h, status, late, &list, &names, None);
    if s.wait(h, Duration::from_secs(600), || s.bye.load(Ordering::SeqCst)) && counts.complete() {
        git::results::confirmed(&work)?;
        crate::pull::set_unsent(&work, false)?;
    }
    drop(tree_lock);
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn git_session(h: &Handle, _: &Arc<Shared>, _: &Options, _: &str, _: &str) -> Result<()> {
    refuse_commit(h, "this agent does not build commits on this system yet");
    Ok(())
}

/// Whether the build asks the host for the overlay mode: by default only where the host runs it
/// by default (overlay-mode V1), never read-only.
fn wants_overlay(asked: bool, explicit: bool, read_only: bool, by_default: bool) -> bool {
    asked && !read_only && (explicit || by_default)
}

/// The host's kernel release where it refused the mode: builds that take the mode by default
/// skip it there until the kernel changes, and do not wait for each other's lock (V1, V8).
fn refusal_marker(home: &Path) -> PathBuf {
    home.join(".acola/overlay-refused")
}

fn refused_before(home: &Path) -> bool {
    let path = refusal_marker(home);
    let age = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok());
    let (Some(age), Ok(marker)) = (age, std::fs::read_to_string(&path)) else {
        return false;
    };
    refused_on(&marker, &kernel_release(), age)
}

/// How long a refusal holds: a module loaded later is tried again a day on.
const REFUSAL_HOLDS: Duration = Duration::from_secs(24 * 60 * 60);

/// The marker names this kernel and is younger than a day.
fn refused_on(marker: &str, release: &str, age: Duration) -> bool {
    !release.is_empty() && marker.trim() == release && age < REFUSAL_HOLDS
}

fn kernel_release() -> String {
    // SAFETY: utsname is plain data, which uname fills with NUL-terminated strings.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return String::new();
    }
    // SAFETY: as above.
    let release = unsafe { std::ffi::CStr::from_ptr(u.release.as_ptr()) };
    release.to_string_lossy().into_owned()
}

/// The line refusing the overlay mode where unionfs can panic on `rmdir` and the host's entry
/// in the client's `config.toml` does not turn the mode on (freebsd-overlay G7).
fn unionfs_refusal(want: bool, host_on: bool, unionfs: bool) -> Option<&'static str> {
    (want && unionfs && !host_on).then_some(
        "acola: the overlay mode is off on this host: its unionfs can panic on rmdir; \
         overlay = true in its entry of ~/.config/acola/config.toml turns it on once the \
         host has the fix",
    )
}

/// A line on the user's stderr, before the build's output.
fn say(h: &Handle, line: &str) {
    send_io(h, Stream::Stderr, format!("{line}\n").as_bytes());
}

/// The output directories the agent's file system serves (fuse-outputs O1, O4): each made on
/// the client where it is missing, so the client sees where outputs live, and left to the client
/// where something else is there. A read-only session makes nothing.
fn output_dirs(
    h: &Handle,
    dirs: &[Vec<u8>],
    read_only: bool,
    replay: &mut Replay,
) -> io::Result<Vec<Vec<u8>>> {
    let mut kept = Vec::new();
    for d in dirs.iter().filter(|d| crate::outdirs::valid(d)) {
        if read_only || replay.make_dir(d)? {
            kept.push(d.clone());
        } else {
            let name = String::from_utf8_lossy(d);
            say(
                h,
                &format!(
                    "acola: output directory {name} is not a directory; it is not kept on this host"
                ),
            );
        }
    }
    Ok(kept)
}

fn send_io(h: &Handle, stream: Stream, bytes: &[u8]) {
    h.send(Job::ordered(&RemoteMsg::Io(Io { stream, bytes }), IO_KEY));
}

/// Readers of `/dev/fuse` (fuse-dispatch F2): HELLO's `asked`, 0 meaning one per CPU, at most
/// `cpus` (at least 1); 1 when not asked.
fn fuse_queues(asked: Option<u32>, cpus: usize) -> usize {
    match asked {
        None => 1,
        Some(0) => cpus,
        Some(n) => (n as usize).min(cpus),
    }
}

/// The kernel's inodes that show an inode of [`Fs`]: more or fewer than one through the union.
type KernelNodes = Box<dyn Fn(u64) -> Vec<u64> + Send>;

/// A FUSE session being served.
struct Served {
    skipped: Arc<std::sync::Mutex<Vec<String>>>,
    meter: Arc<crate::meter::Meter>,
    rings: usize,
    notifier: fuser::Notifier,
    thread: thread::JoinHandle<io::Result<()>>,
}

/// Serves the overlay mode's union of `fs` and `upper` (change macos-overlay U1).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn serve_union(
    fs: &Arc<Fs>,
    upper: &Path,
    feed: Arc<Feed>,
    fd: std::os::fd::OwnedFd,
    config: fuser::Config,
) -> io::Result<(Served, KernelNodes)> {
    let u = Arc::new(crate::union::Union::new(fs.clone(), upper, feed)?);
    let served = serve(crate::fuse::UnionFuse::new(u.clone())?, fd, config)?;
    // Weak: the union holds `fs`, which holds the channel the invalidations come on.
    let u = Arc::downgrade(&u);
    let nodes = move |ino| u.upgrade().map_or_else(Vec::new, |u| u.nodes_of(ino));
    Ok((served, Box::new(nodes)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn serve_union(
    _: &Arc<Fs>,
    _: &Path,
    _: Arc<Feed>,
    _: std::os::fd::OwnedFd,
    _: fuser::Config,
) -> io::Result<(Served, KernelNodes)> {
    unreachable!("the kernel mounts the union here (platform::AGENT_UNION)")
}

/// Serves the kernel's requests on `fd` with `f`, on a thread of its own.
fn serve<F: fuser::Filesystem + crate::fuse::Counted + Send + 'static>(
    f: F,
    fd: std::os::fd::OwnedFd,
    config: fuser::Config,
) -> io::Result<Served> {
    let (skipped, meter) = f.counters();
    let session = fuser::Session::from_fd(f, fd, fuser::SessionACL::All, config)?;
    #[cfg(acola_fuse_uring)]
    let rings = session.io_uring_rings();
    #[cfg(not(acola_fuse_uring))]
    let rings = 0;
    let notifier = session.notifier();
    let thread = thread::Builder::new()
        .name("acola-fuse".into())
        .spawn(move || session.run())?;
    Ok(Served {
        skipped,
        meter,
        rings,
        notifier,
        thread,
    })
}

/// Why the FUSE session ended, if not cleanly: its error, or its panic's message.
fn fuse_end(r: thread::Result<io::Result<()>>) -> Option<String> {
    match r {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(format!("FUSE session: {e}")),
        Err(panic) => Some(acola_link::panicked("FUSE session", &*panic)),
    }
}

/// Says an agent error on stderr, which ssh passes to the user.
fn warn(e: impl std::fmt::Display) {
    eprintln!("acola-agent: {e}");
}

/// RUN's output directories and pull rules.
fn pull_rules(r: &acola_proto::Run) -> std::result::Result<PullRules, String> {
    let files = r.pull_files.as_deref().unwrap_or_default();
    let dirs: Vec<PathBuf> = (r.outputs.iter().flatten())
        .map(|d| PathBuf::from(OsString::from_vec(d.to_vec())))
        .collect();
    let mut entries = Vec::with_capacity(files.len());
    for f in files {
        let text = String::from_utf8(f.pattern.to_vec())
            .map_err(|_| "RUN: a pull_files entry is not UTF-8".to_string())?;
        let kind = match f.kind {
            PullKind::Any => Kind::Any,
            PullKind::Executable => Kind::Executable,
            PullKind::Library => Kind::Library,
            PullKind::Artifact => Kind::Artifact,
        };
        entries.push(Pull::parse(&text, kind).map_err(|e| format!("RUN: {e}"))?);
    }
    PullRules::new(&dirs, &entries).map_err(|e| format!("RUN: {e}"))
}

/// Reports an agent error on stderr and in EXIT's statistics.
fn report(fs: &Fs, error: Option<String>) {
    if let Some(e) = error {
        warn(e);
        fs.note_error();
    }
}

/// What the user reads when reads of the file at `path` fail because it was edited.
fn torn_line(path: Option<Vec<u8>>) -> String {
    let path = path.unwrap_or_default();
    format!(
        "acola: {} was edited while the build was reading it, so its reads fail for a second; build again",
        String::from_utf8_lossy(&path)
    )
}

/// Reads one of the build's output pipes into IO frames, while the queue has room.
/// Each frame, and each wait for room, adds to `moved`.
fn pump(
    h: &Handle,
    mut pipe: impl Read + Send + 'static,
    stream: Stream,
    moved: &Arc<AtomicU64>,
) -> io::Result<thread::JoinHandle<()>> {
    let h = h.clone();
    let moved = moved.clone();
    thread::Builder::new()
        .name("acola-io".into())
        .spawn(move || {
            let mut buf = vec![0u8; IO_FRAME];
            let wait = Duration::from_millis(100);
            loop {
                // Woken as the writer cuts frames; a stopped lane ends the wait at once. Counts
                // as moving output.
                while !h.wait_below(Class::U1, IO_QUEUE, wait) && !h.stopped() {
                    moved.fetch_add(1, Ordering::Relaxed);
                }
                let n = match pipe.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return,
                };
                send_io(&h, stream, &buf[..n]);
                moved.fetch_add(1, Ordering::Relaxed);
            }
        })
}

/// The build's process group gets the signals that come from now on, and one that came before.
fn watch_group(s: &Shared, pgid: u32) {
    let mut g = s.signal.lock().unwrap();
    g.0 = Some(pgid);
    if let Some(n) = g.1 {
        platform::signal_build(pgid, n);
    }
}

/// Waits for the build: a signal kills it after KILL_AFTER, a lost link at once, and so does
/// `kill_now`, asked each turn. None when the link was lost.
fn wait_build(
    s: &Shared,
    h: &Handle,
    child: &mut std::process::Child,
    mut kill_now: impl FnMut() -> bool,
) -> io::Result<Option<std::process::ExitStatus>> {
    // Each reap first clears the group under the signal's lock, so a late signal never reaches
    // a group or pid that may be reused.
    let forget = || s.signal.lock().unwrap().0 = None;
    loop {
        {
            let mut g = s.signal.lock().unwrap();
            if let Some(st) = child.try_wait()? {
                g.0 = None;
                return Ok(Some(st));
            }
        }
        if kill_now() {
            forget();
            platform::kill_build(child);
            return Ok(Some(child.wait()?));
        }
        let signalled = s.signal.lock().unwrap().1.is_some();
        if s.lost(h) {
            forget();
            platform::kill_build(child);
            let _ = child.wait();
            return Ok(None);
        }
        if signalled {
            // The build has its signal; a second one is not forwarded.
            forget();
            let deadline = Instant::now() + platform::KILL_AFTER;
            while Instant::now() < deadline && child.try_wait()?.is_none() {
                thread::sleep(Duration::from_millis(10));
            }
            if child.try_wait()?.is_none() {
                platform::kill_build(child);
            }
            return Ok(Some(child.wait()?));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// The build's stdout and stderr, pumped into IO frames.
struct Output {
    out: thread::JoinHandle<()>,
    err: thread::JoinHandle<()>,
    moved: Arc<AtomicU64>,
}

impl Output {
    fn start(h: &Handle, child: &mut std::process::Child) -> io::Result<Output> {
        let moved = Arc::new(AtomicU64::new(0));
        let out = pump(h, child.stdout.take().unwrap(), Stream::Stdout, &moved)?;
        let err = pump(h, child.stderr.take().unwrap(), Stream::Stderr, &moved)?;
        Ok(Output { out, err, moved })
    }

    /// After the build: a process that left it may still hold its output; on macOS, without a
    /// PID namespace or a reaper, nothing ends it. Waits while the output moves or waits for
    /// the link.
    fn drain(self, h: &Handle) {
        let Output { out, err, moved } = self;
        let (mut last, mut idle) = (u64::MAX, Instant::now());
        while !(out.is_finished() && err.is_finished()) && idle.elapsed() < platform::KILL_AFTER {
            let now = moved.load(Ordering::Relaxed);
            if now != last {
                (last, idle) = (now, Instant::now());
            }
            thread::sleep(Duration::from_millis(10));
        }
        if out.is_finished() && err.is_finished() {
            let _ = out.join();
            let _ = err.join();
        } else {
            say(
                h,
                "acola: a process that left the build holds its output; not waiting for it",
            );
        }
    }
}

/// EXIT: the build's status, or the signal that stopped what came after it (`late`), the
/// counters, and the names that stand for themselves (value 1).
fn send_exit(
    h: &Handle,
    status: std::process::ExitStatus,
    late: Option<i32>,
    list: &[(&str, u64)],
    names: &[&String],
    waits: Option<Vec<acola_proto::Wait>>,
) {
    h.send(Job::message(&RemoteMsg::Exit(Exit {
        code: status.code().filter(|_| late.is_none()),
        signal: late.or(status.signal()).map(|s| s as u32),
        stats: (list.iter())
            .map(|&(name, value)| Stat {
                name: name.as_bytes(),
                value,
            })
            .chain(names.iter().map(|name| Stat {
                name: name.as_bytes(),
                value: 1,
            }))
            .collect(),
        cache: None,
        waits,
    })));
}

/// Runs [`platform::end_build`] when dropped.
struct EndBuild<'a> {
    script: u32,
    work: &'a Path,
}

impl Drop for EndBuild<'_> {
    fn drop(&mut self) {
        platform::end_build(self.script, self.work);
    }
}

/// `acola-agent forget ID`: removes a tree's host state (D24).
pub fn forget(home: &Path, id: &str) -> io::Result<bool> {
    let root = workdir::work_root(home);
    let id = tree_id(id)?;
    let uses = crate::git::uses_of(&workdir::tree_dir(&root, &id));
    let forgot = workdir::forget(&root, &id);
    // Its repository's cache, when no other tree uses it (change git-source); also where a part of
    // the tree could not be deleted, as nothing names the cache any more.
    crate::git::forget_cache(home, uses)?;
    forgot
}

fn tree_id(id: &str) -> io::Result<[u8; 16]> {
    acola_proto::unhex::<16>(id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a tree id"))
}

/// `acola-agent drop-outputs ID`: removes the tree's host outputs and any results a lost
/// session left (overlay-mode V10), under the tree's overlay lock; false if there were none.
pub fn drop_outputs(home: &Path, id: &str) -> io::Result<bool> {
    let dir = workdir::tree_dir(&workdir::work_root(home), &tree_id(id)?);
    if !dir.is_dir() {
        return Ok(false);
    }
    let paths = overlay::Paths { work: dir.clone() };
    let _lock = overlay::lock_tree(&paths, true, || {
        eprintln!("acola-agent: a build of this tree runs; waiting for it to end");
    })?;
    let git = crate::git::Git {
        agent: std::env::current_exe()?,
        extra_env: Vec::new(),
        cancel: None,
    };
    let checkout = crate::git::drop_outputs(&git, &dir)?;
    Ok(overlay::drop_outputs(&RealDisk, &paths)? || checkout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    use acola_proto::{Attr, Kind, LocalHello, Secret};

    #[test]
    fn the_mode_needs_the_unionfs_fix_where_rmdir_panics() {
        assert!(
            unionfs_refusal(true, false, true)
                .unwrap()
                .contains("overlay = true")
        );
        assert_eq!(unionfs_refusal(true, true, true), None);
        assert_eq!(unionfs_refusal(true, false, false), None);
        assert_eq!(unionfs_refusal(false, false, true), None);
    }

    #[test]
    fn the_overlay_by_default_only_where_the_host_runs_it_so() {
        // (asked, explicit, read_only, by_default)
        assert!(wants_overlay(true, false, false, true));
        assert!(wants_overlay(true, true, false, false));
        assert!(!wants_overlay(true, false, false, false));
        assert!(!wants_overlay(false, false, false, true));
        assert!(!wants_overlay(true, true, true, true));
    }

    #[test]
    fn a_refusal_holds_for_the_kernel_that_gave_it() {
        let hour = Duration::from_secs(3600);
        assert!(refused_on("6.8.0\n", "6.8.0", hour));
        assert!(!refused_on("6.8.0\n", "6.9.1", hour));
        assert!(!refused_on("", "", hour));
        assert!(!refused_on("6.8.0\n", "6.8.0", REFUSAL_HOLDS));
        assert!(!kernel_release().is_empty());
    }

    #[test]
    fn fuse_queues_capped_at_the_cpus() {
        assert_eq!(fuse_queues(None, 8), 1);
        assert_eq!(fuse_queues(Some(0), 8), 8);
        assert_eq!(fuse_queues(Some(2), 8), 2);
        assert_eq!(fuse_queues(Some(256), 8), 8);
        assert_eq!(fuse_queues(Some(1), 1), 1);
    }

    #[test]
    fn the_fuse_session_end_says_why() {
        assert_eq!(fuse_end(Ok(Ok(()))), None);
        assert_eq!(
            fuse_end(Ok(Err(io::Error::other("read failed")))),
            Some("FUSE session: read failed".into())
        );
        let panicked = thread::spawn(|| -> io::Result<()> { panic!("a bug {}", 1) }).join();
        assert_eq!(
            fuse_end(panicked),
            Some("FUSE session panicked: a bug 1".into())
        );
        let panicked = thread::spawn(|| -> io::Result<()> { panic!("a bug") }).join();
        assert_eq!(
            fuse_end(panicked),
            Some("FUSE session panicked: a bug".into())
        );
    }

    /// A client's end of `run` with the agent's `opts`.
    fn client_of(opts: Options) -> (Link, thread::JoinHandle<Result<()>>) {
        let (agent_in, client_out) = std::io::pipe().unwrap();
        let (client_in, agent_out) = std::io::pipe().unwrap();
        let agent = thread::spawn(move || run(opts, agent_in, agent_out));
        let client = Link::start(
            Config::new(true, codec::Config::default()),
            client_in,
            client_out,
            |_, _, _| Ok(()),
        )
        .unwrap();
        (client, agent)
    }

    fn options(home: &Path, sweep: crate::sweep::Start) -> Options {
        Options {
            home: home.into(),
            agent: PathBuf::new(),
            read_only: false,
            git_env: Vec::new(),
            sweep,
        }
    }

    fn hello(tree_id: [u8; 16], decodes: Option<[u8; 32]>) -> LocalMsg<'static> {
        LocalMsg::Hello(LocalHello {
            head: HelloHead::ours(OFFER),
            session_token: Secret::default(),
            tree_id,
            cache_key: Secret::default(),
            root: NodeRef(1),
            root_attr: Attr {
                kind: Kind::Dir,
                mode: 0o755,
                size: 0,
                mtime: 0,
                ctime: 0,
                nlink: 1,
                birth: None,
                target: b"",
            },
            journal: None,
            decodes,
            store_size: None,
            fuse_queues: None,
            lanes: None,
        })
    }

    /// The agent reports a client it refuses at HELLO instead of ending quietly.
    #[test]
    fn a_refused_client_is_reported() {
        let home = tempfile::tempdir().unwrap();
        let (client, agent) = client_of(options(home.path(), Box::new(|_, _, _| Ok(()))));
        let h = client.handle();
        let decodes = Some(acola_proto::hello::Codes::of(&[0x01]).0);
        h.send(Job::message(&hello([0; 16], decodes)));
        h.close();
        let e = agent.join().unwrap().unwrap_err().to_string();
        assert!(e.contains("needs required messages"), "{e}");
        let _ = client.join();
    }

    /// The trees each sweep was started for, in a session of tree 1 that is lost once the client
    /// reported `deleted`.
    fn sweeps_after_a_lost_session(home: &Path, deleted: &[u8]) -> Vec<Vec<u8>> {
        let started = Arc::new(Mutex::new(Vec::new()));
        let sweeps = started.clone();
        let (client, agent) = client_of(options(
            home,
            Box::new(move |_, _, trees| {
                let ids = trees.iter().map(|id| id[0]).collect();
                sweeps.lock().unwrap().push(ids);
                Ok(())
            }),
        ));
        let h = client.handle();
        h.send(Job::message(&hello(
            [1; 16],
            acola_proto::hello::decodes::<RemoteMsg>(),
        )));
        h.send(Job::message(&LocalMsg::DeletedTrees(
            acola_proto::DeletedTrees {
                ids: deleted.iter().map(|&i| [i; 16]).collect(),
            },
        )));
        h.close();
        let _ = agent.join().unwrap();
        let _ = client.join();
        std::mem::take(&mut *started.lock().unwrap())
    }

    #[test]
    fn a_sweep_starts_after_the_session_when_there_is_work() {
        let home = tempfile::tempdir().unwrap();
        let root = workdir::work_root(home.path());
        for (id, days) in [(1, 9), (2, 2), (3, 0)] {
            let (dir, _) = workdir::open_tree(&root, &[id; 16]).unwrap();
            let used = SystemTime::now() - Duration::from_secs(days * 24 * 3600 + 60);
            workdir::set_used(&dir, used);
        }
        let none: [Vec<u8>; 0] = [];
        // Nothing reported; the session's own tree, one used today and an unknown one.
        assert_eq!(sweeps_after_a_lost_session(home.path(), &[]), none);
        assert_eq!(sweeps_after_a_lost_session(home.path(), &[1, 3, 4]), none);
        assert_eq!(sweeps_after_a_lost_session(home.path(), &[1, 2, 3]), [[2]]);
        // An earlier removal that did not end.
        workdir::set_aside(&workdir::tree_dir(&root, &[3; 16]), || true).unwrap();
        let nothing_new: [Vec<u8>; 1] = [vec![]];
        assert_eq!(sweeps_after_a_lost_session(home.path(), &[]), nothing_new);
    }
}
