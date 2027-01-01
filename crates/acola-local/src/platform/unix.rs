//! What the Unix layers share: the `*at` calls, `readdir` listings and paths as bytes.

use std::borrow::Cow;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io;
pub use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
pub use std::os::unix::fs::FileExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use acola_proto::Kind;

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
use super::from_stat;
use super::{RawEntry, Stat, err, open_path, retry, valid_name};
#[cfg(target_os = "linux")]
use super::{fstat, stat_at};

/// The errnos the crate tells apart.
pub mod errno {
    pub use libc::{
        EACCES, EAGAIN, EEXIST, EINVAL, EIO, EISDIR, ENOENT, EOPNOTSUPP, EOVERFLOW, ESTALE, EXDEV,
    };
}

/// A file name as the wire has it.
pub fn name_bytes(name: &OsStr) -> Cow<'_, [u8]> {
    name.as_bytes().into()
}

/// A file name from the wire, or a `/`-separated path.
pub fn name_os(name: &[u8]) -> Cow<'_, OsStr> {
    OsStr::from_bytes(name).into()
}

/// A path as the wire has it, `/`-separated.
pub fn path_bytes(path: &Path) -> Cow<'_, [u8]> {
    path.as_os_str().as_bytes().into()
}

/// Makes `o` create files only the user can read.
pub fn private_file(o: &mut OpenOptions) -> &mut OpenOptions {
    o.mode(0o600)
}

/// Creates `dir` and its parents; new ones are the user's alone.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// The file whose lock guards `file`, open at `path`: itself.
pub fn lock_of(_path: &Path, file: &File) -> io::Result<File> {
    file.try_clone()
}

/// Whether an open file keeps the directories above it from being renamed.
pub const HOLDS_DIRS: bool = false;

/// Makes an exclusive lock on `f` a shared one.
pub fn downgrade(f: &File) -> io::Result<()> {
    f.lock_shared()
}

/// Files have an executable bit.
pub const EXEC_BIT: bool = true;

/// The user's home directory.
pub fn home_dir() -> io::Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))
}

/// Sets an open file's permission bits.
pub fn set_file_mode(f: &File, mode: u32) -> io::Result<()> {
    f.set_permissions(Permissions::from_mode(mode))
}

pub(super) fn cstring(b: &[u8]) -> io::Result<CString> {
    CString::new(b).map_err(|_| err(libc::EINVAL))
}

/// `name` as a C string, refusing anything but a single component.
pub(super) fn c_name(name: &[u8]) -> io::Result<CString> {
    if !valid_name(name) {
        return Err(err(libc::EINVAL));
    }
    cstring(name)
}

/// A system call's result: -1 is the error in `errno`.
pub(super) fn cvt<T: Copy + PartialEq + From<i8>>(ret: T) -> io::Result<T> {
    if ret == T::from(-1) {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// The kind in `st_mode`; the format bits are the same on macOS and Linux.
pub(super) fn kind_of(mode: u32) -> Kind {
    match mode & 0o170000 {
        0o040000 => Kind::Dir,
        0o120000 => Kind::Symlink,
        0o010000 => Kind::Fifo,
        0o140000 => Kind::Socket,
        0o020000 => Kind::CharDevice,
        0o060000 => Kind::BlockDevice,
        _ => Kind::File,
    }
}

pub(super) fn ns(sec: i64, nsec: i64) -> i64 {
    sec.saturating_mul(1_000_000_000).saturating_add(nsec)
}

pub(super) fn openat(
    dir: BorrowedFd,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> io::Result<OwnedFd> {
    let flags = flags | libc::O_CLOEXEC;
    // SAFETY: valid fd and NUL-terminated name.
    let fd = retry(|| cvt(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, mode) }))?;
    // SAFETY: `fd` was just returned by openat.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// The directory open again, at its first entry.
pub(super) fn reopen_dir(dir: BorrowedFd) -> io::Result<OwnedFd> {
    openat(dir, c".", libc::O_RDONLY | libc::O_DIRECTORY, 0)
}

/// Opens a directory by path, following links: only for the tree root.
pub fn open_root(path: &Path) -> io::Result<OwnedFd> {
    let p = cstring(path.as_os_str().as_bytes())?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: NUL-terminated path.
    let fd = retry(|| cvt(unsafe { libc::open(p.as_ptr(), flags) }))?;
    // SAFETY: `fd` was just returned by open.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Opens the directory at `path` below `root`, one valid name per component, following no
/// symlink and crossing no mount: the result is on `mount`, the root's. Returns its attributes.
pub fn open_beneath(root: BorrowedFd, mount: u64, path: &[&[u8]]) -> io::Result<(OwnedFd, Stat)> {
    if path.iter().any(|n| !valid_name(n)) {
        return Err(err(libc::EINVAL));
    }
    let fd = if path.is_empty() {
        reopen_dir(root)?
    } else {
        open_path(root, &cstring(&path.join(&b'/'))?, path)?
    };
    let stat = fstat(fd.as_fd())?;
    if stat.mount != mount {
        return Err(err(libc::EXDEV));
    }
    Ok((fd, stat))
}

/// Opens `name` in `dir` for reading, refusing a symlink; never blocks on a FIFO or device.
pub fn open_read_at(dir: BorrowedFd, name: &[u8]) -> io::Result<File> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
    Ok(File::from(openat(dir, &c_name(name)?, flags, 0)?))
}

/// Opens `name` in `dir` for writing, refusing a symlink.
pub fn open_write_at(dir: BorrowedFd, name: &[u8]) -> io::Result<File> {
    let flags = libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY;
    Ok(File::from(openat(dir, &c_name(name)?, flags, 0)?))
}

/// Creates `name` in `dir`, failing if it exists.
pub fn create_excl_at(dir: BorrowedFd, name: &[u8], mode: u32) -> io::Result<File> {
    let flags = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
    Ok(File::from(openat(
        dir,
        &c_name(name)?,
        flags,
        mode as libc::c_uint,
    )?))
}

/// The target of the symlink `name` in `dir`.
pub fn read_link_at(dir: BorrowedFd, name: &[u8]) -> io::Result<Vec<u8>> {
    let name = c_name(name)?;
    let mut buf = vec![0u8; 256];
    loop {
        // SAFETY: valid fd, name and buffer of the given length.
        let n = cvt(unsafe {
            libc::readlinkat(
                dir.as_raw_fd(),
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        })? as usize;
        if n < buf.len() {
            buf.truncate(n);
            return Ok(buf);
        }
        buf.resize(buf.len() * 2, 0);
    }
}

pub fn mkdir_at(dir: BorrowedFd, name: &[u8], mode: u32) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: valid fd and name.
    cvt(unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), mode as libc::mode_t) }).map(drop)
}

