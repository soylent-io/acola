//! Linux: the build in user, mount and PID namespaces (`unshare`), the FUSE mount made inside
//! them and its descriptor handed to the agent outside, every process ended with the namespace.

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};

use super::{
    Build, Launch, RUN_DIR, SRC_DIR, as_fd3, c, cvt, mode_pair, recv_fds, script_args, send_fds,
};

/// The owner the FUSE file system reports: uid and gid 0, the build's user in its namespace.
pub fn owner() -> (u32, u32) {
    (0, 0)
}

/// Each build mounts in its own mount namespace, so builds of one tree may share it (overlay-mode
/// V8).
pub const PRIVATE_MOUNTS: bool = true;

/// The overlay mode does not run on unionfs here (freebsd-overlay G5, G7).
pub const UNIONFS: bool = false;

/// Linux runs the overlay mode unless `.acola` turns it off (overlay-mode V1).
pub const OVERLAY_BY_DEFAULT: bool = true;

/// Whether the kernel keeps output directories on the host's disk (fuse-outputs O1): bind mounts in
/// the namespace.
pub const KERNEL_OUTPUTS: bool = true;

/// Whether the agent's file system serves the overlay mode's union: here the kernel mounts it,
/// overlayfs (overlay-mode V1).
pub const AGENT_UNION: bool = false;

pub mod samepath;

/// The namespace script: the prototype's, with acola's mount in place of sshfs.
const SCRIPT: &str = include_str!("ns.sh");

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

/// Starts the build in its namespaces. Its stdout and stderr are piped; the FUSE descriptor
/// comes back once the namespace has mounted it.
pub fn launch(l: &Launch) -> io::Result<Build> {
    // The upper and state directories are made by the session's start (overlay-mode V12).
    for d in [SRC_DIR, RUN_DIR] {
        fs::create_dir_all(l.work.join(d))?;
    }
    let (ours, theirs) = mode_pair()?;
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
    ]);
    script_args(&mut cmd, l);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            // The build dies with the agent, even when the agent is killed.
            cvt(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))?;
            as_fd3(their_fd)
        });
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("starting unshare: {e}")))?;
    drop(theirs);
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

/// Starts a build in the tree's checkout of a commit (change git-source G4): the namespaces of
/// [`launch`] without a mount. Its stdout and stderr are piped.
pub fn launch_checkout(l: &Launch) -> io::Result<Child> {
    fs::create_dir_all(l.work.join(RUN_DIR))?;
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
    ]);
    script_args(&mut cmd, l);
    // SAFETY: prctl is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| cvt(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL)).map(drop));
    }
    cmd.spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("starting unshare: {e}")))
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

/// After the build's `unshare` has exited: nothing left, as the namespace ended with it.
pub fn end_build(_script: u32, _work: &Path) {}

/// This boot's id, which changes at every boot.
pub fn boot_id() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_group_from_stat() {
        let line = "4242 (make (x) y) S 1 4240 4240 0 -1 4194560 100";
        assert_eq!(stat_pgrp(line), Some(4240));
    }
}
