//! macOS (change macos-host): the tree mounted with macFUSE for the host user, through macFUSE's
//! mount helper; the build in a process group of its own, ended with its descendants.

use std::collections::HashSet;
use std::ffi::CStr;
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use super::{Build, Launch, RUN_DIR, SRC_DIR, as_fd3, c, cvt, mode_pair, recv_fds, script_args};

/// The build's script.
const SCRIPT: &str = include_str!("macos.sh");
/// macFUSE's mount helper, as its libfuse runs it (design.md M1).
const HELPER: &str = "/Library/Filesystems/macfuse.fs/Contents/Resources/mount_macfuse";
/// What every mount gets (design.md M1).
const OPTIONS: &str = "fsname=acola,volname=acola,noappledouble,noapplexattr,nobrowse,daemon_timeout=600,iosize=1048576";
/// How to get macFUSE, when neither backend mounts.
const INSTALL: &str = "install macFUSE 5 (https://macfuse.github.io) and allow its kernel extension (System Settings, Privacy & Security, then a restart); its FSKit backend is not supported yet";

pub mod samepath {
    //! The client's path (change same-path) is off on macOS: without a mount namespace it would
    //! be a mount every process of the user sees (design.md M4).

    use std::io;
    use std::path::{Path, PathBuf};

    use crate::samepath::{Request, off, recorded};

    /// Why the build does not get the client's path, when the client asked for it.
    pub const NO_NAMESPACE: &str = "macOS hosts have no private mount namespace";

    /// `acola agent --same-path WORK SRC REQUEST`: the build runs at `src`, with the reason
    /// reported, and said on stderr when the setting was explicit.
    pub fn helper(work: &Path, src: &Path, req: &[u8]) -> io::Result<PathBuf> {
        let req = Request::decode(req).ok_or_else(|| io::Error::other("bad same-path request"))?;
        let why = req.path.err().unwrap_or_else(|| NO_NAMESPACE.into());
        off(work, src, req.explicit, &why, recorded(work))
    }
}

/// How long the mount helper may take to hand over the FUSE descriptor.
const MOUNT_WAIT: Duration = Duration::from_secs(60);

/// Mounts are the host user's, seen by all its processes: builds of one tree take turns
/// (design.md M2).
pub const PRIVATE_MOUNTS: bool = false;

/// The overlay mode does not run on unionfs here (freebsd-overlay G5, G7).
pub const UNIONFS: bool = false;

/// The overlay mode runs only where `.acola` asks for it (change macos-overlay).
pub const OVERLAY_BY_DEFAULT: bool = false;

/// Whether the kernel keeps output directories on the host's disk: macOS has no mount for an
/// unprivileged user (macos-host M4), so the agent's file system serves them (fuse-outputs O1).
pub const KERNEL_OUTPUTS: bool = false;

/// Whether the agent's file system serves the overlay mode's union: macOS has no union mount for
/// a user (change macos-overlay U1).
pub const AGENT_UNION: bool = true;

/// The owner of the file system's files: the host user the agent runs as.
pub fn owner() -> (u32, u32) {
    // SAFETY: no preconditions.
    unsafe { (libc::geteuid(), libc::getegid()) }
}

/// This boot's id: `kern.bootsessionuuid`, new at every boot.
pub fn boot_id() -> io::Result<String> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: a valid name, and a buffer of the length given.
    cvt(unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    })?;
    let id = CStr::from_bytes_until_nul(&buf[..len.min(buf.len())])
        .map_err(|_| io::Error::other("kern.bootsessionuuid: not a string"))?;
    Ok(id.to_string_lossy().into_owned())
}

/// The write ends of the guards' pipes, by script: closed, a guard ends its build (design.md M4).
static GUARDS: Mutex<Vec<(u32, OwnedFd)>> = Mutex::new(Vec::new());

/// Unmounts `p`, whether or not its file system still answers.
fn unmount(p: &Path) -> io::Result<()> {
    let p = c(p)?;
    // SAFETY: a valid C string.
    cvt(unsafe { libc::unmount(p.as_ptr(), libc::MNT_FORCE) }).map(drop)
}

/// Removes the mount a killed agent left in the tree `work`; the caller holds its lock.
pub fn clear_mounts(work: &Path) -> io::Result<()> {
    let src = work.join(SRC_DIR);
    if !is_macfuse_root(&src) {
        return Ok(());
    }
    unmount(&src)
        .map_err(|e| io::Error::new(e.kind(), format!("unmounting {}: {e}", src.display())))
}

