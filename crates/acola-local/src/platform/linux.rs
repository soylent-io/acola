//! Linux: `getdents64` + `statx` listings, `openat2` with `RESOLVE_BENEATH`, `renameat2`.

use std::ffi::CStr;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use acola_proto::Kind;

use super::{RawEntry, Stat, c_name, cvt, entry_at, err, kind_of, ns, openat, reopen_dir, retry};

const MASK: u32 = libc::STATX_BASIC_STATS | libc::STATX_BTIME | libc::STATX_MNT_ID;

fn statx(dir: BorrowedFd, name: &CStr, flags: libc::c_int) -> io::Result<Stat> {
    let mut st = MaybeUninit::<libc::statx>::uninit();
    let flags =
        flags | libc::AT_SYMLINK_NOFOLLOW | libc::AT_NO_AUTOMOUNT | libc::AT_STATX_SYNC_AS_STAT;
    // SAFETY: valid fd, NUL-terminated name and buffer.
    cvt(unsafe { libc::statx(dir.as_raw_fd(), name.as_ptr(), flags, MASK, st.as_mut_ptr()) })?;
    // SAFETY: statx succeeded and filled it.
    let st = unsafe { st.assume_init() };
    // The mount id (5.8+) also tells a bind mount from its source; older kernels give the device.
    let mount = if st.stx_mask & libc::STATX_MNT_ID != 0 {
        st.stx_mnt_id
    } else {
        (u64::from(st.stx_dev_major) << 32) | u64::from(st.stx_dev_minor)
    };
    let t = |t: &libc::statx_timestamp| ns(t.tv_sec, i64::from(t.tv_nsec));
    Ok(Stat {
        ino: st.stx_ino,
        mount,
        kind: kind_of(u32::from(st.stx_mode)),
        mode: u32::from(st.stx_mode) & 0o7777,
        size: st.stx_size,
        mtime: t(&st.stx_mtime),
        ctime: t(&st.stx_ctime),
        nlink: st.stx_nlink,
        birth: (st.stx_mask & libc::STATX_BTIME != 0).then(|| t(&st.stx_btime)),
    })
}

pub fn fstat(fd: BorrowedFd) -> io::Result<Stat> {
    statx(fd, c"", libc::AT_EMPTY_PATH)
}

/// Attributes of `name` in `dir`, without following a symlink.
pub fn stat_at(dir: BorrowedFd, name: &[u8]) -> io::Result<Stat> {
    statx(dir, &c_name(name)?, 0)
}

static NO_OPENAT2: AtomicBool = AtomicBool::new(false);

/// `path` (its names joined) below `root` without symlinks or mounts: `openat2`, or one name at
/// a time before Linux 5.6.
pub(super) fn open_path(root: BorrowedFd, joined: &CStr, names: &[&[u8]]) -> io::Result<OwnedFd> {
    if !NO_OPENAT2.load(Ordering::Relaxed) {
        match openat2(root, joined) {
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSYS | libc::EPERM)) => {
                NO_OPENAT2.store(true, Ordering::Relaxed);
            }
            r => return r,
        }
    }
    open_beneath_walk(root, names)
}

/// One name at a time; the caller checks that the result is on the root's mount.
pub(crate) fn open_beneath_walk(root: BorrowedFd, names: &[&[u8]]) -> io::Result<OwnedFd> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let mut fd = reopen_dir(root)?;
    for name in names {
        fd = openat(fd.as_fd(), &c_name(name)?, flags, 0)?;
    }
    Ok(fd)
}

