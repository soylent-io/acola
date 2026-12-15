//! macOS: `getattrlistbulk` listings, `O_NOFOLLOW_ANY` opens, `renameatx_np`.

use std::ffi::CStr;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;

use acola_proto::Kind;

use super::{
    RawEntry, Stat, c_name, cvt, entry_at, err, kind_of, ns, openat, rename_flags, reopen_dir,
    retry,
};

fn from_stat(st: &libc::stat) -> Stat {
    Stat {
        ino: st.st_ino,
        mount: st.st_dev as u32 as u64,
        kind: kind_of(u32::from(st.st_mode)),
        mode: u32::from(st.st_mode) & 0o7777,
        size: st.st_size as u64,
        mtime: ns(st.st_mtime, st.st_mtime_nsec),
        ctime: ns(st.st_ctime, st.st_ctime_nsec),
        nlink: u32::from(st.st_nlink),
        birth: Some(ns(st.st_birthtime, st.st_birthtime_nsec)),
    }
}

pub fn fstat(fd: BorrowedFd) -> io::Result<Stat> {
    let mut st = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid fd and buffer.
    cvt(unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) })?;
    // SAFETY: fstat succeeded and filled it.
    let st = unsafe { st.assume_init() };
    Ok(from_stat(&st))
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
    let st = unsafe { st.assume_init() };
    Ok(from_stat(&st))
}

/// `path` (its names joined) below `root`, following no symlink anywhere on the way. The
/// caller checks that the result is on the root's device.
pub(super) fn open_path(root: BorrowedFd, joined: &CStr, _names: &[&[u8]]) -> io::Result<OwnedFd> {
    openat(
        root,
        joined,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY,
        0,
    )
}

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
    let mut mac = 0;
    if flags & rename_flags::NOREPLACE != 0 {
        mac |= libc::RENAME_EXCL;
    }
    if flags & rename_flags::EXCHANGE != 0 {
        mac |= libc::RENAME_SWAP;
    }
    // SAFETY: valid fds and names.
    cvt(unsafe {
        libc::renameatx_np(
            old_dir.as_raw_fd(),
            old.as_ptr(),
            new_dir.as_raw_fd(),
            new.as_ptr(),
            mac,
        )
    })
    .map(drop)
}

/// Sets the permission bits of `name` in `dir` without following a symlink. As on Linux and as
/// `fchmod` does, setgid is dropped where the file's group is not one of the user's, which makes
/// macOS's `fchmodat` fail with EPERM.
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

/// The UUID of the volume holding `fd`.
pub fn volume_id(fd: BorrowedFd) -> io::Result<[u8; 16]> {
    match volume_uuid(fd) {
        Ok(id) if id != [0; 16] => Ok(id),
        // FAT, exFAT and network volumes have none.
        _ => super::fsid(fd),
    }
}

fn volume_uuid(fd: BorrowedFd) -> io::Result<[u8; 16]> {
    let mut al = attrlist();
    al.volattr = libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID;
    let mut buf = [0u8; 64];
    // SAFETY: valid fd, attrlist and buffer of the given length.
    cvt(unsafe {
        libc::fgetattrlist(
            fd.as_raw_fd(),
            (&raw mut al).cast(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            0,
        )
    })?;
    // u32 length, then the uuid_t.
    Ok(buf[4..20].try_into().unwrap())
}

/// Whether names in `dir` differ by case: false on case-insensitive APFS and HFS+.
pub fn case_sensitive(dir: BorrowedFd) -> bool {
    // SAFETY: valid fd.
    unsafe { libc::fpathconf(dir.as_raw_fd(), libc::_PC_CASE_SENSITIVE) != 0 }
}

/// Orders a file's content before later writes to the disk (`F_BARRIERFSYNC`): `fsync` does
/// not reach the disk on macOS (overlay-mode V5).
pub fn sync_file(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: valid fd; the call takes no pointer.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_BARRIERFSYNC) } == 0 {
        return Ok(());
    }
    // Not every file system has it.
    // SAFETY: as above.
    cvt(unsafe { libc::fsync(fd.as_raw_fd()) }).map(drop)
}

/// Flushes the volume holding `fd` to the disk (`F_FULLFSYNC`), before results are confirmed.
pub fn sync_volume(fd: BorrowedFd) -> io::Result<()> {
    // SAFETY: valid fd; the call takes no pointer.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_FULLFSYNC) } == 0 {
        return Ok(());
    }
    // SAFETY: as above.
    cvt(unsafe { libc::fsync(fd.as_raw_fd()) }).map(drop)
}

/// The client's data directory: `~/Library/Application Support/acola`.
pub fn data_dir(home: PathBuf) -> PathBuf {
    home.join("Library/Application Support/acola")
}

fn attrlist() -> libc::attrlist {
    libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    }
}

const ATTR_CMN_ERROR: u32 = 0x2000_0000;
const ATTR_DIR_MOUNTSTATUS: u32 = 0x0000_0004;
const COMMON: u32 = libc::ATTR_CMN_RETURNED_ATTRS
    | libc::ATTR_CMN_NAME
    | libc::ATTR_CMN_OBJTYPE
    | libc::ATTR_CMN_CRTIME
    | libc::ATTR_CMN_MODTIME
    | libc::ATTR_CMN_CHGTIME
    | libc::ATTR_CMN_ACCESSMASK
    | libc::ATTR_CMN_FILEID
    | ATTR_CMN_ERROR;
const DIR: u32 = libc::ATTR_DIR_LINKCOUNT | ATTR_DIR_MOUNTSTATUS | libc::ATTR_DIR_DATALENGTH;
const FILE: u32 = libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_DATALENGTH;