/// Whether `p` is the root of a macFUSE mount. Its parent is resolved, not `p`, so that no
/// lookup goes to the file system.
fn is_macfuse_root(p: &Path) -> bool {
    let (Some(parent), Some(name), Ok(cp)) = (p.parent(), p.file_name(), c(p)) else {
        return false;
    };
    // SAFETY: zeroed plain data and a valid path.
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(cp.as_ptr(), &mut st) } != 0 {
        return false;
    }
    // SAFETY: statfs NUL-terminates both names.
    let (kind, on) = unsafe {
        (
            CStr::from_ptr(st.f_fstypename.as_ptr()),
            CStr::from_ptr(st.f_mntonname.as_ptr()),
        )
    };
    kind.to_bytes().starts_with(b"macfuse")
        && fs::canonicalize(parent)
            .is_ok_and(|d| d.join(name).as_os_str().as_bytes() == on.to_bytes())
}

/// The helper's arguments and environment for mounting on `src` with `options`, the socket's
/// end at descriptor `fd` (macFUSE's `lib/mount_darwin.c`).
fn helper_command(src: &Path, options: &str, fd: i32, daemon: &Path) -> Command {
    let mut cmd = Command::new(HELPER);
    cmd.args(["-o", options])
        .arg(src)
        .env("_FUSE_COMMFD", fd.to_string())
        .env("_FUSE_COMMVERS", "2")
        .env("_FUSE_CALL_BY_LIB", "1")
        .env("_FUSE_DAEMON_PATH", daemon);
    cmd
}

/// A mount the helper is making: the descriptor came, the mount completes once INIT is answered.
struct Mounting {
    fuse: OwnedFd,
    helper: Child,
    comm: UnixStream,
}

/// What `child` wrote to its piped stderr, once it closed it.
fn stderr_of(child: &mut Child) -> String {
    let mut err = String::new();
    if let Some(mut e) = child.stderr.take() {
        let _ = e.read_to_string(&mut err);
    }
    err.trim().replace('\n', "; ")
}

/// Runs the helper with `options` until it hands over the FUSE descriptor.
fn start_mount(src: &Path, options: &str) -> io::Result<Mounting> {
    let (comm, theirs) = UnixStream::pair()?;
    let fd = theirs.as_raw_fd();
    let mut cmd = helper_command(src, options, fd, &std::env::current_exe()?);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || cvt(libc::fcntl(fd, libc::F_SETFD, 0)).map(drop));
    }
    let mut helper = cmd
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("{HELPER}: {e}")))?;
    drop(theirs);
    comm.set_read_timeout(Some(MOUNT_WAIT))?;
    match recv_fds(comm.as_raw_fd()) {
        Ok((Some(_), mut fds)) if fds.len() == 1 => Ok(Mounting {
            fuse: fds.pop().unwrap(),
            helper,
            comm,
        }),
        got => {
            let _ = helper.kill();
            let err = stderr_of(&mut helper);
            let st = helper.wait()?;
            Err(io::Error::other(match got {
                Err(e) => e.to_string(),
                Ok(_) if err.is_empty() => format!("the helper ended ({st}) without a descriptor"),
                Ok(_) => err,
            }))
        }
    }
}

/// Mounts with macFUSE's kernel extension (design.md M1).
fn mount(src: &Path) -> io::Result<Mounting> {
    start_mount(src, OPTIONS)
        .map_err(|e| io::Error::other(format!("macFUSE did not mount ({e}): {INSTALL}")))
}

/// Waits for the helper to finish the mount, which it does once the FUSE session answers INIT,
/// and tells the build's script on `script`.
fn finish_mount(mut m: Mounting, src: PathBuf, mut script: UnixStream) {
    let mut status = [0u8; 4];
    let said = (m.comm.read_exact(&mut status).ok()).map(|()| i32::from_ne_bytes(status));
    let err = stderr_of(&mut m.helper);
    let exit = m.helper.wait();
    drop(m.fuse);
    let line = if is_macfuse_root(&src) {
        "mounted".to_string()
    } else {
        format!("macFUSE did not mount (status {said:?}, helper {exit:?}) {err}")
    };
    let _ = script.write_all(format!("{line}\n").as_bytes());
}

/// `fd` again at 10 or above, close-on-exec, so that passing it to fds 3 and 4 overwrites no
/// other descriptor passed.
fn high(fd: &impl AsRawFd) -> io::Result<OwnedFd> {
    // SAFETY: a valid descriptor; F_DUPFD_CLOEXEC returns a new one.
    let n = cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) })?;
    // SAFETY: a new descriptor, owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(n) })
}