pub fn symlink_at(target: &[u8], dir: BorrowedFd, name: &[u8]) -> io::Result<()> {
    let (name, target) = (c_name(name)?, cstring(target)?);
    // SAFETY: valid fd and NUL-terminated strings.
    cvt(unsafe { libc::symlinkat(target.as_ptr(), dir.as_raw_fd(), name.as_ptr()) }).map(drop)
}

/// A hard link `new` to `old`; a symlink is linked itself, not followed.
pub fn link_at(old_dir: BorrowedFd, old: &[u8], new_dir: BorrowedFd, new: &[u8]) -> io::Result<()> {
    let (old, new) = (c_name(old)?, c_name(new)?);
    // SAFETY: valid fds and names; flags 0 does not follow symlinks.
    cvt(unsafe {
        libc::linkat(
            old_dir.as_raw_fd(),
            old.as_ptr(),
            new_dir.as_raw_fd(),
            new.as_ptr(),
            0,
        )
    })
    .map(drop)
}

/// Removes `name` from `dir`: a directory with `dir_flag`, else any other object.
pub fn unlink_at(dir: BorrowedFd, name: &[u8], dir_flag: bool) -> io::Result<()> {
    let name = c_name(name)?;
    let flags = if dir_flag { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: valid fd and name.
    cvt(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) }).map(drop)
}

/// Sets access and modification times without following a symlink; None leaves a time as it is.
pub fn set_times_at(
    dir: BorrowedFd,
    name: &[u8],
    atime: Option<i64>,
    mtime: Option<i64>,
) -> io::Result<()> {
    let name = c_name(name)?;
    let ts = [timespec(atime), timespec(mtime)];
    // SAFETY: valid fd, name and two timespecs.
    cvt(unsafe {
        libc::utimensat(
            dir.as_raw_fd(),
            name.as_ptr(),
            ts.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })
    .map(drop)
}

fn timespec(t: Option<i64>) -> libc::timespec {
    match t {
        Some(t) => libc::timespec {
            tv_sec: t.div_euclid(1_000_000_000) as _,
            tv_nsec: t.rem_euclid(1_000_000_000) as _,
        },
        None => libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT as _,
        },
    }
}