/// Lists `dir`, on device `mount`, with `getattrlistbulk`, sorted by name.
pub fn list(dir: BorrowedFd, mount: u64) -> io::Result<Vec<RawEntry>> {
    let fd = reopen_dir(dir)?;
    let mut al = attrlist();
    al.commonattr = COMMON;
    al.dirattr = DIR;
    al.fileattr = FILE;
    let mut buf = vec![0u64; 8 * 1024];
    let len = buf.len() * 8;
    let mut out = Vec::new();
    loop {
        // SAFETY: valid fd, attrlist and buffer of `len` bytes.
        let n = retry(|| {
            cvt(unsafe {
                libc::getattrlistbulk(
                    fd.as_raw_fd(),
                    (&raw mut al).cast(),
                    buf.as_mut_ptr().cast(),
                    len,
                    0,
                )
            })
        })?;
        if n == 0 {
            break;
        }
        // SAFETY: the buffer is `len` initialised bytes.
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), len) };
        let mut off = 0;
        for _ in 0..n {
            let rec_len = u32_at(bytes, off) as usize;
            if rec_len == 0 || off + rec_len > len {
                return Err(err(libc::EIO));
            }
            out.extend(parse(dir, &bytes[off..off + rec_len], mount)?);
            off += rec_len;
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes(b[off..off + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_ne_bytes(b[off..off + 8].try_into().unwrap())
}

fn time_at(b: &[u8], off: usize) -> i64 {
    ns(u64_at(b, off) as i64, u64_at(b, off + 8) as i64)
}

/// One record: attributes in bit order, each 4-byte aligned, the name's bytes after them.
fn parse(dir: BorrowedFd, rec: &[u8], mount: u64) -> io::Result<Option<RawEntry>> {
    let (common, dirs, files) = (u32_at(rec, 4), u32_at(rec, 12), u32_at(rec, 16));
    let mut p = 24;
    let mut error = 0;
    if common & ATTR_CMN_ERROR != 0 {
        error = u32_at(rec, p);
        p += 4;
    }
    if common & libc::ATTR_CMN_NAME == 0 {
        return Err(err(libc::EIO));
    }
    let name_off = p + u32_at(rec, p) as i32 as usize;
    let name_len = u32_at(rec, p + 4) as usize;
    let name = rec
        .get(name_off..name_off + name_len.saturating_sub(1))
        .ok_or_else(|| err(libc::EIO))?;
    p += 8;
    let wanted = COMMON & !ATTR_CMN_ERROR;
    if error != 0 || common & wanted != wanted {
        // Attributes the bulk call could not give: one stat for this entry.
        return entry_at(dir, name, mount);
    }
    let obj = u32_at(rec, p);
    let birth = time_at(rec, p + 4);
    let mtime = time_at(rec, p + 20);
    let ctime = time_at(rec, p + 36);
    let access = u32_at(rec, p + 52);
    let ino = u64_at(rec, p + 56);
    p += 64;
    let kind = match obj {
        2 => Kind::Dir,
        3 => Kind::BlockDevice,
        4 => Kind::CharDevice,
        5 => Kind::Symlink,
        6 => Kind::Socket,
        7 => Kind::Fifo,
        _ => Kind::File,
    };
    let (mut nlink, mut size, mut mount_point) = (1, 0, false);
    if kind == Kind::Dir {
        if dirs & libc::ATTR_DIR_LINKCOUNT != 0 {
            nlink = u32_at(rec, p);
            p += 4;
        }
        if dirs & ATTR_DIR_MOUNTSTATUS != 0 {
            mount_point = u32_at(rec, p) & libc::DIR_MNTSTATUS_MNTPOINT != 0;
            p += 4;
        }
        if dirs & libc::ATTR_DIR_DATALENGTH != 0 {
            size = u64_at(rec, p);
        }
    } else {
        if files & libc::ATTR_FILE_LINKCOUNT != 0 {
            nlink = u32_at(rec, p);
            p += 4;
        }
        if files & libc::ATTR_FILE_DATALENGTH != 0 {
            size = u64_at(rec, p);
        }
    }
    let stat = Stat {
        ino,
        mount,
        kind,
        mode: access & 0o7777,
        size,
        mtime,
        ctime,
        nlink,
        birth: Some(birth),
    };
    Ok(Some(RawEntry {
        name: name.to_vec(),
        stat,
        mount_point,
    }))
}

/// macOS errno → Linux errno; the numbers up to ERANGE (34) agree but for EAGAIN.
pub fn to_linux_errno(e: i32) -> u32 {
    let linux = match e {
        1..=10 | 12..=34 => e,
        libc::EDEADLK => 35,
        libc::EAGAIN => 11,
        libc::EINPROGRESS => 115,
        libc::EALREADY => 114,
        libc::ENOTSOCK => 88,
        libc::EMSGSIZE => 90,
        libc::ENOTSUP | libc::EOPNOTSUPP => 95,
        libc::EADDRINUSE => 98,
        libc::ECONNRESET => 104,
        libc::ENOBUFS => 105,
        libc::ENOTCONN => 107,
        libc::ETIMEDOUT => 110,
        libc::ECONNREFUSED => 111,
        libc::ELOOP => 40,
        libc::ENAMETOOLONG => 36,
        libc::ENOTEMPTY => 39,
        libc::EDQUOT => 122,
        libc::ESTALE => 116,
        libc::ENOLCK => 37,
        libc::ENOSYS => 38,
        libc::EOVERFLOW => 75,
        libc::ECANCELED => 125,
        libc::EILSEQ => 84,
        libc::ENOATTR => 61,
        _ => 5,
    };
    linux as u32
}
