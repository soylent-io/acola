//! The launcher (D4, D20, D26): starts the agent on the host through ssh, with acola's own master
//! socket, `ControlPersist`, `Compression=no`, no tty and D20's cipher order, or through a
//! connect command. Windows' OpenSSH has no master (change windows-client W7): each lane is a
//! connection of its own there, a slot only names its log.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::cipher;
use crate::settings::{self, Via};
use crate::{Error, Result};

/// Whether the client's ssh can share a connection (`ControlMaster`).
const MASTER: bool = !cfg!(windows);

/// The master stays this long after the last session (D4).
const PERSIST: &str = "10m";
/// From slot [`KEPT`] on: what concurrent builds opened would count against the host's limit, 42
/// connections on macOS, long after their end (separate-flows F1).
const PERSIST_EXTRA: &str = "1m";
/// Two builds' connections.
const KEPT: u32 = 6;
/// A master log above this size is cut down to its last cipher line.
const LOG_MAX: u64 = 1 << 20;

/// acola's master socket and its log for one ssh command and host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Control {
    pub socket: PathBuf,
    pub log: PathBuf,
    /// Its `ControlPersist`.
    persist: &'static str,
}

impl Control {
    /// Named by a hash of the ssh command and the host, so another `--ssh` gets its own master.
    /// The directory stays short: macOS limits socket paths to 104 bytes.
    pub fn new(dir: &Path, ssh: &[String], host: &str) -> Control {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in ssh
            .iter()
            .flat_map(|w| w.bytes().chain([0]))
            .chain(host.bytes())
        {
            h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        Control::at(dir.join(format!("{h:016x}")))
    }

    fn at(socket: PathBuf) -> Control {
        Control {
            log: socket.with_extension("log"),
            socket,
            persist: PERSIST,
        }
    }

    /// Connection slot `n` (separate-flows F1): slot 0 is the master's own socket, slot `n`
    /// `<socket>-n`.
    pub fn slot(&self, n: u32) -> Control {
        if n == 0 {
            return self.clone();
        }
        Control {
            persist: if n < KEPT { PERSIST } else { PERSIST_EXTRA },
            ..Control::at(PathBuf::from(format!("{}-{n}", self.socket.display())))
        }
    }

    fn lock_path(&self) -> PathBuf {
        self.socket.with_extension("lock")
    }
}

/// A bulk master's way up: it waits for one of [`LOGINS`] turns, then an ssh logs in. A login
/// once started is never stopped, also when the session ends first: sshd refuses every login of a
/// client that broke off a few (`PerSourcePenalties`).
pub enum Warming {
    Waiting(Box<Launcher>),
    /// The ssh, and the slot lent to it.
    Login(Child, Option<Arc<Slot>>),
    Ended,
}

/// Bulk logins to a host at once, over all sessions of this client: sshd's `MaxStartups` drops
/// some logins from ten unfinished ones on, and one dropped may be another build's lane 0.
const LOGINS: u32 = 4;

impl Warming {
    /// Goes on if it can: whether the ssh has ended, the master up or failed.
    fn ended(&mut self) -> bool {
        if let Warming::Waiting(l) = self {
            match l.login() {
                Ok(None) => return false,
                Ok(Some(child)) => *self = Warming::Login(child, l.slot.clone()),
                Err(_) => *self = Warming::Ended,
            }
        }
        if let Warming::Login(child, slot) = self {
            let status = child.try_wait();
            if matches!(status, Ok(None)) {
                return false;
            }
            if let (Ok(Some(_)), Some(s)) = (status, slot) {
                s.lock.returned();
            }
            *self = Warming::Ended;
        }
        true
    }
}

/// The bulk connection's ssh options, after the user's own words, so the user's win.
const BULK_OPTIONS: [&str; 4] = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"];

/// Slots tried before giving up.
const SLOTS: u32 = 64;

/// A connection slot this process holds: no other session uses its master until it is dropped
/// (separate-flows F1). The lock goes with the process, so a lock file left behind is free.
#[derive(Debug)]
pub struct Slot {
    pub control: Control,
    pub number: u32,
    lock: Lock,
}

/// A held `flock`, unlocked when dropped: closing alone leaves it to a child between fork and
/// exec, which holds a copy of the descriptor. One lent to a child is only closed, so the child
/// keeps it; also when nobody waited for the child's end (a login over its time limit).
#[derive(Debug)]
struct Lock {
    file: File,
    lent: AtomicBool,
}

impl Lock {
    fn new(file: File) -> Lock {
        Lock {
            file,
            lent: AtomicBool::new(false),
        }
    }

    /// A copy of the descriptor for a child; [`Lock::lent`] once it has started.
    fn copy(&self) -> std::io::Result<Stdio> {
        Ok(self.file.try_clone()?.into())
    }

    /// A child has a copy and holds the lock until it ends.
    fn lent(&self) {
        self.lent.store(true, Ordering::SeqCst);
    }

