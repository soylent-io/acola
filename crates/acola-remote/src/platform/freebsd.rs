//! FreeBSD (change freebsd-host): the tree mounted by the agent itself with `fusefs`
//! (`vfs.usermount`), the build one subtree of the agent as a reaper (`procctl`), and the mounts,
//! which are global, removed when the build ends.

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use super::{Build, Launch, RUN_DIR, SRC_DIR, as_fd3, c, cvt, mode_pair, script_args};

/// The build's script: the namespace script's steps that apply without a namespace.
const SCRIPT: &str = include_str!("freebsd.sh");

/// Mounts are global: builds of one tree take turns (design.md H5).
pub const PRIVATE_MOUNTS: bool = false;

/// The overlay mode runs on unionfs (freebsd-overlay): a rename loses a lower directory's
/// entries (G5), and `rmdir` can panic a kernel without the fix, so the mode needs the host's
/// `overlay = true` (G7).
pub const UNIONFS: bool = true;

/// The overlay mode runs only where `.acola` asks for it (freebsd-overlay G7).
pub const OVERLAY_BY_DEFAULT: bool = false;

/// Whether the kernel keeps output directories on the host's disk (fuse-outputs O1): nullfs
/// (freebsd-host H8).
pub const KERNEL_OUTPUTS: bool = true;

/// Whether the agent's file system serves the overlay mode's union: here the kernel mounts it,
/// unionfs (freebsd-overlay).
pub const AGENT_UNION: bool = false;

/// The owner the FUSE file system reports: the agent's user, who owns the mount point, so that
/// output directories can be mounted over its directories (H8).
pub fn owner() -> (u32, u32) {
    // SAFETY: no preconditions.
    unsafe { (libc::geteuid(), libc::getegid()) }
}

/// This boot's id: `kern.boot_id`, random at every boot; where a release lacks it, the boot
/// time, which a clock step moves.
pub fn boot_id() -> io::Result<String> {
    let mut id = [0u8; 16];
    match sysctl(c"kern.boot_id", &mut id) {
        Ok(n) => Ok(acola_proto::hex(&id[..n])),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
            // SAFETY: zeroed plain data.
            let mut tv: libc::timeval = unsafe { std::mem::zeroed() };
            // SAFETY: timeval is plain data, viewed as its bytes.
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(
                    (&raw mut tv).cast::<u8>(),
                    size_of::<libc::timeval>(),
                )
            };
            sysctl(c"kern.boottime", bytes)?;
            Ok(format!("{}.{:06}", tv.tv_sec, tv.tv_usec))
        }
        Err(e) => Err(e),
    }
}

/// Reads the sysctl `name` into `buf`; the length it filled.
fn sysctl(name: &CStr, buf: &mut [u8]) -> io::Result<usize> {
    let mut len = buf.len();
    // SAFETY: a valid name, and a buffer of the length given.
    cvt(unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null(),
            0,
        )
    })?;
    Ok(len.min(buf.len()))
}

/// The tree's `src` as the kernel names its mounts: with symlinks resolved, as where `/home`
/// links to `/usr/home`.
fn tree_src(work: &Path) -> io::Result<PathBuf> {
    Ok(fs::canonicalize(work)?.join(SRC_DIR))
}

/// Removes the mounts a killed agent left in the tree `work`; the caller holds its lock.
pub fn clear_mounts(work: &Path) -> io::Result<()> {
    unmount_below(&tree_src(work)?)
}

/// `nmount(2)` with `opts`, name and value pairs; the error names the target and the kernel's
/// message.
fn nmount(target: &Path, opts: &[(&CStr, &[u8])], flags: libc::c_int) -> io::Result<()> {
    let target_c = c(target)?;
    let mut errmsg = [0u8; 256];
    let mut iov = Vec::with_capacity(2 * opts.len() + 4);
    let mut push = |p: *const u8, len: usize| {
        iov.push(libc::iovec {
            iov_base: p as *mut libc::c_void,
            iov_len: len,
        })
    };
    let fspath = c"fspath";
    push(fspath.as_ptr().cast(), fspath.to_bytes_with_nul().len());
    push(target_c.as_ptr().cast(), target_c.to_bytes_with_nul().len());
    for (k, v) in opts {
        push(k.as_ptr().cast(), k.to_bytes_with_nul().len());
        push(v.as_ptr(), v.len());
    }
    let em = c"errmsg";
    push(em.as_ptr().cast(), em.to_bytes_with_nul().len());
    push(errmsg.as_mut_ptr(), errmsg.len());
    // SAFETY: every iovec points at memory that outlives the call; the kernel copies the strings
    // and writes at most `errmsg.len()` bytes to `errmsg`.
    let r = unsafe { libc::nmount(iov.as_mut_ptr(), iov.len() as libc::c_uint, flags) };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    let msg = CStr::from_bytes_until_nul(&errmsg)
        .ok()
        .and_then(|m| m.to_str().ok())
        .filter(|m| !m.is_empty())
        .map(|m| format!(" ({m})"))
        .unwrap_or_default();
    Err(io::Error::new(
        e.kind(),
        format!("mount on {}: {e}{msg}", target.display()),
    ))
}

