//! Remote platform layer (design.md D23): mounting the tree where only the build sees it, and
//! ending every process of the build. Linux, FreeBSD (change freebsd-host) and macOS (change
//! macos-host).

#[cfg(target_os = "freebsd")]
mod freebsd;
#[cfg(target_os = "freebsd")]
pub use freebsd::*;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

use std::ffi::{CString, OsStr, OsString};
use std::io::{self, BufRead};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// What the build runs and where.
#[derive(Debug, Clone)]
pub struct Launch {
    /// The agent's own binary, which mounts inside the namespace.
    pub agent: PathBuf,
    /// The tree's host directory, `~/.acola/work/<tree id>`.
    pub work: PathBuf,
    /// The working directory below the mount.
    pub cwd: PathBuf,
    pub argv: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    /// The umask the build starts with; none keeps the agent's.
    pub umask: Option<u32>,
    /// Mount an overlay over the tree where the host allows it (change overlay-mode V1).
    pub overlay: bool,
    /// The mode was taken by default: a host that refuses it says nothing.
    pub quiet: bool,
    /// The same-path request, an argument of the namespace script.
    pub same_path: crate::samepath::Request,
    /// The build runs in the tree's checkout of a commit, not over FUSE (change git-source G4).
    pub git: bool,
}

/// The tree's mount point, below its host directory.
pub const SRC_DIR: &str = "src";
/// The namespace's own files, below the tree's host directory.
pub const RUN_DIR: &str = "run";

/// Removes the mounts a killed agent left in the tree `work`: none where mounts are private.
#[cfg(target_os = "linux")]
pub fn clear_mounts(_work: &Path) -> io::Result<()> {
    Ok(())
}

/// Most open files the agent raises its soft limit to: some programs walk every descriptor up
/// to the limit.
const NOFILE_MAX: libc::rlim_t = 1 << 16;

/// Raises the soft limit of open files to the most the host allows, up to [`NOFILE_MAX`], and
/// returns it: the agent holds descriptors for the build's open files and, in the overlay mode
/// on macOS, its union's, and an ssh session starts at 1024 on Linux and 256 on macOS. The
/// build inherits the limit.
#[cfg(target_os = "macos")]
pub fn raise_nofile() -> io::Result<libc::rlim_t> {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a valid rlimit.
    cvt(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) })?;
    let mut per_proc: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: a NUL-terminated name and an int-sized buffer.
    cvt(unsafe {
        libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut per_proc).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    })?;
    let want = l
        .rlim_max
        .min(per_proc.max(0) as libc::rlim_t)
        .min(NOFILE_MAX);
    if want > l.rlim_cur {
        l.rlim_cur = want;
        // SAFETY: a valid rlimit.
        cvt(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &l) })?;
    }
    Ok(l.rlim_cur)
}

#[cfg(not(target_os = "macos"))]
pub fn raise_nofile() -> io::Result<libc::rlim_t> {
    let mut l = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a valid rlimit.
    cvt(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) })?;
    let want = l.rlim_max.min(NOFILE_MAX);
    if want > l.rlim_cur {
        l.rlim_cur = want;
        // SAFETY: a valid rlimit.
        cvt(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &l) })?;
    }
    Ok(l.rlim_cur)
}

pub(crate) fn cvt(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// `p` as a C string.
pub(crate) fn c(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| io::ErrorKind::InvalidInput.into())
}

/// A started build: the process whose process group holds the build (`unshare` on Linux, the
/// script on FreeBSD and macOS), the FUSE descriptor, and the socket that says which mode it
/// mounted.
pub struct Build {
    pub child: Child,
    pub fuse: OwnedFd,
    pub mode: UnixStream,
}

/// Whether the namespace script mounted the overlay, once it says so on `mode`; none when it
/// ended or did not say within the socket's receive timeout, `launch`'s 60 s (overlay-mode V1).
pub fn mounted_mode(mode: UnixStream) -> Option<bool> {
    let mut line = String::new();
    io::BufReader::new(mode).read_line(&mut line).ok()?;
    match line.trim_end() {
        "overlay" => Some(true),
        "plain" => Some(false),
        _ => None,
    }
}

/// The socket pair a build's script says its mode on: ours, which gives up after 60 s without a
/// word, and the script's, its fd 3.
fn mode_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let (ours, theirs) = UnixStream::pair()?;
    ours.set_read_timeout(Some(Duration::from_secs(60)))?;
    Ok((ours.into(), theirs.into()))
}

/// Between fork and exec: `fd` as the child's fd 3, kept across exec.
///
/// # Safety
/// Only async-signal-safe calls; for `pre_exec`.
unsafe fn as_fd3(fd: RawFd) -> io::Result<()> {
    // SAFETY: plain descriptor calls.
    unsafe {
        if fd == 3 {
            cvt(libc::fcntl(3, libc::F_SETFD, 0))?;
        } else {
            cvt(libc::dup2(fd, 3))?;
        }
    }
    Ok(())
}

