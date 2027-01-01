//! A result on the host, opened without following a symlink below its root: a build may put one
//! where a directory was, and what it leads to is not that result.

use std::fs::{self, File, Metadata};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::PathBuf;

use acola_local::platform as p;

use crate::fs::split_path;
use crate::outdirs::open_at;
use crate::overlay::prefixes;
use crate::pull::path_of;

/// Opens a directory only to look names up in it: one the agent may not list works too.
#[cfg(not(target_os = "macos"))]
const LOOK_UP: libc::c_int = libc::O_PATH;
#[cfg(target_os = "macos")]
const LOOK_UP: libc::c_int = libc::O_SEARCH;

/// The object at `rel` below the directory `root`, which is trusted.
#[derive(Debug, Clone)]
pub struct HostFile<'a> {
    root: PathBuf,
    rel: &'a [u8],
}

impl<'a> HostFile<'a> {
    pub fn new(root: impl Into<PathBuf>, rel: &'a [u8]) -> HostFile<'a> {
        HostFile {
            root: root.into(),
            rel,
        }
    }

    /// An operation on this path follows symlinks again.
    pub fn path(&self) -> PathBuf {
        match self.rel {
            b"" => self.root.clone(),
            rel => self.root.join(path_of(rel)),
        }
    }

    /// The directory it is in. `NotFound` where a directory above it is missing, or is none.
    fn parent(&self) -> io::Result<OwnedFd> {
        let mut dir = p::open_root(&self.root)?;
        let above = split_path(self.rel).0;
        for name in above.split(|&b| b == b'/').filter(|n| !n.is_empty()) {
            dir = match open_at(dir.as_fd(), name, LOOK_UP | libc::O_DIRECTORY, 0) {
                Ok(d) => d.into(),
                // What a symlink gives depends on the system.
                Err(libc::ENOTDIR | libc::ELOOP | libc::EMLINK) => {
                    return Err(gone());
                }
                Err(e) => return Err(io::Error::from_raw_os_error(e)),
            };
        }
        Ok(dir)
    }

    /// The regular file, open for reading.
    pub fn open(&self) -> io::Result<File> {
        let f = p::open_read_at(self.parent()?.as_fd(), split_path(self.rel).1)?;
        match f.metadata()?.is_file() {
            true => Ok(f),
            false => Err(gone()),
        }
    }

    /// For a decision only: a symlink put above it meanwhile is followed.
    pub fn meta(&self) -> io::Result<Metadata> {
        self.parent()?;
        fs::symlink_metadata(self.path())
    }

    /// Whether it, or a directory above it, is a symlink.
    pub fn behind_symlink(&self) -> bool {
        prefixes(self.rel)
            .map(|p| self.root.join(path_of(p)))
            .any(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_symlink()))
    }

    pub fn read_link(&self) -> io::Result<Vec<u8>> {
        p::read_link_at(self.parent()?.as_fd(), split_path(self.rel).1)
    }
}

/// ENOENT, as from the system.
fn gone() -> io::Error {
    io::Error::from_raw_os_error(libc::ENOENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn no_symlink_below_the_root_is_followed() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join("real/a/b")).unwrap();
        fs::write(t.path().join("real/a/b/f"), "f").unwrap();
        // The root itself may be one.
        let root = t.path().join("root");
        symlink("real", &root).unwrap();
        symlink("a", root.join("l")).unwrap();
        symlink("f", root.join("a/b/to-f")).unwrap();
        fs::write(root.join("plain"), "").unwrap();
        let at = |rel: &'static str| HostFile::new(&root, rel.as_bytes());

        let mut s = String::new();
        at("a/b/f").open().unwrap().read_to_string(&mut s).unwrap();
        assert_eq!(s, "f");
        assert!(at("a/b").meta().unwrap().is_dir() && at("").meta().is_ok());
        assert_eq!(at("a/b/to-f").read_link().unwrap(), b"f");
        assert!(at("a/b/to-f").meta().unwrap().is_symlink());
        assert!(at("a/b/to-f").open().is_err());
        assert!(at("a/b").open().is_err());
        assert!(at("l/b").behind_symlink() && at("l").behind_symlink());
        assert!(!at("a/b").behind_symlink() && !at("none").behind_symlink());
        for rel in ["l/b/f", "l/b", "l/b/to-f", "plain/f", "none/f"] {
            let gone = |e: io::Error| assert_eq!(e.raw_os_error(), Some(libc::ENOENT), "{rel}");
            gone(at(rel).meta().unwrap_err());
            gone(at(rel).open().unwrap_err());
            gone(at(rel).read_link().unwrap_err());
        }
    }

    #[test]
    fn a_directory_that_cannot_be_listed_is_passed() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("d");
        fs::create_dir(&d).unwrap();
        fs::write(d.join("f"), "f").unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o300)).unwrap();
        let r = HostFile::new(t.path(), b"d/f").open();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
        r.unwrap();
    }
}
