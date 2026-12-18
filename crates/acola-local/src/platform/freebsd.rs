//! FreeBSD: portable calls, so that `acola` builds for a FreeBSD build host's agent; a FreeBSD
//! client is not a goal (change freebsd-host).

use std::ffi::CStr;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;

use super::{
    RawEntry, Stat, c_name, cvt, err, kind_of, list_portable, ns, openat, rename_flags, reopen_dir,
};

fn from_stat(st: &libc::stat) -> Stat {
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

pub fn fstat(fd: BorrowedFd) -> io::Result<Stat> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid fd and buffer.
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: fstat succeeded and filled it.
    Ok(from_stat(&unsafe { st.assume_init() }))
}

/// Attributes of `name` in `dir`, without following a symlink.
pub fn stat_at(dir: BorrowedFd, name: &[u8]) -> io::Result<Stat> {
    let name = c_name(name)?;
    let mut st = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid fd, name and buffer.
    cvt(unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    // SAFETY: fstatat succeeded and filled it.
    Ok(from_stat(&unsafe { st.assume_init() }))
}

/// `names` below `root`, one at a time, following no symlink; the caller checks that the result
/// is on the root's device.
pub(super) fn open_path(root: BorrowedFd, _joined: &CStr, names: &[&[u8]]) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let mut fd = reopen_dir(root)?;
    for name in names {
        fd = openat(fd.as_fd(), &c_name(name)?, flags, 0)?;
    }
    Ok(fd)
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

/// Sets the permission bits of `name` in `dir` without following a symlink; setgid is dropped
/// where the file's group is not one of the user's, as on Linux.
pub fn set_mode_at(dir: BorrowedFd, name: &[u8], mode: u32) -> io::Result<()> {
    let name = c_name(name)?;
    let chmod = |mode: u32| {
        // SAFETY: valid fd and name.
        cvt(unsafe {
            libc::fchmodat(
                dir.as_raw_fd(),
                name.as_ptr(),
                (mode & 0o7777) as libc::mode_t,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })
        .map(drop)
    };
    let setgid = libc::S_ISGID as u32;
    match chmod(mode) {
        Err(e) if e.raw_os_error() == Some(libc::EPERM) && mode & setgid != 0 => {
            chmod(mode & !setgid)
        }
        r => r,
    }
}

/// The file system id of the volume holding `fd`.
pub fn volume_id(fd: BorrowedFd) -> io::Result<[u8; 16]> {
    super::fsid(fd)
}

/// FreeBSD's file systems are case-sensitive.
pub fn case_sensitive(_dir: BorrowedFd) -> bool {
    true
}

/// Writes a file's content to the disk.
pub fn sync_file(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: valid fd.
    cvt(unsafe { libc::fdatasync(fd.as_raw_fd()) }).map(drop)
}

/// Writes `fd`, a directory, to the disk; FreeBSD has no `syncfs`.
pub fn sync_volume(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: valid fd.
    cvt(unsafe { libc::fsync(fd.as_raw_fd()) }).map(drop)
}

/// The client's data directory: `$XDG_DATA_HOME/acola`, or `~/.local/share/acola`.
pub fn data_dir(home: PathBuf) -> PathBuf {
    match std::env::var_os("XDG_DATA_HOME").filter(|d| std::path::Path::new(d).is_absolute()) {
        Some(d) => PathBuf::from(d).join("acola"),
        None => home.join(".local/share/acola"),
    }
}

/// Lists `dir` with `readdir` and one `fstatat` per entry, sorted by name.
pub fn list(dir: BorrowedFd, mount: u64) -> io::Result<Vec<RawEntry>> {
    list_portable(dir, mount)
}

/// The wire's errno is Linux's.
pub fn to_linux_errno(e: i32) -> u32 {
    acola_proto::errno::to_wire(e)
}
