//! `acola-agent session`: the build host's side of a session (design.md D2, D13, D21). It
//! answers HELLO, mounts the tree for the build in its namespaces, runs RUN's command with its
//! output in IO frames, forwards SIGNAL, uploads results, and sends EXIT after the last of them.

use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use acola_link::io::{Handle, Link};
use acola_link::lane::Config;
use acola_link::{Error, Job, Result, WDataOut, codec};
use acola_proto::hello::{OFFER, cpu};
use acola_proto::{
    Class, Exit, HelloHead, Io, LocalMsg, Message, NodeRef, RemoteHello, RemoteMsg, SigNum, Stat,
    Stream,
};

use crate::fs::{CopyThread, Fs, Upstream};
use crate::platform::{self, Launch};
use crate::staging::{OPEN_CAP, Staging};
use crate::{store, workdir};

/// IO frames hold at most this much (D21).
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
}

/// The lane as the file system's upstream.
struct Lane(Handle);

impl Upstream for Lane {
    fn send(&self, msg: &RemoteMsg<'_>) {
        self.0.send(Job::message(msg));
    }
    fn wdata(&self, content: u64, offset: u64, bytes: Vec<u8>) {
        self.0.send(Job::wdata(WDataOut {
            content,
            offset,
            bytes,
        }));
    }
    fn queued(&self, class: Class) -> usize {
        self.0.queued(class)
    }
}

/// RUN, owned.
struct RunCmd {
    argv: Vec<OsString>,
    cwd: NodeRef,
    env: Vec<(OsString, OsString)>,
    umask: Option<u32>,
    log_waits: bool,
}

#[derive(Default)]
struct Shared {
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
}

impl Shared {
    fn notify(&self) {
        let _g = self.lock.lock().unwrap();
        self.cv.notify_all();
    }