    /// The child is gone.
    fn returned(&self) {
        self.lent.store(false, Ordering::SeqCst);
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if !*self.lent.get_mut() {
            let _ = self.file.unlock();
        }
    }
}

/// Opens the lock file `path`, made if missing. The descriptor is close-on-exec, so a master ssh
/// starts does not inherit the lock.
fn lock_file(path: &Path) -> std::io::Result<File> {
    File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

/// Locks `path` without waiting; `None` when another process holds it.
fn try_lock(path: &Path) -> std::io::Result<Option<Lock>> {
    let f = lock_file(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(Lock::new(f))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Takes a slot of `base`'s master: the first free one whose master is up (its socket exists),
/// so builds run one after another keep the fast start, else the first free one; `None` when
/// all are held. Slots are used from 0 up, so the search ends at the first slot never used.
pub fn take_slot(base: &Control) -> Result<Option<Slot>> {
    make_dir(base)?;
    let mut first = None;
    for number in 0..SLOTS {
        let control = base.slot(number);
        let up = control.socket.exists();
        let used = up || control.lock_path().exists();
        if !used && first.is_some() {
            break;
        }
        let Some(lock) = try_lock(&control.lock_path())? else {
            continue;
        };
        let slot = Slot {
            control,
            number,
            lock,
        };
        if up {
            return Ok(Some(slot));
        }
        first.get_or_insert(slot);
        if !used {
            break;
        }
    }
    Ok(first)
}

/// Where acola keeps its master sockets: `~/.config/acola/ssh`.
pub fn control_dir(home: &Path) -> PathBuf {
    settings::config_dir(home).join("ssh")
}

fn control_path(control: &Control) -> String {
    format!("ControlPath={}", control.socket.display())
}

/// The ssh options acola adds (D4, D20): before the host, after the user's own words, so options
/// the user gives win (ssh takes the first value of an option).
pub fn ssh_options(control: &Control, ciphers: Option<&[String]>) -> Vec<String> {
    options(control, ciphers, MASTER)
}

/// [`ssh_options`] with or without a master.
fn options(control: &Control, ciphers: Option<&[String]>, master: bool) -> Vec<String> {
    let mut opts = Vec::new();
    if master {
        opts.extend([
            "ControlMaster=auto".to_string(),
            control_path(control),
            format!("ControlPersist={}", control.persist),
        ]);
    }
    opts.push("Compression=no".to_string());
    if let Some(c) = ciphers {
        opts.push(format!("Ciphers={}", c.join(",")));
    }
    // No tty and no X11: the agent's stdin and stdout are the lane.
    let mut o = vec!["-T".to_string(), "-x".to_string()];
    for opt in opts {
        o.push("-o".into());
        o.push(opt);
    }
    o.push("-v".into());
    o.push("-E".into());
    o.push(control.log.to_string_lossy().into_owned());
    o
}

/// How the agent is reached, with what each way needs.
#[derive(Debug, Clone)]
pub(crate) enum Route {
    /// ssh with acola's master.
    Ssh {
        /// The user's ssh command.
        words: Vec<String>,
        control: Control,
        ciphers: Option<Vec<String>>,
        /// The local ssh's version line, for `--stats`.
        version: String,
    },
    /// A command that gives a shell on the host.
    Connect { words: Vec<String> },
}

/// The command line that runs `remote` (the agent's command line) on `host`.
pub(crate) fn plan(route: &Route, host: &str, remote: &str) -> Vec<String> {
    match route {
        Route::Ssh {
            words,
            control,
            ciphers,
            ..
        } => {
            let mut argv = words.clone();
            argv.extend(ssh_options(control, ciphers.as_deref()));
            argv.push(host.to_string());
            argv.push(remote.to_string());
            argv
        }
        Route::Connect { words } => {
            let mut argv = words.clone();
            argv.push(remote.to_string());
            argv
        }
    }
}

fn command(argv: &[String]) -> Command {
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..]);
    c
}

fn launch_error(argv: &[String]) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |e| Error::Launch(format!("{}: {e}", argv[0]))
}

fn output(argv: &[String], extra: &[&str]) -> Result<std::process::Output> {
    command(argv)
        .args(extra)
        .stdin(Stdio::null())
        .output()
        .map_err(launch_error(argv))
}

/// The local ssh's version line (`ssh -V` prints it on stderr).
pub fn version(ssh: &[String]) -> Result<String> {
    let o = output(&ssh[..1], &["-V"])?;
    let text = String::from_utf8_lossy(&o.stderr);
    Ok(text.lines().next().unwrap_or_default().to_string())
}

/// The host's effective configuration under the user's ssh command (`ssh -G`).
pub fn effective_config(ssh: &[String], host: &str) -> Result<String> {
    let o = output(ssh, &["-G", host])?;
    if !o.status.success() {
        return Err(Error::Launch(format!(
            "{} -G {host}: {}",
            ssh.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// The `SendEnv` patterns of `ssh -G` output (D21).
pub fn send_env(config: &str) -> Vec<String> {
    config
        .lines()
        .filter_map(|l| l.strip_prefix("sendenv "))
        .flat_map(|v| v.split_whitespace().map(str::to_string))
        .collect()
}

/// Whether `name` matches an ssh pattern of `*` and `?`.
pub fn pattern_matches(pattern: &str, name: &str) -> bool {
    fn go(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => go(&p[1..], n) || (!n.is_empty() && go(p, &n[1..])),
            (Some(b'?'), Some(_)) => go(&p[1..], &n[1..]),
            (Some(a), Some(b)) => a == b && go(&p[1..], &n[1..]),
            _ => false,
        }
    }
    go(pattern.as_bytes(), name.as_bytes())
}

/// The master's process id when it runs (`ssh -O check`).
pub fn master_pid(ssh: &[String], control: &Control, host: &str) -> Option<u32> {
    if !MASTER {
        return None;
    }
    let o = output(ssh, &["-o", &control_path(control), "-O", "check", host]).ok()?;
    if !o.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&o.stderr);
    let pid = text.split("pid=").nth(1)?;
    pid.trim_end_matches(|c: char| !c.is_ascii_digit())
        .split(')')
        .next()?
        .parse()
        .ok()
}

/// Prepares the master's directory and log: with no master running a new one logs from an
/// empty file; a long log is cut to its last cipher line.
pub fn prepare(control: &Control, running: bool) -> Result<()> {
    make_dir(control)?;
    let size = std::fs::metadata(&control.log).map_or(0, |m| m.len());
    if !running {
        std::fs::write(&control.log, "")?;
    } else if size > LOG_MAX {
        let text = std::fs::read_to_string(&control.log).unwrap_or_default();
        let keep = cipher::negotiated(&text)
            .map(|c| format!("debug1: kex: server->client cipher: {c} (kept by acola)\n"))
            .unwrap_or_default();
        std::fs::write(&control.log, keep)?;
    }
    Ok(())
}

/// The masters' directory, the user's alone.
fn make_dir(control: &Control) -> Result<()> {
    if let Some(dir) = control.socket.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// The cipher in use, from the master's log.
pub fn cipher_in_use(control: &Control) -> Option<String> {
    cipher::negotiated(&std::fs::read_to_string(&control.log).ok()?)
}

/// A started agent: its stdin and stdout are lane 0.
pub struct Session {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    /// Copies the command's stderr to acola's (`Terminal::Session`); see [`stderr_done`].
    pub stderr: Option<std::thread::JoinHandle<()>>,
}

/// Waits up to a second, once the command has exited, for the rest of its stderr.
pub fn stderr_done(copy: Option<std::thread::JoinHandle<()>>) {
    let Some(t) = copy else { return };
    let end = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while !t.is_finished() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if t.is_finished() {
        let _ = t.join();
    }
}

/// How the launched command shares the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
    /// stderr stays the user's, and Ctrl-C ends it with acola.
    Shared,
    /// A build session (D21): Ctrl-C is acola's to forward, so the command ignores SIGINT and
    /// SIGQUIT (OpenSSH keeps an ignored signal), and its stderr is copied to acola's through a
    /// pipe, so it cannot make a descriptor acola writes the build's output to non-blocking.
    Session,
}

/// Keeps a Ctrl-C in the terminal from ending the command.
#[cfg(unix)]
fn ignore_interrupts(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: signal is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_IGN);
            libc::signal(libc::SIGQUIT, libc::SIG_IGN);
            Ok(())
        });
    }
}