/// A pipe: its read and write ends, close-on-exec.
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut p: [RawFd; 2] = [0; 2];
    // SAFETY: a valid array for two descriptors.
    cvt(unsafe { libc::pipe(p.as_mut_ptr()) })?;
    // SAFETY: pipe returned two new descriptors.
    let (r, w) = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
    for fd in [&r, &w] {
        // SAFETY: a valid descriptor.
        cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
    }
    Ok((r, w))
}

/// Starts the build's script in a process group of its own. Its stdout and stderr are piped; the
/// script waits for the mount, which the helper completes once the FUSE session answers. fd 4 is
/// the guard's pipe, whose write end only the agent holds.
pub fn launch(l: &Launch) -> io::Result<Build> {
    // The upper and state directories are made by the session's start (overlay-mode V12).
    for d in [SRC_DIR, RUN_DIR] {
        fs::create_dir_all(l.work.join(d))?;
    }
    clear_mounts(&l.work)?;
    let src = l.work.join(SRC_DIR);
    let m = mount(&src).map_err(|e| io::Error::new(e.kind(), format!("mounting the tree: {e}")))?;
    let fuse = m.fuse.try_clone()?;
    match start(l) {
        Ok((child, mode, alive)) => {
            GUARDS.lock().unwrap().push((child.id(), alive));
            let to_script = mode.try_clone()?;
            std::thread::Builder::new()
                .name("acola-mount".into())
                .spawn(move || finish_mount(m, src, to_script))?;
            Ok(Build { child, fuse, mode })
        }
        Err(e) => {
            drop((m, fuse));
            let _ = unmount(&src);
            Err(e)
        }
    }
}

/// The script with fd 3 the mode socket's end and fd 4 the guard pipe's read end; the mode
/// socket and the guard pipe's write end.
fn start(l: &Launch) -> io::Result<(Child, UnixStream, OwnedFd)> {
    let (ours, theirs) = mode_pair()?;
    let (gone, alive) = pipe()?;
    let (theirs, gone) = (high(&theirs)?, high(&gone)?);
    let (their_fd, gone_fd) = (theirs.as_raw_fd(), gone.as_raw_fd());
    let mut cmd = Command::new("sh");
    cmd.args(["-c", SCRIPT, "acola-build"]);
    script_args(&mut cmd, l);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            as_fd3(their_fd)?;
            cvt(libc::dup2(gone_fd, 4)).map(drop)
        });
    }
    let child = cmd
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("starting the build's script: {e}")))?;
    Ok((child, UnixStream::from(ours), alive))
}

/// `PROC_PGRP_ONLY` and `PROC_PPID_ONLY` of `<sys/proc_info.h>`.
const PROC_PGRP_ONLY: u32 = 2;
const PROC_PPID_ONLY: u32 = 6;

/// The processes `proc_listpids` lists for `kind` and `arg`.
fn list_pids(kind: u32, arg: u32) -> Vec<u32> {
    // SAFETY: a null buffer asks for the size.
    let size = unsafe { libc::proc_listpids(kind, arg, std::ptr::null_mut(), 0) };
    if size <= 0 {
        return Vec::new();
    }
    // Room for processes started meanwhile.
    let mut pids = vec![0i32; size as usize / size_of::<i32>() + 64];
    let size = (pids.len() * size_of::<i32>()) as libc::c_int;
    // SAFETY: a buffer of `size` bytes.
    let n = unsafe { libc::proc_listpids(kind, arg, pids.as_mut_ptr().cast(), size) };
    pids.truncate(n.max(0) as usize / size_of::<i32>());
    pids.into_iter()
        .filter(|&p| p > 0)
        .map(|p| p as u32)
        .collect()
}

/// The processes of process group `pgid`.
fn group_members(pgid: u32) -> Vec<u32> {
    list_pids(PROC_PGRP_ONLY, pgid)
}

/// `pid`'s descendants.
fn descendants(pid: u32) -> Vec<u32> {
    let mut seen = HashSet::new();
    let mut next = vec![pid];
    while let Some(p) = next.pop() {
        next.extend(
            list_pids(PROC_PPID_ONLY, p)
                .into_iter()
                .filter(|&c| seen.insert(c)),
        );
    }
    seen.into_iter().collect()
}

/// Ends every process of the build that can be found: the script's descendants, stopped first
/// so that none forks meanwhile, and its process group (design.md M4).
pub fn kill_build(child: &mut Child) {
    kill_tree(child.id());
    let _ = child.kill();
}