/// `name` in `dir` as a listing shows it, or None if it is gone. `mount` is the directory's.
pub fn entry_at(dir: BorrowedFd, name: &[u8], mount: u64) -> io::Result<Option<RawEntry>> {
    match stat_at(dir, name) {
        Ok(stat) => Ok(Some(RawEntry {
            name: name.to_vec(),
            mount_point: stat.mount != mount,
            stat,
        })),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Lists `dir` through readdir and one stat per entry, sorted by name: the portable path, and the
/// reference the bulk listings are tested against. `mount` is the directory's.
pub fn list_portable(dir: BorrowedFd, mount: u64) -> io::Result<Vec<RawEntry>> {
    let fd = reopen_dir(dir)?.into_raw_fd();
    // SAFETY: `fd` is a directory descriptor that fdopendir takes over.
    let d = unsafe { libc::fdopendir(fd) };
    if d.is_null() {
        let e = io::Error::last_os_error();
        // SAFETY: fdopendir failed, so `fd` is still ours.
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
        return Err(e);
    }
    let mut out = Vec::new();
    let result = loop {
        // SAFETY: `d` is an open DIR; readdir's entry lives until the next call.
        let ent = unsafe { libc::readdir(d) };
        if ent.is_null() {
            break Ok(());
        }
        // SAFETY: d_name is NUL-terminated.
        let name = unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) }.to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        match entry_at(dir, name, mount) {
            Ok(e) => out.extend(e),
            Err(e) => break Err(e),
        }
    };
    // SAFETY: `d` is open and closed once.
    unsafe { libc::closedir(d) };
    result?;
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// `f_fsid` of the volume holding `fd`, or its mount where that is zero.
pub(super) fn fsid(fd: BorrowedFd) -> io::Result<[u8; 16]> {
    let mut st = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: valid fd and buffer.
    cvt(unsafe { libc::fstatfs(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: fstatfs succeeded; fsid_t is 8 bytes of plain data.
    let fsid: [u8; 8] = unsafe { std::mem::transmute(st.assume_init().f_fsid) };
    let mut id = [0u8; 16];
    if fsid != [0; 8] {
        id[..8].copy_from_slice(&fsid);
    } else {
        id[8..].copy_from_slice(&fstat(fd)?.mount.to_ne_bytes());
    }
    Ok(id)
}

/// Reads random bytes from the system.
pub fn random_bytes(buf: &mut [u8]) -> io::Result<()> {
    use std::io::Read;
    File::open("/dev/urandom")?.read_exact(buf)
}

/// One name at a time; the caller checks that the result is on the root's mount.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub(crate) fn open_beneath_walk(root: BorrowedFd, names: &[&[u8]]) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let mut fd = reopen_dir(root)?;
    for name in names {
        fd = openat(fd.as_fd(), &c_name(name)?, flags, 0)?;
    }
    Ok(fd)
}

/// The file system id of the volume holding `fd` (on Linux derived from its UUID on ext4, XFS
/// and Btrfs), or its device where the file system gives none.
#[cfg(not(target_os = "macos"))]
pub fn volume_id(fd: BorrowedFd) -> io::Result<[u8; 16]> {
    fsid(fd)
}

/// Whether names in `dir` differ by case. Linux and FreeBSD file systems are taken to be
/// case-sensitive.
#[cfg(not(target_os = "macos"))]
pub fn case_sensitive(_dir: BorrowedFd) -> bool {
    true
}

/// Writes a file's content to the disk (overlay-mode V5).
#[cfg(not(target_os = "macos"))]
pub fn sync_file(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: valid fd.
    cvt(unsafe { libc::fdatasync(fd.as_raw_fd()) }).map(drop)
}

/// The client's data directory: `$XDG_DATA_HOME/acola`, or `~/.local/share/acola`.
#[cfg(not(target_os = "macos"))]
pub fn data_dir(home: std::path::PathBuf) -> std::path::PathBuf {
    match std::env::var_os("XDG_DATA_HOME").filter(|d| std::path::Path::new(d).is_absolute()) {
        Some(d) => std::path::PathBuf::from(d).join("acola"),
        None => home.join(".local/share/acola"),
    }
}

#[cfg(any(target_os = "macos", target_os = "freebsd"))]
pub fn fstat(fd: BorrowedFd) -> io::Result<Stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid fd and buffer.
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: fstat succeeded and filled it.
    let st = unsafe { st.assume_init() };
    Ok(from_stat(&st))
}

/// Attributes of `name` in `dir`, without following a symlink.
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
pub fn stat_at(dir: BorrowedFd, name: &[u8]) -> io::Result<Stat> {
    let name = c_name(name)?;
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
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
    let st = unsafe { st.assume_init() };
    Ok(from_stat(&st))
}

/// Sets the permission bits of `name` in `dir` without following a symlink. As on Linux and as
/// `fchmod` does, setgid is dropped where the file's group is not one of the user's, which makes
/// macOS's `fchmodat` fail with EPERM.
#[cfg(any(target_os = "macos", target_os = "freebsd"))]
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

/// The Linux errno for an error of this platform, for the wire (acola-proto: errno is Linux's).
pub fn linux_errno(e: &io::Error) -> u32 {
    acola_proto::errno::to_wire(e.raw_os_error().unwrap_or(libc::EIO))
}
