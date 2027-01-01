//! Local platform layer (design.md D22): file ids, bulk listings, opens that follow no links, and
//! the file operations the applier needs. The rest of the crate calls only this module.

use std::fs::FileTimes;
use std::io;
use std::path::{Path, PathBuf};

pub use acola_proto::rename_flags;
use acola_proto::{Kind, system_time};

#[cfg(target_os = "freebsd")]
mod freebsd;
#[cfg(target_os = "freebsd")]
pub use freebsd::*;
#[cfg(target_os = "linux")]
pub(crate) mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(any(windows, test))]
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "used on Windows; tested everywhere")
)]
pub(crate) mod winfs;
#[cfg(windows)]
pub use windows::*;

/// What the layer reports about one object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stat {
    /// File id (D3).
    pub ino: u64,
    /// The mount the object is on: the mount id on Linux, the device on macOS,
    /// the volume serial number on Windows.
    pub mount: u64,
    pub kind: Kind,
    /// Permission bits.
    pub mode: u32,
    pub size: u64,
    /// Nanoseconds since the epoch.
    pub mtime: i64,
    pub ctime: i64,
    pub nlink: u32,
    pub birth: Option<i64>,
}

impl Stat {
    /// The version of the object (D3): its change time.
    pub fn version(&self) -> u64 {
        self.ctime as u64
    }
}

/// One entry of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawEntry {
    pub name: Vec<u8>,
    pub stat: Stat,
    /// Another file system is mounted here (D3).
    pub mount_point: bool,
}

pub fn err(code: i32) -> io::Error {
    io::Error::from_raw_os_error(code)
}

/// Whether `name` is a single component: not empty, `.` or `..`, and without `/` or NUL.
pub fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name != b"."
        && name != b".."
        && name.len() <= acola_proto::NAME_MAX
        && !name.iter().any(|&b| b == b'/' || b == 0)
}

/// The target of `name` if it is a symlink, else empty.
pub fn target_of(dir: BorrowedFd, name: &[u8], kind: Kind) -> io::Result<Vec<u8>> {
    if kind == Kind::Symlink {
        read_link_at(dir, name)
    } else {
        Ok(Vec::new())
    }
}

/// The times to set; None leaves one as it is.
pub(crate) fn file_times(atime: Option<i64>, mtime: Option<i64>) -> FileTimes {
    let mut times = FileTimes::new();
    if let Some(t) = atime {
        times = times.set_accessed(system_time(t));
    }
    if let Some(t) = mtime {
        times = times.set_modified(system_time(t));
    }
    times
}

/// A path as the user knows it: without the `\\?\` Windows puts before a full one.
pub fn plain_path(path: &Path) -> PathBuf {
    let Some(p) = path.to_str() else {
        return path.to_path_buf();
    };
    match p.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}").into(),
        None => p.strip_prefix(r"\\?\").unwrap_or(p).into(),
    }
}

/// Runs `f` again while it is interrupted.
pub(crate) fn retry<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match f() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            r => return r,
        }
    }
}