/// Mounts `fusefs` on `src` without privileges (`vfs.usermount=1`) and returns the descriptor to
/// serve (design.md H2). The mount returns before the descriptor's INIT is answered.
fn mount_fuse(src: &Path) -> io::Result<OwnedFd> {
    let dev = File::options()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .map_err(|e| io::Error::new(e.kind(), format!("/dev/fuse: {e}; is fusefs loaded?")))?;
    let fd = format!("{}\0", dev.as_raw_fd());
    let opts: [(&CStr, &[u8]); 4] = [
        (c"fstype", b"fusefs\0"),
        (c"from", b"/dev/fuse\0"),
        (c"fd", fd.as_bytes()),
        (c"subtype", b"acola\0"),
    ];
    nmount(src, &opts, libc::MNT_NOSUID).map_err(|e| {
        let hint = match e.raw_os_error() {
            Some(libc::EPERM) => "; FreeBSD hosts need vfs.usermount=1",
            Some(libc::EINVAL) | Some(libc::ENODEV) => "; FreeBSD hosts need fusefs loaded",
            _ => "",
        };
        io::Error::new(e.kind(), format!("{e}{hint}"))
    })?;
    Ok(dev.into())
}

/// `procctl(2)`'s reaper command `cmd` on the agent itself.
///
/// # Safety
/// `arg` is null or points at the type `cmd` reads or fills.
unsafe fn reap_ctl(cmd: libc::c_int, arg: *mut libc::c_void) -> io::Result<()> {
    // SAFETY: as the caller ensures; P_PID 0 is the calling process.
    cvt(unsafe { libc::procctl(libc::P_PID, 0, cmd, arg) }).map(drop)
}

/// Makes the agent a reaper: the build's orphans stay its descendants (H3).
fn become_reaper() -> io::Result<()> {
    // SAFETY: PROC_REAP_ACQUIRE takes no argument.
    match unsafe { reap_ctl(libc::PROC_REAP_ACQUIRE, std::ptr::null_mut()) } {
        // Already one, from an earlier call.
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => Ok(()),
        r => r,
    }
}

/// Starts the build's script as the agent's child, with the tree mounted. Its stdout and stderr
/// are piped; a mount an earlier agent left is removed first (H4).
pub fn launch(l: &Launch) -> io::Result<Build> {
    // The upper and state directories are made by the session's start (overlay-mode V12).
    for d in [SRC_DIR, RUN_DIR] {
        fs::create_dir_all(l.work.join(d))?;
    }
    become_reaper()?;
    let src = tree_src(&l.work)?;
    unmount_below(&src)?;
    let fuse = mount_fuse(&src)
        .map_err(|e| io::Error::new(e.kind(), format!("mounting the tree: {e}")))?;
    match start(l) {
        Ok((child, mode)) => Ok(Build { child, fuse, mode }),
        Err(e) => {
            // Closed first: the mount then needs no answer to go.
            drop(fuse);
            let _ = unmount_below(&src);
            Err(e)
        }
    }
}

fn start(l: &Launch) -> io::Result<(Child, UnixStream)> {
    let (ours, theirs) = mode_pair()?;
    let their_fd = theirs.as_raw_fd();
    let mut cmd = Command::new("sh");
    cmd.args(["-c", SCRIPT, "acola-build"]);
    script_args(&mut cmd, l, None);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            // The script dies with the agent, even when the agent is killed.
            let mut sig = libc::SIGKILL;
            cvt(libc::procctl(
                libc::P_PID,
                0,
                libc::PROC_PDEATHSIG_CTL,
                (&raw mut sig).cast(),
            ))?;
            as_fd3(their_fd)
        });
    }
    let child = cmd
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("starting the build's script: {e}")))?;
    drop(theirs);
    Ok((child, UnixStream::from(ours)))
}