/// As on Unix: Ctrl-C does not reach a process group of its own.
#[cfg(windows)]
fn ignore_interrupts(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
    cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
}

/// Runs `argv` with piped stdin and stdout.
pub fn spawn(argv: &[String], terminal: Terminal) -> Result<Session> {
    let mut cmd = command(argv);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
    if terminal == Terminal::Session {
        cmd.stderr(Stdio::piped());
        ignore_interrupts(&mut cmd);
    }
    let mut child = cmd.spawn().map_err(launch_error(argv))?;
    let stderr = child.stderr.take().map(|mut err| {
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut err, &mut std::io::stderr());
        })
    });
    let stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    Ok(Session {
        child,
        stdin,
        stdout,
        stderr,
    })
}

/// Everything about reaching one host, resolved once per run.
#[derive(Debug, Clone)]
pub struct Launcher {
    route: Route,
    /// The connection slot whose master it uses, held while any clone lives (separate-flows F1);
    /// none: slot 0's master, shared, as a command other than a build uses it. And slot 0,
    /// which other slots are named after.
    slot: Option<Arc<Slot>>,
    base: Option<Control>,
    pub host: String,
    /// The variables RUN carries: ssh's `SendEnv` patterns, or LANG and LC_* for a connect
    /// command (D21).
    pub send_env: Vec<String>,
}

impl Launcher {
    /// Resolves the ssh options for `host`: the effective ciphers from `ssh -G` reordered by
    /// D20's table and what is known of the host's CPU. A connect command needs nothing.
    /// A host that starts with `-` is refused: ssh would take it as an option, and a host can
    /// come from a tree's `.acola`.
    pub fn new(via: Via, host: &str, home: &Path, host_aes: bool) -> Result<Launcher> {
        if host.is_empty() || host.starts_with('-') {
            return Err(Error::Launch(format!("{host:?} is not a host name")));
        }
        let mut base = None;
        let (route, send_env) = match via {
            Via::Ssh(words) => {
                let master = Control::new(&control_dir(home), &words, host);
                let control = master.clone();
                base = Some(master);
                let version = version(&words)?;
                let local = cipher::Local::this(&version);
                let config = effective_config(&words, host)?;
                let effective = cipher::effective(&config);
                let ciphers = cipher::order(&effective, cipher::table(&local), host_aes);
                let route = Route::Ssh {
                    words,
                    control,
                    ciphers,
                    version,
                };
                (route, self::send_env(&config))
            }
            Via::Connect(words) => (Route::Connect { words }, vec!["LANG".into(), "LC_*".into()]),
        };
        Ok(Launcher {
            route,
            slot: None,
            base,
            host: host.to_string(),
            send_env,
        })
    }

    /// The same way to the host over a connection no other session uses: over ssh a slot's
    /// master (separate-flows F1, F2), `None` when all are held; a connect command runs again
    /// anyway.
    pub fn another(&self) -> Result<Option<Launcher>> {
        let mut l = self.clone();
        if let (Some(base), Route::Ssh { control, .. }) = (&self.base, &mut l.route) {
            let Some(held) = take_slot(base)? else {
                return Ok(None);
            };
            *control = held.control.clone();
            l.slot = Some(Arc::new(held));
        }
        Ok(Some(l))
    }

