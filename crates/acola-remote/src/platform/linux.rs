//! Linux: the build in user, mount and PID namespaces (`unshare`), the FUSE mount made inside
//! them and its descriptor handed to the agent outside, every process ended with the namespace.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use super::{Launch, RUN_DIR, SRC_DIR};

pub mod samepath;

/// The namespace script: the prototype's, with acola's mount in place of sshfs.
const SCRIPT: &str = include_str!("ns.sh");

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

/// `mount(2)`; the error names the target.
pub(crate) fn mount(
    src: Option<&Path>,
    target: &Path,
    fstype: Option<&CStr>,
    flags: libc::c_ulong,
    data: Option<&CStr>,
) -> io::Result<()> {
    let src = src.map(c).transpose()?;
    let target = c(target)?;
    let ptr = |s: &Option<CString>| s.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
    // SAFETY: valid C strings or null; the kernel copies them.
    cvt(unsafe {
        libc::mount(
            ptr(&src),
            target.as_ptr(),
            fstype.map_or(std::ptr::null(), |s| s.as_ptr()),
            flags,
            data.map_or(std::ptr::null(), |s| s.as_ptr().cast()),
        )
    })
    .map(drop)
    .map_err(|e| {
        let at = target.to_string_lossy();
        io::Error::new(e.kind(), format!("mount on {at}: {e}"))
    })
}

/// A started build: the `unshare` process, whose process group holds the build, the FUSE
/// descriptor mounted inside its namespace, and the socket that says which mode it mounted.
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

/// Starts the build in its namespaces. Its stdout and stderr are piped; the FUSE descriptor
/// comes back once the namespace has mounted it.
pub fn launch(l: &Launch) -> io::Result<Build> {
    // The upper and state directories are made by the session's start (overlay-mode V12).
    for d in [SRC_DIR, RUN_DIR] {
        fs::create_dir_all(l.work.join(d))?;
    }
    let mut pair = [0; 2];
    // SAFETY: a valid array for two descriptors.
    cvt(unsafe {
        libc::socketpair(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
            pair.as_mut_ptr(),
        )
    })?;
    // SAFETY: socketpair returned two new descriptors.
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(pair[0]), OwnedFd::from_raw_fd(pair[1])) };
    let their_fd = theirs.as_raw_fd();
    let mut cmd = Command::new("unshare");
    cmd.args([
        "--user",
        "--map-root-user",
        "--mount",
        "--propagation",
        "private",
        "--pid",
        "--fork",
        "--kill-child",
        "--mount-proc",
        "sh",
        "-c",
        SCRIPT,
        "acola-ns",
    ])
    .arg(&l.agent)
    .arg(&l.work)
    .arg(if l.overlay { "overlay" } else { "plain" })
    .arg(OsStr::from_bytes(&l.same_path.encode()))
    .arg(&l.cwd)
    .args(&l.argv)
    .envs(l.env.iter().map(|(k, v)| (k, v)))
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .process_group(0);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            // The build dies with the agent, even when the agent is killed.
            cvt(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))?;
            if their_fd == 3 {
                cvt(libc::fcntl(3, libc::F_SETFD, 0))?;
            } else {
                cvt(libc::dup2(their_fd, 3))?;
            }
            Ok(())
        });
    }
    with_umask(&mut cmd, l.umask);
    let mut child = cmd
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("starting unshare: {e}")))?;
    drop(theirs);
    let set = |opt, secs| {
        let tv = libc::timeval {
            tv_sec: secs,
            tv_usec: 0,
        };
        // SAFETY: a valid option value of the right size.
        cvt(unsafe {
            libc::setsockopt(
                ours.as_raw_fd(),
                libc::SOL_SOCKET,
                opt,
                (&tv as *const libc::timeval).cast(),
                size_of::<libc::timeval>() as u32,
            )
        })
    };
    set(libc::SO_RCVTIMEO, 60)?;
    let fuse = match recv_fds(ours.as_raw_fd()) {
        Ok((None, _)) => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the namespace ended before it mounted",
        )),
        Ok((Some(_), mut fds)) if fds.len() == 1 => Ok(fds.pop().unwrap()),
        Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "no descriptor")),
        Err(e) => Err(e),
    };
    match fuse {
        Ok(fuse) => Ok(Build {
            child,
            fuse,
            mode: UnixStream::from(ours),
        }),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(io::Error::new(e.kind(), format!("mounting the tree: {e}")))
        }
    }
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

/// `acola agent --mount SRC`, inside the namespace: mounts FUSE on `src` and sends the
/// descriptor over fd 3.
pub fn mount_helper(src: &Path) -> io::Result<()> {
    let dev = File::options().read(true).write(true).open("/dev/fuse")?;
    let fd = dev.as_raw_fd();
    let opts = CString::new(format!(
        "fd={fd},rootmode=40000,user_id=0,group_id=0,max_read=1048576"
    ))
    .unwrap();
    mount(
        Some(Path::new("acola")),
        src,
        Some(c"fuse.acola"),
        libc::MS_NOSUID | libc::MS_NODEV,
        Some(&opts),
    )?;
    send_fds(3, 0, &[fd])
}

/// `acola agent --exec CMD...`, inside the namespace: runs the build with every signal at its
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
        if libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL) != 1 {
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
            match cvt(libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) as libc::c_int) {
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
    Ok(((n == 1).then_some(b[0]), fds))
}

/// Sends `sig` to the build's processes: the process group of `unshare` (`pgid`), but not
/// `unshare` itself, which would end the namespace at once.
pub fn signal_build(pgid: u32, sig: i32) {
    for pid in group_members(pgid) {
        if pid != pgid {
            // SAFETY: kill has no memory preconditions.
            unsafe { libc::kill(pid as i32, sig) };
        }
    }
}

/// Ends every process of the build: killing `unshare` kills the namespace's init, and with it
/// the namespace.
pub fn kill_build(child: &mut Child) {
    let _ = child.kill();
}

fn group_members(pgid: u32) -> Vec<u32> {
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| stat_pgrp(&s))
                == Some(pgid)
        })
        .collect()
}

/// The process group in a `/proc/PID/stat` line; the name may hold spaces and parentheses.
fn stat_pgrp(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(") ")? + 2..];
    rest.split(' ').nth(2)?.parse().ok()
}

/// Free bytes for staging.
pub fn free_space(dir: &Path) -> u64 {
    let Ok(path) = c(dir) else {
        return 0;
    };
    // SAFETY: zeroed plain data and a valid path.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
        return 0;
    }
    st.f_bavail * st.f_frsize
}

/// How long the build may run on after a signal before it is killed (D21).
pub const KILL_AFTER: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_group_from_stat() {
        let line = "4242 (make (x) y) S 1 4240 4240 0 -1 4194560 100";
        assert_eq!(stat_pgrp(line), Some(4240));
    }

    fn umask_of(umask: Option<u32>) -> String {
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
        let own = Command::new("sh").args(["-c", "umask"]).output().unwrap();
        assert_eq!(umask_of(None).as_bytes(), own.stdout);
    }
}