/// `sys/procctl.h`'s reaper structures, which `libc` lacks.
mod reaper {
    #[repr(C)]
    pub struct Status {
        pub flags: u32,
        pub children: u32,
        pub descendants: u32,
        pub reaper: libc::pid_t,
        pub pid: libc::pid_t,
        pub pad: [u32; 15],
    }

    #[repr(C)]
    #[derive(Clone)]
    pub struct PidInfo {
        pub pid: libc::pid_t,
        pub subtree: libc::pid_t,
        pub flags: u32,
        pub pad: [u32; 15],
    }

    #[repr(C)]
    pub struct Pids {
        pub count: u32,
        pub pad: [u32; 15],
        pub pids: *mut PidInfo,
    }

    #[repr(C)]
    pub struct Kill {
        pub sig: libc::c_int,
        pub flags: u32,
        pub subtree: libc::pid_t,
        pub killed: u32,
        pub fpid: libc::pid_t,
        pub pad: [u32; 15],
    }

    pub const PIDINFO_VALID: u32 = 1;
    pub const KILL_SUBTREE: u32 = 2;
}

/// One descendant of the reaper, from `PROC_REAP_GETPIDS`.
#[derive(Debug, Clone, Copy)]
struct Descendant {
    pid: u32,
    /// The pid of the reaper's child it descends from.
    subtree: u32,
}

/// The agent's descendants, also those it inherited as their reaper.
fn descendants() -> Vec<Descendant> {
    // SAFETY: zeroed plain data.
    let mut st: reaper::Status = unsafe { std::mem::zeroed() };
    // SAFETY: a buffer of the type PROC_REAP_STATUS fills.
    if unsafe { reap_ctl(libc::PROC_REAP_STATUS, (&raw mut st).cast()) }.is_err() {
        return Vec::new();
    }
    // Room for processes started meanwhile.
    let n = st.descendants as usize + 64;
    // SAFETY: zeroed plain data.
    let mut info: Vec<reaper::PidInfo> = vec![unsafe { std::mem::zeroed() }; n];
    // SAFETY: zeroed plain data.
    let mut rp: reaper::Pids = unsafe { std::mem::zeroed() };
    rp.count = n as u32;
    rp.pids = info.as_mut_ptr();
    // SAFETY: `rp` points at `n` entries, which the kernel fills at most.
    if unsafe { reap_ctl(libc::PROC_REAP_GETPIDS, (&raw mut rp).cast()) }.is_err() {
        return Vec::new();
    }
    info.iter()
        .filter(|i| i.flags & reaper::PIDINFO_VALID != 0)
        .map(|i| Descendant {
            pid: i.pid as u32,
            subtree: i.subtree as u32,
        })
        .collect()
}

/// The processes of the build whose script is `script`, but the script itself.
fn build_processes(all: &[Descendant], script: u32) -> Vec<u32> {
    all.iter()
        .filter(|d| d.subtree == script && d.pid != script)
        .map(|d| d.pid)
        .collect()
}

/// Sends `sig` to the build's processes: the script's subtree, but not the script, which waits
/// for the build and exits with its status (H3).
pub fn signal_build(script: u32, sig: i32) {
    for pid in build_processes(&descendants(), script) {
        // SAFETY: kill has no memory preconditions.
        unsafe { libc::kill(pid as i32, sig) };
    }
}

/// Kills the script's whole subtree, the script included.
fn kill_subtree(script: u32) {
    // SAFETY: zeroed plain data.
    let mut rk: reaper::Kill = unsafe { std::mem::zeroed() };
    rk.sig = libc::SIGKILL;
    rk.flags = reaper::KILL_SUBTREE;
    rk.subtree = script as libc::pid_t;
    // SAFETY: a buffer of the type PROC_REAP_KILL takes; ESRCH, nothing left, is fine.
    let _ = unsafe { reap_ctl(libc::PROC_REAP_KILL, (&raw mut rk).cast()) };
}