    /// A bulk connection of the session (separate-flows F2): [`Launcher::another`], whose ssh never
    /// asks on the terminal and gives up connecting after 10 s, as lane 0's may be asking at the
    /// same time; without one the session runs on lane 0 alone.
    pub fn bulk(&self) -> Result<Option<Launcher>> {
        let Some(mut l) = self.another()? else {
            return Ok(None);
        };
        if let Route::Ssh { words, .. } = &mut l.route {
            words.extend(BULK_OPTIONS.map(String::from));
        }
        Ok(Some(l))
    }

    /// The master's way up, for [`LaneDial::warming`]; nothing for a connect command.
    pub fn warm(&self) -> Warming {
        match self.route {
            Route::Ssh { .. } if MASTER => Warming::Waiting(Box::new(self.clone())),
            _ => Warming::Ended,
        }
    }

    /// A free turn of [`LOGINS`], held through its lock file; `None` when all are taken.
    fn turn(&self) -> Result<Option<Lock>> {
        let Some(base) = &self.base else {
            return Err(Error::Launch("a connect command has no ssh master".into()));
        };
        for n in 0..LOGINS {
            if let Some(f) = try_lock(&base.socket.with_extension(format!("login{n}")))? {
                return Ok(Some(f));
            }
        }
        Ok(None)
    }

    /// Starts the ssh that brings the master up, once a turn is free. It may outlive this
    /// process: its stdin and stdout are the locked files, so it holds its slot and turn until it
    /// ends (ssh closes any other descriptor; the master it leaves has /dev/null), and a Ctrl-C
    /// does not reach it.
    fn login(&self) -> Result<Option<Child>> {
        let Some(turn) = self.turn()? else {
            return Ok(None);
        };
        if let Route::Ssh { control, .. } = &self.route {
            prepare(control, self.master_pid().is_some())?;
        }
        let slot = self.slot.as_ref().map(|s| &s.lock);
        let stdin = match slot {
            Some(l) => l.copy()?,
            None => Stdio::null(),
        };
        let argv = plan(&self.route, &self.host, "true");
        let mut cmd = command(&argv);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let child = cmd
            .stdin(stdin)
            .stdout(turn.copy()?)
            .stderr(Stdio::null())
            .spawn()
            .map_err(launch_error(&argv))?;
        turn.lent();
        if let Some(l) = slot {
            l.lent();
        }
        Ok(Some(child))
    }

    /// The connection slot this launcher holds, for `--stats`; none for a connect command.
    pub fn slot(&self) -> Option<u32> {
        self.slot.as_ref().map(|s| s.number)
    }

    /// `ssh` or `connect`, for `--stats`.
    pub fn transport(&self) -> &'static str {
        match self.route {
            Route::Ssh { .. } => "ssh",
            Route::Connect { .. } => "connect",
        }
    }

    /// The local ssh's version line; none for a connect command.
    pub fn ssh_version(&self) -> Option<&str> {
        match &self.route {
            Route::Ssh { version, .. } => Some(version),
            Route::Connect { .. } => None,
        }
    }

    /// Starts `remote` on the host: lane 0, or another lane (each runs the command again; over
    /// ssh it shares the master).
    pub fn spawn(&self, remote: &str, terminal: Terminal) -> Result<Session> {
        if let Route::Ssh { control, .. } = &self.route {
            // Without a master, other lanes may be writing the log.
            prepare(control, !MASTER || self.master_pid().is_some())?;
        }
        spawn(&plan(&self.route, &self.host, remote), terminal)
    }

    /// The cipher the master negotiated, once it is up.
    pub fn cipher(&self) -> Option<String> {
        match &self.route {
            Route::Ssh { control, .. } => cipher_in_use(control),
            Route::Connect { .. } => None,
        }
    }

    /// The master's process id, for its CPU time.
    pub fn master_pid(&self) -> Option<u32> {
        match &self.route {
            Route::Ssh { words, control, .. } => master_pid(words, control, &self.host),
            Route::Connect { .. } => None,
        }
    }
}

/// macOS caps a socket path at 104 bytes with its NUL.
const SOCKET_PATH_MAX: usize = 103;

/// The forwards of one master, `<master socket>.forwards`: a line `<pid> <local> <remote>`,
/// tab-separated, per forward a session set up, so a later session cancels those of processes
/// that are gone.
fn forwards_path(control: &Control) -> PathBuf {
    control.socket.with_extension("forwards")
}