/// The script's MODE: `auto` asks for the overlay without a line where the host refuses it.
fn mode_arg(overlay: bool, quiet: bool, git: bool) -> &'static str {
    if git {
        return "git";
    }
    match (overlay, quiet) {
        (true, false) => "overlay",
        (true, true) => "auto",
        (false, _) => "plain",
    }
}

/// The script's arguments after its name, the build's environment and pipes, a process group of
/// its own and the client's umask.
fn script_args(cmd: &mut Command, l: &Launch) {
    cmd.arg(&l.agent)
        .arg(&l.work)
        .arg(mode_arg(l.overlay, l.quiet, l.git))
        .arg(OsStr::from_bytes(&l.same_path.encode()))
        .arg(&l.cwd)
        .args(&l.argv)
        .envs(l.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    with_umask(cmd, l.umask);
}

/// Starts `cmd` under `umask`, if given (design.md D21).
fn with_umask(cmd: &mut Command, umask: Option<u32>) {
    if let Some(m) = umask {
        // SAFETY: umask is async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                libc::umask((m & 0o777) as libc::mode_t);
                Ok(())
            });
        }
    }
}

/// `acola agent --exec CMD...`, from the build's script: runs the build with every signal at its
/// default and none blocked. `unshare --fork` of util-linux before 2.39 leaves SIGINT and SIGTERM
/// ignored, and a shell cannot trap a signal ignored when it started.
pub fn exec_build(argv: &[OsString]) -> io::Error {
    // SAFETY: plain signal-state calls on this single-threaded helper.
    unsafe {
        for sig in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGPIPE,
        ] {
            libc::signal(sig, libc::SIG_DFL);
        }
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
    }
    match argv.split_first() {
        Some((cmd, args)) => Command::new(cmd).args(args).exec(),
        None => io::Error::from(io::ErrorKind::InvalidInput),
    }
}

fn cmsg_space(fds: usize) -> usize {
    // SAFETY: CMSG_SPACE only computes a size.
    unsafe { libc::CMSG_SPACE((fds * size_of::<RawFd>()) as u32) as usize }
}

/// No SIGPIPE from a send (macOS lacks the flag; its sockets set `SO_NOSIGPIPE` instead).
#[cfg(not(target_os = "macos"))]
const NOSIGNAL: libc::c_int = libc::MSG_NOSIGNAL;
#[cfg(target_os = "macos")]
const NOSIGNAL: libc::c_int = 0;
/// Received descriptors close on exec; macOS lacks the flag and sets it after the call.
#[cfg(not(target_os = "macos"))]
const RECV_FLAGS: libc::c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(target_os = "macos")]
const RECV_FLAGS: libc::c_int = 0;

/// Sends one byte with `fds`.
pub fn send_fds(sock: RawFd, byte: u8, fds: &[RawFd]) -> io::Result<()> {
    let mut cbuf = vec![0u8; cmsg_space(fds.len())];
    let mut b = [byte];
    let mut iov = libc::iovec {
        iov_base: b.as_mut_ptr().cast(),
        iov_len: 1,
    };
    // SAFETY: the message points at `iov` and `cbuf`, which outlive the call; the control
    // header is written inside `cbuf`, sized by CMSG_SPACE for `fds`.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = cbuf.len() as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast(), fds.len());
        if libc::sendmsg(sock, &msg, NOSIGNAL) != 1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Receives one byte and the descriptors sent with it, at most 4; `None` at the end of the
/// stream.
pub fn recv_fds(sock: RawFd) -> io::Result<(Option<u8>, Vec<OwnedFd>)> {
    let mut cbuf = vec![0u8; cmsg_space(4)];
    let mut b = [0u8];
    let mut iov = libc::iovec {
        iov_base: b.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut fds = Vec::new();
    // SAFETY: as in `send_fds`; each descriptor the kernel passed is owned once, here.
    let n = unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = cbuf.len() as _;
        let n = loop {
            match cvt(libc::recvmsg(sock, &mut msg, RECV_FLAGS) as libc::c_int) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => break r?,
            }
        };
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                let p: *const RawFd = libc::CMSG_DATA(c).cast();
                for i in 0..len / size_of::<RawFd>() {
                    fds.push(OwnedFd::from_raw_fd(p.add(i).read_unaligned()));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many descriptors",
            ));
        }
        n
    };
    #[cfg(target_os = "macos")]
    for fd in &fds {
        use std::os::fd::AsRawFd;
        // SAFETY: a descriptor owned here.
        cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    Ok(((n == 1).then_some(b[0]), fds))
}

/// `statvfs(3)` of `dir`, its counts in `u64` everywhere.
#[allow(
    clippy::useless_conversion,
    reason = "statvfs's field types differ between systems"
)]
pub(crate) fn statvfs(dir: &Path) -> Option<Statvfs> {
    let path = c(dir).ok()?;
    // SAFETY: zeroed plain data and a valid path.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(Statvfs {
        blocks: u64::from(st.f_blocks),
        bfree: u64::from(st.f_bfree),
        bavail: u64::from(st.f_bavail),
        files: u64::from(st.f_files),
        ffree: u64::from(st.f_ffree),
        bsize: u64::from(st.f_bsize),
        frsize: u64::from(st.f_frsize),
    })
}