/// Waits up to 2 s for the killed subtree of `script` to be gone. Its orphans are the agent's
/// children, as their reaper, and stay zombies until the agent waits for them: one left at the
/// agent's exit is not always reaped by init.
fn reap_subtree(script: u32) {
    for _ in 0..200 {
        let left = build_processes(&descendants(), script);
        if left.is_empty() {
            return;
        }
        for pid in left {
            // SAFETY: no memory preconditions; ECHILD, someone else's child, is fine.
            unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Ends every process of the build.
pub fn kill_build(child: &mut Child) {
    kill_subtree(child.id());
    let _ = child.kill();
}

/// After the build's script has exited, or the session failed: what the build left running is killed, as Linux's
/// `--kill-child` does, and the tree's mounts go, which ends the FUSE session (H3, H4).
pub fn end_build(script: u32, work: &Path) {
    kill_subtree(script);
    reap_subtree(script);
    if let Err(e) = clear_mounts(work) {
        eprintln!("acola-agent: {e}");
    }
}

/// A mount: where, and its file system id.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    on: Vec<u8>,
    fsid: [i32; 2],
}

/// The mounts at or below `dir`, deepest first; at one path the newest first, as the union over
/// the FUSE mount (freebsd-overlay G4). `all` is oldest first, as `getfsstat` lists them.
fn mounts_below(all: &[Mount], dir: &Path) -> Vec<Mount> {
    let dir = dir.as_os_str().as_bytes();
    let mut v: Vec<Mount> = all
        .iter()
        .filter(|m| {
            m.on.strip_prefix(dir)
                .is_some_and(|rest| rest.is_empty() || rest[0] == b'/')
        })
        .rev()
        .cloned()
        .collect();
    v.sort_by_key(|m| std::cmp::Reverse(m.on.iter().filter(|&&b| b == b'/').count()));
    v
}

/// Every mount of the system (`getfsstat`).
fn mounts() -> io::Result<Vec<Mount>> {
    // SAFETY: a null buffer asks only for the count.
    let n = cvt(unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) })? as usize;
    let n = n + 16;
    // SAFETY: zeroed plain data.
    let mut buf: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; n];
    let size = (n * size_of::<libc::statfs>()) as libc::c_long;
    // SAFETY: a buffer of `size` bytes.
    let got = cvt(unsafe { libc::getfsstat(buf.as_mut_ptr(), size, libc::MNT_NOWAIT) })? as usize;
    Ok(buf[..got.min(n)]
        .iter()
        .map(|s| Mount {
            // SAFETY: f_mntonname is a NUL-terminated array of c_char.
            on: unsafe { CStr::from_ptr(s.f_mntonname.as_ptr()) }
                .to_bytes()
                .to_vec(),
            // SAFETY: fsid_t is two i32s of plain data.
            fsid: unsafe { std::mem::transmute::<libc::fsid_t, [i32; 2]>(s.f_fsid) },
        })
        .collect())
}

/// Unmounts everything at or below `dir`, deepest first: by file system id, so that no path
/// lookup waits on a FUSE mount whose server is silent or gone (design.md Context); forced where
/// a plain unmount fails.
fn unmount_below(dir: &Path) -> io::Result<()> {
    unmount_each(&mounts_below(&mounts()?, dir), |m, flags| {
        let id = CString::new(format!("FSID:{}:{}", m.fsid[0], m.fsid[1])).unwrap();
        // SAFETY: a valid C string.
        cvt(unsafe { libc::unmount(id.as_ptr(), libc::MNT_BYFSID | flags) }).map(drop)
    })
}

/// Unmounts `list` in order, each forced where a plain unmount fails.
fn unmount_each(
    list: &[Mount],
    mut unmount: impl FnMut(&Mount, libc::c_int) -> io::Result<()>,
) -> io::Result<()> {
    for m in list {
        if unmount(m, 0).is_err() {
            unmount(m, libc::MNT_FORCE).map_err(|e| {
                let on = String::from_utf8_lossy(&m.on);
                io::Error::new(e.kind(), format!("unmounting {on}: {e}"))
            })?;
        }
    }
    Ok(())
}

pub mod samepath {
    //! The client's path (change same-path) is off on FreeBSD: without a mount namespace it would
    //! be a mount every process of the user sees (design.md H7).

    use std::io;
    use std::path::{Path, PathBuf};