#[cfg(unix)]
fn alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks the process.
    unsafe {
        libc::kill(pid, 0) == 0
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

/// No forwards without a master.
#[cfg(windows)]
fn alive(_pid: u32) -> bool {
    true
}

/// Rewrites the forwards file with `f`, locked against other sessions of the master.
fn update_forwards(control: &Control, f: impl FnOnce(&str) -> String) -> std::io::Result<()> {
    use std::io::{Read, Seek, Write};
    let file = lock_file(&forwards_path(control))?;
    file.lock()?;
    let lock = Lock::new(file);
    let mut file = &lock.file;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    let new = f(&text);
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(new.as_bytes())
}

/// Splits the forwards file into the entries to keep and those whose process is gone.
fn stale_forwards(text: &str, alive: impl Fn(u32) -> bool) -> (String, Vec<(String, String)>) {
    let mut keep = String::new();
    let mut stale = Vec::new();
    for line in text.lines() {
        let mut w = line.splitn(3, '\t');
        let (Some(pid), Some(local), Some(remote)) = (w.next(), w.next(), w.next()) else {
            continue;
        };
        match pid.parse() {
            Ok(pid) if alive(pid) => keep.extend([line, "\n"]),
            _ => stale.push((local.to_string(), remote.to_string())),
        }
    }
    (keep, stale)
}

/// The extra lanes of one session over ssh or a connect command (change ssh-lanes L4, L5).
pub struct LaneDial {
    launcher: Launcher,
    /// `acola-agent`'s path on the host.
    agent: String,
    /// The agent's lane socket.
    remote: String,
    /// The forward's local socket, once set up.
    local: Option<PathBuf>,
    /// The master log's length when the forward was set up: a refusal is logged after it.
    log_from: u64,
    /// The master on its way up, and until when the first lane waits for it.
    warming: Option<(Warming, std::time::Instant)>,
}

impl LaneDial {
    pub fn new(launcher: Launcher, agent: &str, remote: &str) -> LaneDial {
        LaneDial {
            launcher,
            agent: agent.to_string(),
            remote: remote.to_string(),
            local: None,
            log_from: 0,
            warming: None,
        }
    }

    /// The first lane waits for `warming` up to `until`: an ssh that takes longer, e.g. for a
    /// key's touch, is left alone. One that failed or is not done leaves the forward to fail and
    /// the stub to try.
    pub fn warming(mut self, warming: Warming, until: std::time::Instant) -> LaneDial {
        self.warming = Some((warming, until));
        self
    }

    fn ssh(&self) -> Option<(&[String], &Control)> {
        match &self.launcher.route {
            Route::Ssh { words, control, .. } => Some((words, control)),
            Route::Connect { .. } => None,
        }
    }

    /// Runs `ssh -O op -L local:remote host` on the master.
    fn control_op(&self, op: &str, local: &Path, remote: &str) -> std::result::Result<(), String> {
        let (words, control) = self.ssh().ok_or("a connect command has no ssh master")?;
        let spec = format!("{}:{remote}", local.display());
        let o = output(
            words,
            &[
                "-o",
                &control_path(control),
                "-O",
                op,
                "-L",
                &spec,
                &self.launcher.host,
            ],
        )
        .map_err(|e| e.to_string())?;
        if o.status.success() {
            return Ok(());
        }
        let msg = String::from_utf8_lossy(&o.stderr).trim().to_string();
        Err(match msg.is_empty() {
            true => format!("ssh -O {op}: {}", o.status),
            false => format!("ssh -O {op}: {msg}"),
        })
    }

    /// Cancels the forwards of sessions that are gone and lists this one's.
    fn list_forward(&self, control: &Control, local: &Path) -> std::io::Result<()> {
        update_forwards(control, |text| {
            let (mut keep, stale) = stale_forwards(text, alive);
            for (l, r) in stale {
                let _ = self.control_op("cancel", Path::new(&l), &r);
                let _ = std::fs::remove_file(&l);
            }
            keep.push_str(&format!("{}\n", self.entry(local)));
            keep
        })
    }

    fn entry(&self, local: &Path) -> String {
        format!(
            "{}\t{}\t{}",
            std::process::id(),
            local.display(),
            self.remote
        )
    }

    fn unlist_forward(&self, control: &Control, local: &Path) {
        let entry = self.entry(local);
        let _ = update_forwards(control, |text| {
            text.lines()
                .filter(|l| *l != entry)
                .flat_map(|l| [l, "\n"])
                .collect()
        });
    }
}

impl crate::lanes::Dial for LaneDial {
    fn ready(&mut self) -> bool {
        let done = |(w, until): &mut (Warming, std::time::Instant)| {
            w.ended() || std::time::Instant::now() >= *until
        };
        if self.warming.as_mut().is_some_and(|w| !done(w)) {
            return false;
        }
        self.warming = None;
        true
    }

    fn forward(&mut self) -> std::result::Result<(), String> {
        let (_, control) = self.ssh().ok_or("a connect command has no ssh master")?;
        if !MASTER {
            return Err("this ssh cannot share a connection".into());
        }
        let id = Path::new(&self.remote)
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("the agent's lane socket has no name")?;
        let local = PathBuf::from(format!("{}.{id}", control.socket.display()));
        if local.as_os_str().len() > SOCKET_PATH_MAX {
            return Err(format!(
                "{}: longer than {SOCKET_PATH_MAX} bytes",
                local.display()
            ));
        }
        let control = control.clone();
        self.log_from = std::fs::metadata(&control.log).map_or(0, |m| m.len());
        let _ = std::fs::remove_file(&local);
        self.list_forward(&control, &local)
            .map_err(|e| format!("{}: {e}", forwards_path(&control).display()))?;
        if let Err(e) = self.control_op("forward", &local, &self.remote) {
            self.unlist_forward(&control, &local);
            return Err(e);
        }
        self.local = Some(local);
        Ok(())
    }

    fn streamlocal(&mut self) -> std::io::Result<crate::lanes::Stream> {
        #[cfg(unix)]
        if let Some(local) = &self.local {
            return crate::lanes::Stream::socket(std::os::unix::net::UnixStream::connect(local)?);
        }
        Err(std::io::ErrorKind::NotConnected.into())
    }

    fn stub(&mut self) -> std::io::Result<crate::lanes::Stream> {
        let cmd = crate::words::command(
            &self.agent,
            &format!("lane {}", crate::words::quote(&self.remote)),
        );
        let s = self
            .launcher
            .spawn(&cmd, Terminal::Session)
            .map_err(std::io::Error::other)?;
        Ok(crate::lanes::Stream {
            reader: Box::new(s.stdout),
            writer: Box::new(s.stdin),
            child: Some(s.child),
        })
    }

    fn cancel(&mut self) {
        let Some(local) = self.local.take() else {
            return;
        };
        let _ = self.control_op("cancel", &local, &self.remote);
        let _ = std::fs::remove_file(&local);
        if let Some((_, control)) = self.ssh() {
            let control = control.clone();
            self.unlist_forward(&control, &local);
        }
    }

    fn refusal(&mut self) -> Option<String> {
        use std::io::{Read, Seek};
        let (_, control) = self.ssh()?;
        let mut f = File::open(&control.log).ok()?;
        f.seek(std::io::SeekFrom::Start(self.log_from)).ok()?;
        let mut log = Vec::new();
        f.read_to_end(&mut log).ok()?;
        String::from_utf8_lossy(&log)
            .lines()
            .rev()
            .find(|l| l.contains("open failed"))
            .map(|l| l.trim_start_matches("debug1: ").trim().to_string())
    }
}

impl Drop for LaneDial {
    fn drop(&mut self) {
        crate::lanes::Dial::cancel(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    /// Waits for a lock that goes when its last descriptor closes: a child another test forks may
    /// hold a copy for a moment.
    fn wait_until(mut done: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !done() {
            assert!(start.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// A dropped lock is free although a child between fork and exec has a copy of its
    /// descriptor; one lent to a child stays with it.
    #[test]
    fn a_lock_goes_when_dropped_unless_lent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let take = || try_lock(&path).unwrap();
        let lock = take().unwrap();
        let _copy = lock.file.try_clone().unwrap();
        drop(lock);
        let lock = take().expect("free once dropped");
        let child = lock.copy().unwrap();
        lock.lent();
        drop(lock);
        assert!(take().is_none(), "the child's");
        drop(child);
        wait_until(|| take().is_some());
        let lock = take().unwrap();
        let _copy = lock.copy().unwrap();
        lock.lent();
        lock.returned();
        drop(lock);
        assert!(take().is_some(), "free once the child is gone");
    }

    /// Once its login has ended, a slot is free as soon as it is dropped; so it is when
    /// the ssh did not start.
    #[test]
    fn a_login_that_ended_gives_the_slot_back() {
        let home = tempfile::tempdir().unwrap();
        let via = Via::Ssh(words(&["sh", "-c", "echo ciphers aes128-ctr", "ssh"]));
        let shared = Launcher::new(via, "h", home.path(), false).unwrap();
        for starts in [true, false] {
            let mut a = shared.another().unwrap().unwrap();
            let slot = a.slot.clone().unwrap();
            if let (false, Route::Ssh { words, .. }) = (starts, &mut a.route) {
                *words = vec!["/nonexistent".into()];
            }
            let mut w = a.warm();
            wait_until(|| w.ended());
            let lock = slot.control.lock_path();
            let _copy = slot.lock.file.try_clone().unwrap();
            drop((w, a, slot));
            assert!(try_lock(&lock).unwrap().is_some(), "started: {starts}");
        }
    }

    #[test]
    fn send_env_patterns() {
        let config = "user x\nsendenv LANG\nsendenv LC_* XMODIFIERS\n";
        let p = send_env(config);
        assert_eq!(p, ["LANG", "LC_*", "XMODIFIERS"]);
        let m = |n| p.iter().any(|p| pattern_matches(p, n));
        assert!(m("LANG") && m("LC_ALL") && m("LC_") && m("XMODIFIERS"));
        assert!(!m("LANGUAGE") && !m("PATH") && !m("XLC_ALL"));
        assert!(pattern_matches("A?C*", "ABCDE") && !pattern_matches("A?C", "AC"));
    }

    #[cfg(unix)] // With a master.
    #[test]
    fn ssh_plan_keeps_the_users_words_and_adds_acolas_options() {
        let ssh = words(&["ssh", "-F", "build_config"]);
        let c = Control::new(Path::new("/h/.config/acola/ssh"), &ssh, "box");
        let route = |ciphers| Route::Ssh {
            words: ssh.clone(),
            control: c.clone(),
            ciphers,
            version: "OpenSSH_9.9".into(),
        };
        let p = plan(
            &route(Some(words(&[cipher::AES256_GCM, cipher::CHACHA20]))),
            "box",
            "acola-agent --x",
        );
        let a = p.join(" ");
        assert!(
            a.starts_with(
                "ssh -F build_config -T -x -o ControlMaster=auto -o ControlPath=/h/.config/acola/ssh/"
            ),
            "{a}"
        );
        assert!(a.contains(" -o ControlPersist=10m -o Compression=no -o Ciphers=aes256-gcm@openssh.com,chacha20-poly1305@openssh.com -v -E "));
        assert_eq!(p[p.len() - 2..], words(&["box", "acola-agent --x"])[..]);
        for (slot, persist) in [(0, "10m"), (5, "10m"), (6, "1m"), (63, "1m")] {
            let o = ssh_options(&c.slot(slot), None);
            assert!(o.contains(&format!("ControlPersist={persist}")), "{slot}");
        }
        assert_eq!(c.log, c.socket.with_extension("log"));
        // Another command or host gets another master.
        assert_ne!(
            Control::new(Path::new("/d"), &ssh, "box"),
            Control::new(Path::new("/d"), &ssh, "box2")
        );
        assert_ne!(
            Control::new(Path::new("/d"), &ssh, "box"),
            Control::new(Path::new("/d"), &words(&["ssh"]), "box")
        );
        let none = plan(&route(None), "box", "a");
        assert!(!none.join(" ").contains("Ciphers"));
        // Windows' ssh has no master: nothing of one is asked for.
        let without = options(&c, None, false).join(" ");
        assert!(
            without.starts_with("-T -x -o Compression=no -v -E "),
            "{without}"
        );
    }

    /// separate-flows 2.2: concurrent sessions take slots of their own; a slot let go, or left
    /// by a process that is gone, is taken again, the one whose master is up first.
    #[test]
    fn slots_are_held_alone_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let base = Control::new(&dir.path().join("ssh"), &words(&["ssh"]), "h");
        let a = take_slot(&base).unwrap().unwrap();
        let b = take_slot(&base).unwrap().unwrap();
        assert_eq!((a.number, b.number), (0, 1));
        assert_eq!(a.control, base);
        assert_eq!(
            b.control.socket,
            PathBuf::from(format!("{}-1", base.socket.display()))
        );
        assert_ne!(a.control.log, b.control.log);
        // Let go: slot 0 is free again, and taken before a new one.
        drop(a);
        let c = take_slot(&base).unwrap().unwrap();
        assert_eq!(c.number, 0);
        // Slot 2 was used before (its lock file is left) and its master is still up: it goes
        // before slot 3, never used.
        drop(b);
        std::fs::write(base.slot(2).lock_path(), "").unwrap();
        std::fs::write(&base.slot(2).socket, "").unwrap();
        let d = take_slot(&base).unwrap().unwrap();
        assert_eq!(d.number, 2);
        let e = take_slot(&base).unwrap().unwrap();
        assert_eq!(e.number, 1, "a free slot before a never-used one");
        let f = take_slot(&base).unwrap().unwrap();
        assert_eq!(f.number, 3);
        drop((c, d, e, f));
    }

    /// separate-flows 2.2: two launchers to one host at once use two masters.
    #[cfg(unix)] // With a master.
    #[test]
    fn two_concurrent_launchers_use_two_masters() {
        let home = tempfile::tempdir().unwrap();
        // `sh` stands in for ssh: `-V` and `-G` need no real one.
        let via = || Via::Ssh(words(&["sh", "-c", "echo ciphers aes128-ctr", "ssh"]));
        let shared = Launcher::new(via(), "h", home.path(), false).unwrap();
        let own = || shared.another().unwrap().unwrap();
        let path = |l: &Launcher| {
            plan(&l.route, "h", "true")
                .into_iter()
                .find(|w| w.starts_with("ControlPath="))
                .unwrap()
        };
        // A command other than a build shares slot 0's master; sessions hold their own.
        assert_eq!(shared.slot(), None);
        let (a, b) = (own(), own());
        assert_ne!(path(&a), path(&b));
        assert_eq!(path(&a), path(&shared));
        assert_eq!((a.slot(), b.slot()), (Some(0), Some(1)));
        // A clone, e.g. for the session's lanes, keeps the slot.
        let a2 = a.clone();
        drop(a);
        assert_eq!(own().slot(), Some(2));
        drop(a2);
        let d = own();
        assert_eq!(d.slot(), Some(0));
        // A session's bulk connection: a slot of its own, and no prompt.
        let bulk = d.bulk().unwrap().unwrap();
        assert_eq!(bulk.slot(), Some(2));
        assert_ne!(path(&bulk), path(&d));
        let argv = plan(&bulk.route, "h", "true").join(" ");
        assert!(
            argv.contains("-o BatchMode=yes -o ConnectTimeout=10"),
            "{argv}"
        );
        assert!(!plan(&d.route, "h", "true").join(" ").contains("BatchMode"));
        drop(b);
    }

    /// separate-flows 2.5: at most `LOGINS` bulk logins at once, and a turn ends with its ssh.
    #[cfg(unix)] // With a master.
    #[test]
    fn bulk_logins_take_turns() {
        let home = tempfile::tempdir().unwrap();
        let via = Via::Ssh(words(&["sh", "-c", "echo ciphers aes128-ctr", "ssh"]));
        let shared = Launcher::new(via, "h", home.path(), false).unwrap();
        // Different slots share the turns.
        let (a, b) = (
            shared.another().unwrap().unwrap(),
            shared.another().unwrap().unwrap(),
        );
        let mut held: Vec<_> = (0..LOGINS)
            .map(|n| if n % 2 == 0 { &a } else { &b }.turn().unwrap().unwrap())
            .collect();
        assert!(a.turn().unwrap().is_none());
        let mut w = b.warm();
        assert!(!w.ended());
        assert!(matches!(w, Warming::Waiting(_)));
        held.pop();
        wait_until(|| w.ended());
        wait_until(|| a.turn().unwrap().is_some());
    }

    /// separate-flows 2.5: a login goes on without its session, and keeps its slot and turn.
    #[cfg(unix)] // With a master.
    #[test]
    fn a_started_login_is_not_broken_off() {
        let home = tempfile::tempdir().unwrap();
        let done = home.path().join("done");
        let fake = format!(
            "case \"$*\" in *' true') sleep 1; : >'{}';; *) echo ciphers aes128-ctr;; esac",
            done.display()
        );
        let via = Via::Ssh(words(&["sh", "-c", &fake, "ssh"]));
        let shared = Launcher::new(via, "h", home.path(), false).unwrap();
        let a = shared.another().unwrap().unwrap();
        let number = a.slot().unwrap();
        let lock = a.slot.as_ref().unwrap().control.lock_path();
        let mut w = a.warm();
        assert!(!w.ended());
        drop((w, a));
        assert!(try_lock(&lock).unwrap().is_none(), "slot {number} is free");
        let turns = || (0..LOGINS).map_while(|_| shared.turn().unwrap());
        assert_eq!(turns().collect::<Vec<_>>().len(), LOGINS as usize - 1);
        wait_until(|| try_lock(&lock).unwrap().is_some());
        assert!(done.exists());
        wait_until(|| turns().collect::<Vec<_>>().len() == LOGINS as usize);
    }

    /// separate-flows 2.3: a warm-up that takes too long is not waited for, one that ends is.
    #[test]
    fn a_slow_warm_up_is_not_waited_for() {
        use crate::lanes::Dial;
        use std::time::{Duration, Instant};
        let home = tempfile::tempdir().unwrap();
        let via = Via::Connect(words(&["true"]));
        let l = Launcher::new(via, "h", home.path(), false).unwrap();
        let dial = |cmd: &str, arg: &str, limit| {
            let child = Command::new(cmd).arg(arg).spawn().unwrap();
            let w = Warming::Login(child, None);
            LaneDial::new(l.clone(), "a", "/s").warming(w, Instant::now() + limit)
        };
        let wait = |mut d: LaneDial| {
            let start = Instant::now();
            while !d.ready() {
                std::thread::sleep(Duration::from_millis(5));
            }
            start.elapsed()
        };
        let slow = wait(dial("sleep", "6", Duration::from_millis(100)));
        assert!((Duration::from_millis(50)..Duration::from_secs(5)).contains(&slow));
        assert!(wait(dial("true", "", Duration::from_secs(20))) < Duration::from_secs(5));
    }

    #[test]
    fn connect_plan_appends_only_the_agent() {
        let p = plan(
            &Route::Connect {
                words: words(&["virtctl", "ssh", "vmi/vm1", "--command"]),
            },
            "vm1",
            "acola-agent --x",
        );
        assert_eq!(
            p,
            words(&["virtctl", "ssh", "vmi/vm1", "--command", "acola-agent --x"])
        );
    }

    #[test]
    fn logs_are_reset_or_cut() {
        let dir = tempfile::tempdir().unwrap();
        let c = Control::new(&dir.path().join("ssh"), &words(&["ssh"]), "h");
        prepare(&c, false).unwrap();
        assert_eq!(std::fs::read_to_string(&c.log).unwrap(), "");
        let mut big =
            "debug1: kex: server->client cipher: aes128-gcm@openssh.com MAC: x\n".to_string();
        big.push_str(&"debug1: noise\n".repeat(100_000));
        std::fs::write(&c.log, &big).unwrap();
        prepare(&c, true).unwrap();
        assert_eq!(cipher_in_use(&c).as_deref(), Some(cipher::AES128_GCM));
        assert!(std::fs::metadata(&c.log).unwrap().len() < 200);
    }

    /// The launcher runs the commands it is given: `sh` stands in for a connect command.
    #[test]
    fn spawns_a_connect_command() {
        use std::io::{Read, Write};
        let l = Launcher::new(
            Via::Connect(words(&["sh", "-c"])),
            "h",
            Path::new("/nonexistent"),
            true,
        )
        .unwrap();
        let mut s = l.spawn("tr a-z A-Z", Terminal::Session).unwrap();
        s.stdin.write_all(b"lane\n").unwrap();
        drop(s.stdin);
        let mut out = String::new();
        s.stdout.read_to_string(&mut out).unwrap();
        assert_eq!(out, "LANE\n");
        assert!(s.child.wait().unwrap().success());
        assert_eq!(l.cipher(), None);
        assert_eq!((l.transport(), l.ssh_version()), ("connect", None));
    }

    #[test]
    fn forwards_of_gone_processes_are_stale() {
        let text = "1\t/a b.1\t/r/1.sock\n2\t/a b.2\t/r/2.sock\nbad line\n3\t/a.3\t/r/3.sock\n";
        let (keep, stale) = stale_forwards(text, |pid| pid != 2);
        assert_eq!(keep, "1\t/a b.1\t/r/1.sock\n3\t/a.3\t/r/3.sock\n");
        assert_eq!(stale, [("/a b.2".to_string(), "/r/2.sock".to_string())]);
        assert!(alive(std::process::id()));
    }

    #[test]
    fn a_connect_command_has_no_forward() {
        use crate::lanes::Dial;
        let l = Launcher::new(
            Via::Connect(words(&["sh", "-c"])),
            "h",
            Path::new("/nonexistent"),
            true,
        )
        .unwrap();
        let mut d = LaneDial::new(l, "acola-agent", "/home/u/.acola/run/00.sock");
        assert_eq!(
            d.forward(),
            Err("a connect command has no ssh master".into())
        );
        assert!(d.streamlocal().is_err());
        assert_eq!(d.refusal(), None);
    }

    #[test]
    fn a_host_that_looks_like_an_option_is_refused() {
        for host in ["", "-oProxyCommand=touch x", "-F/dev/null"] {
            for via in [
                Via::Ssh(words(&["ssh"])),
                Via::Connect(words(&["sh", "-c"])),
            ] {
                let e = Launcher::new(via, host, Path::new("/nonexistent"), false);
                assert!(e.is_err(), "{host:?}");
            }
        }
    }
}