pub(crate) struct Statvfs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u64,
    pub frsize: u64,
}

/// Free bytes for staging.
pub fn free_space(dir: &Path) -> u64 {
    statvfs(dir).map_or(0, |st| st.bavail * st.frsize)
}

/// Held by tests that start processes and by tests of `flock`: a child between fork and exec
/// holds every descriptor of the test process, and with it the locks of other tests.
#[cfg(test)]
pub(crate) fn spawn_guard() -> std::sync::MutexGuard<'static, ()> {
    static SPAWNS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    SPAWNS.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long the build may run on after a signal before it is killed (D21).
pub const KILL_AFTER: Duration = Duration::from_secs(1);

/// `~/.acola/env/profile`, if the agent can read it (design.md D21).
fn profile(home: &Path) -> Option<PathBuf> {
    let p = home.join(".acola/env/profile");
    let f = std::fs::File::open(&p).ok()?;
    f.metadata().ok()?.is_file().then_some(p)
}

/// The build's argv with `~/.acola/env/profile`, if readable, sourced first in the shell that then
/// runs it. Sourced in a function, the profile cannot change the command's arguments.
pub fn with_profile(argv: Vec<OsString>, home: &Path) -> Vec<OsString> {
    let Some(p) = profile(home).filter(|_| !argv.is_empty()) else {
        return argv;
    };
    let head = [
        "sh",
        "-c",
        r#"p() { . "$1"; }; p "$1"; shift; exec "$@""#,
        "acola-profile",
    ];
    head.into_iter()
        .map(OsString::from)
        .chain([p.as_os_str().to_owned()])
        .chain(argv)
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_open_files_limit_only_rises() {
        let before = super::raise_nofile().unwrap();
        assert!(super::raise_nofile().unwrap() >= before);
        #[cfg(target_os = "macos")]
        assert!(before > 256, "raised past an ssh session's 256: {before}");
        #[cfg(not(target_os = "macos"))]
        {
            let mut l = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: a valid rlimit.
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) };
            let want = l.rlim_max.min(super::NOFILE_MAX);
            assert!(before >= want, "raised to {want}, not lowered: {before}");
        }
    }

    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_mode_taken_by_default_asks_quietly() {
        assert_eq!(mode_arg(true, false, false), "overlay");
        assert_eq!(mode_arg(true, true, false), "auto");
        assert_eq!(mode_arg(true, true, true), "git");
        assert_eq!(
            (mode_arg(false, false, false), mode_arg(false, true, false)),
            ("plain", "plain")
        );
    }

    /// A command that prints `$X` and its argument, and a home for it.
    fn setup() -> (tempfile::TempDir, PathBuf, Vec<OsString>) {
        let home = tempfile::tempdir().unwrap();
        let p = home.path().join(".acola/env/profile");
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let cmd = ["sh", "-c", r#"echo "${X-}" "$1""#, "cmd", "a b"];
        (home, p, cmd.map(OsString::from).to_vec())
    }

    #[test]
    fn without_a_profile_the_command_is_unchanged() {
        let (home, p, cmd) = setup();
        assert_eq!(with_profile(cmd.clone(), home.path()), cmd);
        fs::create_dir(&p).unwrap();
        assert_eq!(with_profile(cmd.clone(), home.path()), cmd, "a directory");
    }

    #[test]
    fn the_command_runs_after_the_profile() {
        let (home, p, cmd) = setup();
        // A last command that fails does not stop the build.
        // Nor does a profile that changes its positional parameters.
        fs::write(&p, "export X=from-profile\nset -- x\nshift\nfalse\n").unwrap();
        let full = with_profile(cmd.clone(), home.path());
        assert_eq!(full[4], p);
        assert_eq!(full[5..], cmd);
        let out = Command::new(&full[0]).args(&full[1..]).output().unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"from-profile a b\n");
        assert_eq!(with_profile(vec![], home.path()), Vec::<OsString>::new());
    }

    fn umask_of(umask: Option<u32>) -> String {
        let _g = spawn_guard();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "umask"]);
        with_umask(&mut cmd, umask);
        String::from_utf8(cmd.output().unwrap().stdout).unwrap()
    }

    #[test]
    fn the_build_starts_under_the_clients_umask() {
        assert_eq!(umask_of(Some(0o022)), "0022\n");
        assert_eq!(umask_of(Some(0o002)), "0002\n");
        assert_eq!(umask_of(Some(0o1077)), "0077\n");
        // None keeps the agent's own.
        let own = {
            let _g = spawn_guard();
            Command::new("sh").args(["-c", "umask"]).output().unwrap()
        };
        assert_eq!(umask_of(None).as_bytes(), own.stdout);
    }

    #[test]
    fn an_unreadable_profile_is_skipped() {
        let (home, p, cmd) = setup();
        fs::write(&p, "export X=1\n").unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway.
        if fs::File::open(&p).is_err() {
            assert_eq!(with_profile(cmd.clone(), home.path()), cmd);
        }
    }
}