    use crate::samepath::{Request, off, recorded};

    /// Why the build does not get the client's path, when the client asked for it.
    pub const NO_NAMESPACE: &str = "FreeBSD hosts have no private mount namespace";

    /// `acola agent --same-path WORK SRC REQUEST`: the build runs at `src`, with the reason
    /// reported, and said on stderr when the setting was explicit.
    pub fn helper(work: &Path, src: &Path, req: &[u8]) -> io::Result<PathBuf> {
        let req = Request::decode(req).ok_or_else(|| io::Error::other("bad same-path request"))?;
        let why = req.path.err().unwrap_or_else(|| NO_NAMESPACE.into());
        off(work, src, req.explicit, &why, recorded(work))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn m(on: &str, id: i32) -> Mount {
        Mount {
            on: on.as_bytes().to_vec(),
            fsid: [id, 0],
        }
    }

    #[test]
    fn mounts_below_go_deepest_first() {
        let all = [
            m("/", 1),
            m("/h/w/src", 2),
            m("/h/w/src/target", 3),
            m("/h/w/src2", 4),
            m("/h/w/src/a/b", 5),
            m("/h/w", 6),
            // The union over the FUSE mount: newer, so it goes first.
            m("/h/w/src", 7),
        ];
        let got: Vec<i32> = mounts_below(&all, Path::new("/h/w/src"))
            .iter()
            .map(|m| m.fsid[0])
            .collect();
        assert_eq!(got, [5, 3, 7, 2]);
        assert!(mounts_below(&all, Path::new("/x")).is_empty());
    }

    #[test]
    fn a_failed_unmount_is_forced() {
        let list = [m("/w/src/o", 2), m("/w/src", 1)];
        let mut calls = Vec::new();
        unmount_each(&list, |m, flags| {
            calls.push((m.fsid[0], flags));
            if m.fsid[0] == 2 && flags == 0 {
                Err(io::Error::from_raw_os_error(libc::EBUSY))
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(calls, [(2, 0), (2, libc::MNT_FORCE), (1, 0)]);
        let e = unmount_each(&list, |_, _| Err(io::Error::from_raw_os_error(libc::EBUSY)));
        assert!(e.unwrap_err().to_string().contains("/w/src/o"));
    }

    #[test]
    fn signals_skip_the_script_and_other_subtrees() {
        let d = |pid, subtree| Descendant { pid, subtree };
        let all = [d(10, 10), d(11, 10), d(12, 10), d(20, 20), d(21, 20)];
        assert_eq!(build_processes(&all, 10), [11, 12]);
        assert_eq!(build_processes(&all, 30), Vec::<u32>::new());
    }

    #[test]
    fn the_owner_is_the_agents_user() {
        // SAFETY: no preconditions.
        assert_eq!(owner(), unsafe { (libc::geteuid(), libc::getegid()) });
    }

    #[test]
    fn the_boot_id_is_stable() {
        let a = boot_id().unwrap();
        assert!(!a.is_empty());
        assert_eq!(boot_id().unwrap(), a);
    }

    /// A child that is a reaper's direct child, with a grandchild that left its session, all
    /// killed by the subtree kill; another subtree is left alone.
    #[test]
    fn the_subtree_kill_reaches_a_process_that_left_the_session() {
        become_reaper().unwrap();
        let spawn = |script: &str| {
            Command::new("sh")
                .args(["-c", script])
                .stdin(std::process::Stdio::null())
                .spawn()
                .unwrap()
        };
        // daemon(8) leaves its session and its parent.
        let mut build = spawn("daemon sleep 301; sleep 302; true");
        let mut other = spawn("sleep 303");
        let deadline = Instant::now() + Duration::from_secs(10);
        while build_processes(&descendants(), build.id()).len() < 2 {
            assert!(Instant::now() < deadline, "no grandchildren");
            std::thread::sleep(Duration::from_millis(20));
        }
        kill_build(&mut build);
        let _ = build.wait();
        // Reaps only the subtree's zombies: other tests wait for their own children.
        reap_subtree(build.id());
        let left = build_processes(&descendants(), build.id());
        assert!(left.is_empty(), "the subtree lives on: {left:?}");
        assert!(
            other.try_wait().unwrap().is_none(),
            "another subtree was killed"
        );
        let _ = other.kill();
        let _ = other.wait();
    }
}