fn openat2(root: BorrowedFd, path: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: open_how is plain data; zero is valid for every field.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_BENEATH
        | libc::RESOLVE_NO_SYMLINKS
        | libc::RESOLVE_NO_MAGICLINKS
        | libc::RESOLVE_NO_XDEV;
    let size = std::mem::size_of::<libc::open_how>();
    // SAFETY: valid fd, path and open_how of the size passed.
    let fd = retry(|| {
        cvt(unsafe {
            libc::syscall(
                libc::SYS_openat2,
                root.as_raw_fd(),
                path.as_ptr(),
                &raw const how,
                size,
            )
        })
    })?;
    // SAFETY: a new descriptor from openat2.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

pub fn rename_at(
    old_dir: BorrowedFd,
    old: &[u8],
    new_dir: BorrowedFd,
    new: &[u8],
    flags: u32,
) -> io::Result<()> {
    let (old, new) = (c_name(old)?, c_name(new)?);
    // The raw call: Rust's bundled musl has no renameat2 wrapper.
    // SAFETY: valid fds and names.
    cvt(unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            old_dir.as_raw_fd(),
            old.as_ptr(),
            new_dir.as_raw_fd(),
            new.as_ptr(),
            flags,
        )
    })
    .map(drop)
}

/// Sets the permission bits of `name` in `dir`; a symlink has none to set.
pub fn set_mode_at(dir: BorrowedFd, name: &[u8], mode: u32) -> io::Result<()> {
    if stat_at(dir, name)?.kind == Kind::Symlink {
        return Ok(());
    }
    let name = c_name(name)?;
    // SAFETY: valid fd and name; the name was checked not to be a symlink just above.
    cvt(unsafe {
        libc::fchmodat(
            dir.as_raw_fd(),
            name.as_ptr(),
            (mode & 0o7777) as libc::mode_t,
            0,
        )
    })
    .map(drop)
}

/// The file system id of the volume holding `fd` (derived from its UUID on ext4, XFS and Btrfs),
/// or its device where the file system gives none.
pub fn volume_id(fd: BorrowedFd) -> io::Result<[u8; 16]> {
    super::fsid(fd)
}

/// Whether names in `dir` differ by case. Linux file systems are taken to be case-sensitive.
pub fn case_sensitive(_dir: BorrowedFd) -> bool {
    true
}

/// Writes a file's content to the disk (overlay-mode V5).
pub fn sync_file(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: valid fd.
    cvt(unsafe { libc::fdatasync(fd.as_raw_fd()) }).map(drop)
}

/// Writes the file system holding `fd` to the disk, names included, before results are
/// confirmed.
pub fn sync_volume(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: valid fd.
    cvt(unsafe { libc::syncfs(fd.as_raw_fd()) }).map(drop)
}

/// The client's data directory: `$XDG_DATA_HOME/acola`, or `~/.local/share/acola`.
pub fn data_dir(home: PathBuf) -> PathBuf {
    match std::env::var_os("XDG_DATA_HOME").filter(|d| std::path::Path::new(d).is_absolute()) {
        Some(d) => PathBuf::from(d).join("acola"),
        None => home.join(".local/share/acola"),
    }
}

/// Lists `dir`, on mount `mount`, with `getdents64` and one `statx` per entry, sorted by name.
pub fn list(dir: BorrowedFd, mount: u64) -> io::Result<Vec<RawEntry>> {
    let fd = reopen_dir(dir)?;
    let mut buf = vec![0u64; 4096];
    let mut out = Vec::new();
    loop {
        // SAFETY: valid fd and buffer of the given length.
        let n = retry(|| {
            cvt(unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    fd.as_raw_fd(),
                    buf.as_mut_ptr(),
                    buf.len() * 8,
                )
            })
        })? as usize;
        if n == 0 {
            break;
        }
        // SAFETY: getdents64 filled `n` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        let mut off = 0;
        while off < n {
            // struct linux_dirent64: u64 ino, i64 off, u16 reclen, u8 type, NUL-terminated name.
            let reclen = u16::from_ne_bytes([bytes[off + 16], bytes[off + 17]]) as usize;
            let name = CStr::from_bytes_until_nul(&bytes[off + 19..off + reclen])
                .map_err(|_| err(libc::EIO))?
                .to_bytes();
            off += reclen;
            if name != b"." && name != b".." {
                out.extend(entry_at(dir, name, mount)?);
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The wire's errno is Linux's.
pub fn to_linux_errno(e: i32) -> u32 {
    e as u32
}