    /// Waits until `ready` holds or `link` has stopped; false if it stopped first.
    fn wait(&self, h: &Handle, timeout: Duration, ready: impl Fn() -> bool) -> bool {
        let end = Instant::now() + timeout;
        let mut g = self.lock.lock().unwrap();
        while !ready() {
            if h.stopped() || Instant::now() >= end {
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
}

/// Runs a session on `input` and `output` (the agent's stdin and stdout).
pub fn run(
    opts: Options,
    input: impl Read + Send + 'static,
    output: impl io::Write + Send + 'static,
) -> Result<()> {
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
    // The staged files go now, not with the last reference to the file system.
    if let Some(fs) = shared.fs.get() {
        fs.remove_staging();
    }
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

fn frame(h: &Handle, s: &Shared, opts: &Options, ty: u8, body: &[u8]) -> Result<()> {
    let msg = LocalMsg::decode(ty, body)?;
    match &msg {
        LocalMsg::Hello(hello) => {
            acola_proto::hello::settle::<RemoteMsg>(&hello.head, hello.decodes)?;
            let root = workdir::work_root(&opts.home);
            let (work, tree) = workdir::open_tree(&root, &hello.tree_id)?;
            let root = root.clone();
            // Other trees' state unused for long goes now (D24), off the lane's thread.
            thread::spawn(move || {
                let _ = workdir::expire(&root, std::time::SystemTime::now(), workdir::MAX_AGE);
            });
            let staging = Staging::new(&work, OPEN_CAP)?;
            let free = platform::free_space(staging.dir());
            let fs = Fs::new(
                hello.root,
                &hello.root_attr,
                staging,
                store::cap(hello.store_size),
                opts.read_only,
                Arc::new(Lane(h.clone())),
                Arc::new(CopyThread::new()?),
            );
            let _ = s.fs.set(fs);
            let cpus = thread::available_parallelism().map_or(1, |n| n.get());
            let _ = s.fuse_queues.set(fuse_queues(hello.fuse_queues, cpus));
            let _ = s.work.set(work);
            let _ = s.tree.set(tree);
            h.send(Job::message(&RemoteMsg::Hello(RemoteHello {
                head: HelloHead::ours(OFFER),
                system: std::env::consts::OS.as_bytes(),
                arch: std::env::consts::ARCH.as_bytes(),
                cpu: if acola_link::cipher::cpu_has_aes() {
                    cpu::AES
                } else {
                    0
                },
                cache: None,
                staging_free: free,
                lane_token: None,
                decodes: acola_proto::hello::decodes::<LocalMsg>(),
            })));
        }
        LocalMsg::Run(r) => {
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
        _ => match s.fs.get() {
            Some(fs) => fs.on_msg(&msg),
            None => return Err(Error::Peer(format!("{} before HELLO", msg.name()))),
        },
    }
    s.notify();
    Ok(())
}

fn session(h: &Handle, s: &Arc<Shared>, opts: &Options) -> Result<()> {
    let ready = || s.fs.get().is_some() && s.run.lock().unwrap().is_some();
    if !s.wait(h, Duration::from_secs(600), ready) {
        return Ok(());
    }
    let fs = s.fs.get().unwrap().clone();
    let run = s.run.lock().unwrap().take().unwrap();
    let log_waits = run.log_waits;
    if log_waits {
        fs.log_waits(crate::fs::WAIT_LOG_MAX);
    }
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
    let launch = Launch {
        agent: opts.agent.clone(),
        work: s.work.get().unwrap().clone(),
        cwd,
        argv: platform::with_profile(run.argv, &opts.home),
        env: run.env,
        umask: run.umask,
    };
    let mut build = platform::launch(&launch)?;
    let fuse_fs = crate::fuse::Fuse::new(fs.clone());
    let fuse_skipped = fuse_fs.skipped.clone();
    let fuse_meter = fuse_fs.meter.clone();
    let queues = s.fuse_queues.get().copied().unwrap_or(1);
    let mut config = fuser::Config::default();
    config.n_threads = Some(queues);
    config.clone_fd = queues > 1;
    // FUSE over io_uring wherever the kernel offers it, one ring per reader; fuser falls back to
    // `/dev/fuse` on a Linux kernel without it, and refuses it on other systems. Compiled out
    // unless built with `acola_fuse_uring` (workspace Cargo.toml; change fuse-uring).
    #[cfg(acola_fuse_uring)]
    {
        config.io_uring = cfg!(target_os = "linux");
    }
    let session = fuser::Session::from_fd(
        fuse_fs,
        build.fuse.try_clone()?,
        fuser::SessionACL::All,
        config,
    )?;
    #[cfg(acola_fuse_uring)]
    let rings = session.io_uring_rings();
    #[cfg(not(acola_fuse_uring))]
    let rings = 0;
    // Invalidations leave from a thread of their own: the kernel may hold the pages they drop
    // until a request is answered (fuse-no-open N5).
    let notifier = session.notifier();
    let (inval, invals) = std::sync::mpsc::channel::<u64>();
    fs.set_inval(inval);
    thread::Builder::new()
        .name("acola-inval".into())
        .spawn(move || {
            for ino in invals {
                let _ = notifier.inval_inode(fuser::INodeNo(ino), 0, -1);
            }
        })?;
    let fuse = thread::Builder::new()
        .name("acola-fuse".into())
        .spawn(move || session.run())?;
    let pgid = build.child.id();
    {
        let mut g = s.signal.lock().unwrap();
        g.0 = Some(pgid);
        if let Some(n) = g.1 {
            platform::signal_build(pgid, n);
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let finishing = Arc::new(AtomicBool::new(false));
    let uploader = {
        let (fs, stop, finishing, h) = (fs.clone(), stop.clone(), finishing.clone(), h.clone());
        thread::Builder::new()
            .name("acola-upload".into())
            .spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let full = fs.upload_step(finishing.load(Ordering::SeqCst), UPLOAD_ROOM);
                    // A full class is refilled as soon as half of it has left, not at the next
                    // tick: on a fast link 2 MiB leave in a few milliseconds. A stopped lane
                    // ends the wait at once, so the tick is slept then.
                    if full && !h.stopped() {
                        h.wait_below(Class::U4, UPLOAD_ROOM / 2, UPLOAD_TICK);
                    } else {
                        thread::sleep(UPLOAD_TICK);
                    }
                }
            })?
    };
    let out = pump(h, build.child.stdout.take().unwrap(), Stream::Stdout)?;
    let err = pump(h, build.child.stderr.take().unwrap(), Stream::Stderr)?;

    // Wait for the build; a signal kills it after KILL_AFTER, a lost link at once, and so does
    // the end of the FUSE session.
    // The FUSE thread and its descriptor, until the session ends.
    let mut fuse = Some((fuse, build.fuse));
    let mut fuse_ended: Option<Instant> = None;
    let status = loop {
        if let Some(st) = build.child.try_wait()? {
            break Some(st);
        }
        if let Some((f, fd)) = fuse.take_if(|(f, _)| f.is_finished()) {
            report(&fs, fuse_end(f.join()));
            // Nobody reads the kernel's requests now. With its last descriptor closed the
            // kernel aborts the connection, and the build's calls fail with ENOTCONN instead
            // of waiting forever.
            drop(fd);
            fuse_ended = Some(Instant::now());
        }
        if fuse_ended.is_some_and(|t| t.elapsed() >= platform::KILL_AFTER) {
            // Said even when the session ended cleanly, as after an abort through fusectl.
            let why = "the FUSE session ended during the build; killing it";
            report(&fs, Some(why.into()));
            platform::kill_build(&mut build.child);
            break Some(build.child.wait()?);
        }
        let signalled = s.signal.lock().unwrap().1.is_some();
        if h.stopped() {
            platform::kill_build(&mut build.child);
            let _ = build.child.wait();
            break None;
        }
        if signalled {
            let deadline = Instant::now() + platform::KILL_AFTER;
            while Instant::now() < deadline && build.child.try_wait()?.is_none() {
                thread::sleep(Duration::from_millis(10));
            }
            if build.child.try_wait()?.is_none() {
                platform::kill_build(&mut build.child);
            }
            break Some(build.child.wait()?);
        }
        thread::sleep(Duration::from_millis(10));
    };
    let _ = out.join();
    let _ = err.join();
    if let Some((f, fd)) = fuse {
        drop(fd);
        report(&fs, fuse_end(f.join()));
    }
    let Some(status) = status else {
        stop.store(true, Ordering::SeqCst);
        let _ = uploader.join();
        return Ok(());
    };

    // Results: every written file journaled and uploaded, then EXIT after the last frame.
    finishing.store(true, Ordering::SeqCst);
    let drained = || {
        fs.results_done()
            && [Class::U1, Class::U3, Class::U4]
                .iter()
                .all(|&c| h.queued(c) == 0)
    };
    s.wait(h, Duration::from_secs(24 * 3600), drained);
    stop.store(true, Ordering::SeqCst);
    let _ = uploader.join();
    let stats = fs.stats();
    let mut list: Vec<(&str, u64)> = stats.list();
    list.extend(fuse_meter.list());
    list.push(("fuse_queues", queues as u64));
    list.push(("fuse_uring_rings", rings as u64));
    list.push(("fuse_no_open", fs.no_open() as u64));
    // One entry per FUSE option the kernel did not grant; an older client ignores them.
    let skipped: Vec<String> = fuse_skipped
        .lock()
        .unwrap()
        .iter()
        .map(|s| format!("{}{s}", acola_proto::FUSE_SKIPPED))
        .collect();
    h.send(Job::message(&RemoteMsg::Exit(Exit {
        code: status.code(),
        signal: status.signal().map(|s| s as u32),
        stats: list
            .iter()
            .map(|&(name, value)| Stat {
                name: name.as_bytes(),
                value,
            })
            .chain(skipped.iter().map(|name| Stat {
                name: name.as_bytes(),
                value: 1,
            }))
            .collect(),
        cache: None,
        waits: log_waits.then(|| fs.take_waits()),
    })));
    s.wait(h, Duration::from_secs(600), || s.bye.load(Ordering::SeqCst));
    Ok(())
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

/// Reports an agent error on stderr and in EXIT's statistics.
fn report(fs: &Fs, error: Option<String>) {
    if let Some(e) = error {
        warn(e);
        fs.note_error();
    }
}

/// Reads one of the build's output pipes into IO frames, while the queue has room.
fn pump(
    h: &Handle,
    mut pipe: impl Read + Send + 'static,
    stream: Stream,
) -> io::Result<thread::JoinHandle<()>> {
    let h = h.clone();
    thread::Builder::new()
        .name("acola-io".into())
        .spawn(move || {
            let mut buf = vec![0u8; IO_FRAME];
            let wait = Duration::from_millis(100);
            loop {
                // Woken as the writer cuts frames; a stopped lane ends the wait at once.
                while !h.wait_below(Class::U1, IO_QUEUE, wait) && !h.stopped() {}
                let n = match pipe.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return,
                };
                h.send(Job::ordered(
                    &RemoteMsg::Io(Io {
                        stream,
                        bytes: &buf[..n],
                    }),
                    IO_KEY,
                ));
            }
        })
}

/// `acola-agent forget ID`: removes a tree's host state (D24).
pub fn forget(home: &Path, id: &str) -> io::Result<bool> {
    let bytes = acola_proto::unhex::<16>(id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a tree id"))?;
    workdir::forget(&workdir::work_root(home), &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use acola_proto::{Attr, Kind, LocalHello, Secret};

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

    /// The agent reports a client it refuses at HELLO instead of ending quietly.
    #[test]
    fn a_refused_client_is_reported() {
        let (agent_in, client_out) = std::io::pipe().unwrap();
        let (client_in, agent_out) = std::io::pipe().unwrap();
        let home = tempfile::tempdir().unwrap();
        let opts = Options {
            home: home.path().into(),
            agent: PathBuf::new(),
            read_only: false,
        };
        let agent = thread::spawn(move || run(opts, agent_in, agent_out));
        let client = Link::start(
            Config::new(true, codec::Config::default()),
            client_in,
            client_out,
            |_, _, _| Ok(()),
        )
        .unwrap();
        let h = client.handle();
        h.send(Job::message(&LocalMsg::Hello(LocalHello {
            head: HelloHead::ours(OFFER),
            session_token: Secret::default(),
            tree_id: [0; 16],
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
            decodes: Some(acola_proto::hello::Codes::of(&[0x01]).0),
            store_size: None,
            fuse_queues: None,
        })));
        h.close();
        let e = agent.join().unwrap().unwrap_err().to_string();
        assert!(e.contains("needs required messages"), "{e}");
        let _ = client.join();
    }
}