/// Kills the script `pgid`'s descendants and process group.
fn kill_tree(pgid: u32) {
    for p in descendants(pgid) {
        // SAFETY: kill has no memory preconditions.
        unsafe { libc::kill(p as i32, libc::SIGSTOP) };
    }
    // Stopped, they still may have forked once more before the stop.
    // SAFETY: as above.
    unsafe {
        libc::killpg(pgid as i32, libc::SIGKILL);
        for p in descendants(pgid) {
            libc::kill(p as i32, libc::SIGKILL);
        }
    }
}

/// Sends `sig` to the build's process group but the script, which waits for the build and exits
/// with its status.
pub fn signal_build(script: u32, sig: i32) {
    for pid in group_members(script).into_iter().filter(|&p| p != script) {
        // SAFETY: kill has no memory preconditions.
        unsafe { libc::kill(pid as i32, sig) };
    }
}

/// After the build's script has exited, or the session failed: what the build left running is
/// killed, its guard ends, and the tree's mount goes, which ends the FUSE session (design.md M4).
pub fn end_build(script: u32, work: &Path) {
    kill_tree(script);
    GUARDS.lock().unwrap().retain(|(s, _)| *s != script);
    if let Err(e) = unmount(&work.join(SRC_DIR))
        && e.raw_os_error() != Some(libc::EINVAL)
    {
        eprintln!(
            "acola-agent: unmounting {}: {e}",
            work.join(SRC_DIR).display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::signal_build;
    use std::collections::HashMap;
    use std::ffi::OsStr;
    use std::os::unix::process::CommandExt;
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;

    #[test]
    fn the_helper_runs_as_macfuses_libfuse_runs_it() {
        let cmd = helper_command(Path::new("/w/src"), OPTIONS, 7, Path::new("/bin/agent"));
        assert_eq!(cmd.get_program(), HELPER);
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            [OsStr::new("-o"), OsStr::new(OPTIONS), OsStr::new("/w/src")]
        );
        let env: HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(env[OsStr::new("_FUSE_COMMFD")], Some(OsStr::new("7")));
        assert_eq!(env[OsStr::new("_FUSE_COMMVERS")], Some(OsStr::new("2")));
        assert_eq!(env[OsStr::new("_FUSE_CALL_BY_LIB")], Some(OsStr::new("1")));
        assert_eq!(
            env[OsStr::new("_FUSE_DAEMON_PATH")],
            Some(OsStr::new("/bin/agent"))
        );
    }

    #[test]
    fn options_keep_the_tree_to_its_user() {
        assert!(!OPTIONS.contains("allow_other") && !OPTIONS.contains("allow_root"));
        assert!(OPTIONS.split(',').any(|o| o == "nobrowse"));
    }

    #[test]
    fn a_plain_directory_is_no_mount() {
        let w = tempfile::tempdir().unwrap();
        assert!(!is_macfuse_root(w.path()));
    }

    /// A process group like a build's: `sh` with a child that forks a grandchild.
    fn group() -> Child {
        Command::new("sh")
            .args(["-c", "sh -c 'sleep 30 & sleep 30; :' & wait"])
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap()
    }

    fn wait_for(mut f: impl FnMut() -> bool) -> bool {
        for _ in 0..500 {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn group_and_descendants_are_found() {
        let _g = crate::platform::spawn_guard();
        let mut g = group();
        let pgid = g.id();
        assert!(wait_for(|| descendants(pgid).len() >= 3));
        let members = group_members(pgid);
        assert!(members.contains(&pgid));
        for d in descendants(pgid) {
            assert!(members.contains(&d), "{d} in the group");
        }
        kill_build(&mut g);
        assert_eq!(g.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(wait_for(|| group_members(pgid).is_empty()));
    }

    #[test]
    fn a_descendant_that_left_the_group_is_killed() {
        let _g = crate::platform::spawn_guard();
        // `perl -e setpgrp` stands in for a build server that makes a group of its own.
        let mut g = Command::new("sh")
            .args(["-c", "perl -e 'setpgrp(0, 0); sleep 30' & wait"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = g.id();
        assert!(wait_for(|| !descendants(pgid).is_empty()));
        let left = descendants(pgid)[0] as i32;
        assert!(wait_for(|| unsafe { libc::getpgid(left) } == left));
        kill_build(&mut g);
        let _ = g.wait();
        assert!(wait_for(|| unsafe { libc::kill(left, 0) } != 0));
    }

    #[test]
    fn signals_spare_the_script() {
        let _g = crate::platform::spawn_guard();
        let mut g = group();
        let pgid = g.id();
        assert!(wait_for(|| descendants(pgid).len() >= 3));
        signal_build(pgid, libc::SIGTERM);
        // The script's `wait` returns once its child ends; it then exits on its own.
        let st = g.wait().unwrap();
        assert_eq!(st.signal(), None);
        // SAFETY: kill has no memory preconditions.
        unsafe { libc::killpg(pgid as i32, libc::SIGKILL) };
        assert!(wait_for(|| group_members(pgid).is_empty()));
    }

    #[test]
    fn a_pipe_and_high_descriptors_close_on_exec() {
        let (r, w) = pipe().unwrap();
        let h = high(&r).unwrap();
        assert!(h.as_raw_fd() >= 10);
        for fd in [&r, &w, &h] {
            // SAFETY: the descriptor's flags only.
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
            assert_ne!(flags & libc::FD_CLOEXEC, 0);
        }
    }

    /// The build's script with a fake agent in `w`: fd 3 a socket whose other end is returned, fd
    /// 4 the guard's pipe whose write end is returned.
    fn script(w: &Path, mode: &str, argv: &[&str]) -> (Child, UnixStream, OwnedFd) {
        let agent = w.join("agent");
        fs::write(
            &agent,
            "#!/bin/sh\nshift\ncase $1 in\n--same-path) echo \"$3\" ;;\n--exec) shift; exec \"$@\" ;;\nesac\n",
        )
        .unwrap();
        fs::set_permissions(&agent, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let src = w.join(SRC_DIR);
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::create_dir_all(w.join("overlay")).unwrap();
        fs::create_dir_all(w.join(RUN_DIR)).unwrap();
        fs::write(src.join(".acola"), "").unwrap();
        let l = Launch {
            agent,
            work: w.to_path_buf(),
            cwd: "sub".into(),
            argv: argv.iter().map(Into::into).collect(),
            env: vec![],
            umask: None,
            overlay: mode == "overlay",
            quiet: false,
            same_path: crate::samepath::Request::new(None, false),
            git: false,
        };
        start(&l).unwrap()
    }

    #[test]
    fn the_script_says_the_mode_and_runs_the_build() {
        let _g = crate::platform::spawn_guard();
        // The agent serves the overlay's union (macos-overlay U1).
        for (mode, union) in [("overlay", true), ("plain", false)] {
            let w = tempfile::tempdir().unwrap();
            let (child, mut ours, _alive) = script(w.path(), mode, &["sh", "-c", "pwd; echo ran"]);
            ours.write_all(b"mounted\n").unwrap();
            assert_eq!(mounted_mode_of(ours), Some(union));
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "{out:?}");
            let stdout = String::from_utf8(out.stdout).unwrap();
            assert!(stdout.ends_with("/src/sub\nran\n"), "{stdout}");
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert!(!stderr.contains("overlay mode is off"), "{stderr}");
            // The agent's file system serves output directories (fuse-outputs O6).
            assert!(!stderr.contains("output director"), "{stderr}");
            assert!(!w.path().join("src/target").exists());
            assert_eq!(
                fs::read_to_string(w.path().join("overlay/mounted")).unwrap(),
                format!("{mode}\n")
            );
        }
    }

    fn mounted_mode_of(s: UnixStream) -> Option<bool> {
        crate::platform::mounted_mode(s)
    }

    #[test]
    fn a_failed_mount_ends_the_script_before_the_build() {
        let _g = crate::platform::spawn_guard();
        let w = tempfile::tempdir().unwrap();
        let (child, mut ours, _alive) = script(w.path(), "plain", &["touch", "ran"]);
        ours.write_all(b"macFUSE did not mount\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(125));
        assert!(String::from_utf8_lossy(&out.stderr).contains("macFUSE did not mount"));
        assert!(!w.path().join("src/sub/ran").exists());
    }

    #[test]
    fn the_guard_ends_the_build_when_the_agent_is_gone() {
        let _g = crate::platform::spawn_guard();
        let w = tempfile::tempdir().unwrap();
        let (mut child, mut ours, alive) = script(w.path(), "plain", &["sleep", "30"]);
        ours.write_all(b"mounted\n").unwrap();
        let pgid = child.id();
        assert!(wait_for(|| descendants(pgid).len() >= 2));
        drop(alive);
        assert!(wait_for(|| group_members(pgid).len() <= 1));
        let _ = child.wait();
        assert!(wait_for(|| group_members(pgid).is_empty()));
    }

    #[test]
    fn the_boot_id_is_the_boot_session() {
        use crate::overlay::{Disk, RealDisk};
        let id = RealDisk.boot_id().unwrap();
        assert_eq!(id.len(), 36, "{id}");
        assert_eq!(RealDisk.boot_id().unwrap(), id);
    }
}
