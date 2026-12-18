//! FreeBSD: portable calls, so that `acola` builds for a FreeBSD build host's agent; a FreeBSD
//! client is not a goal (change freebsd-host).

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};

use super::{RawEntry, Stat, c_name, cvt, err, kind_of, list_portable, ns, rename_flags};

pub(super) fn from_stat(st: &libc::stat) -> Stat {
    Stat {
        ino: st.st_ino,
        mount: st.st_dev,
        kind: kind_of(u32::from(st.st_mode)),
        mode: u32::from(st.st_mode) & 0o7777,
        size: st.st_size as u64,
        mtime: ns(st.st_mtime, st.st_mtime_nsec),
        ctime: ns(st.st_ctime, st.st_ctime_nsec),
        nlink: st.st_nlink as u32,
        birth: Some(ns(st.st_birthtime, st.st_birthtime_nsec)),
    }
}

/// `names` below `root`, one at a time, following no symlink; the caller checks that the result
/// is on the root's device.
pub(super) fn open_path(root: BorrowedFd, _joined: &CStr, names: &[&[u8]]) -> io::Result<OwnedFd> {
    super::open_beneath_walk(root, names)
}

/// FreeBSD's `renameat2` (15.0 and later), whose flags are Linux's.
const SYS_RENAMEAT2: libc::c_int = 602;

/// `renameat`, or `renameat2` with flags: the raw call, as older libcs lack its wrapper.
pub fn rename_at(
    old_dir: BorrowedFd,
    old: &[u8],
    new_dir: BorrowedFd,
    new: &[u8],
    flags: u32,
) -> io::Result<()> {
    if rename_flags::unknown(flags) != 0 {
        return Err(err(libc::EINVAL));
    }
    let (old, new) = (c_name(old)?, c_name(new)?);
    let (o, n) = (old_dir.as_raw_fd(), new_dir.as_raw_fd());
    // SAFETY: valid fds and names.
    cvt(unsafe {
        if flags == 0 {
            libc::renameat(o, old.as_ptr(), n, new.as_ptr())
        } else {
            libc::syscall(SYS_RENAMEAT2, o, old.as_ptr(), n, new.as_ptr(), flags)
        }
    })
    .map(drop)
}

/// Writes `fd`, a directory, to the disk; FreeBSD has no `syncfs`.
pub fn sync_volume(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: valid fd.
    cvt(unsafe { libc::fsync(fd.as_raw_fd()) }).map(drop)
}

/// Lists `dir` with `readdir` and one `fstatat` per entry, sorted by name.
pub fn list(dir: BorrowedFd, mount: u64) -> io::Result<Vec<RawEntry>> {
    list_portable(dir, mount)
}
