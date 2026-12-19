//! Extended attributes of the upper layer where the agent serves the union (change
//! macos-overlay U2): a whiteout is an empty regular file with [`WHITEOUT`], an opaque directory
//! has [`OPAQUE`] = `y`.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::Path;

pub const WHITEOUT: &CStr = c"user.overlay.whiteout";
pub const OPAQUE: &CStr = c"user.overlay.opaque";

#[cfg(target_os = "linux")]
const NO_ATTR: i32 = libc::ENODATA;
#[cfg(target_os = "macos")]
const NO_ATTR: i32 = libc::ENOATTR;

fn value(n: isize, buf: &[u8]) -> io::Result<Option<Vec<u8>>> {
    if n >= 0 {
        return Ok(Some(buf[..n as usize].to_vec()));
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(NO_ATTR) => Ok(None),
        _ => Err(e),
    }
}

/// The attribute `name` of the open file `fd`, up to 64 bytes.
pub fn get(fd: BorrowedFd, name: &CStr) -> io::Result<Option<Vec<u8>>> {
    let mut buf = [0u8; 64];
    let (p, len) = (buf.as_mut_ptr().cast(), buf.len());
    // SAFETY: a valid descriptor, a C string and a buffer of the length given.
    #[cfg(target_os = "linux")]
    let n = unsafe { libc::fgetxattr(fd.as_raw_fd(), name.as_ptr(), p, len) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let n = unsafe { libc::fgetxattr(fd.as_raw_fd(), name.as_ptr(), p, len, 0, 0) };
    value(n, &buf)
}

/// The attribute `name` of `p`, not following a symlink.
pub fn get_path(p: &Path, name: &CStr) -> io::Result<Option<Vec<u8>>> {
    let c = crate::platform::c(p)?;
    let mut buf = [0u8; 64];
    let (b, len) = (buf.as_mut_ptr().cast(), buf.len());
    // SAFETY: C strings and a buffer of the length given.
    #[cfg(target_os = "linux")]
    let n = unsafe { libc::lgetxattr(c.as_ptr(), name.as_ptr(), b, len) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let n = unsafe { libc::getxattr(c.as_ptr(), name.as_ptr(), b, len, 0, libc::XATTR_NOFOLLOW) };
    value(n, &buf)
}

pub fn set(fd: BorrowedFd, name: &CStr, v: &[u8]) -> io::Result<()> {
    let (p, len) = (v.as_ptr().cast(), v.len());
    // SAFETY: a valid descriptor, a C string and a value of the length given.
    #[cfg(target_os = "linux")]
    let r = unsafe { libc::fsetxattr(fd.as_raw_fd(), name.as_ptr(), p, len, 0) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let r = unsafe { libc::fsetxattr(fd.as_raw_fd(), name.as_ptr(), p, len, 0, 0) };
    crate::platform::cvt(r).map(drop)
}

/// Removes the attribute; none there is no error.
pub fn remove(fd: BorrowedFd, name: &CStr) -> io::Result<()> {
    // SAFETY: a valid descriptor and a C string.
    #[cfg(target_os = "linux")]
    let r = unsafe { libc::fremovexattr(fd.as_raw_fd(), name.as_ptr()) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let r = unsafe { libc::fremovexattr(fd.as_raw_fd(), name.as_ptr(), 0) };
    match crate::platform::cvt(r) {
        Err(e) if e.raw_os_error() == Some(NO_ATTR) => Ok(()),
        r => r.map(drop),
    }
}

/// Whether the open directory `fd` is opaque.
pub fn is_opaque(fd: BorrowedFd) -> bool {
    matches!(get(fd, OPAQUE), Ok(Some(v)) if v == b"y")
}

pub fn set_opaque(fd: BorrowedFd, on: bool) -> io::Result<()> {
    match on {
        true => set(fd, OPAQUE, b"y"),
        false => remove(fd, OPAQUE),
    }
}

/// Whether the open file `fd`, an empty regular file, is a whiteout.
pub fn is_whiteout(fd: BorrowedFd) -> bool {
    matches!(get(fd, WHITEOUT), Ok(Some(_)))
}

/// [`is_opaque`] of the directory `p`.
pub fn opaque_path(p: &Path) -> bool {
    matches!(get_path(p, OPAQUE), Ok(Some(v)) if v == b"y")
}

/// [`is_whiteout`] of the file `p`.
pub fn whiteout_path(p: &Path) -> bool {
    matches!(get_path(p, WHITEOUT), Ok(Some(_)))
}
