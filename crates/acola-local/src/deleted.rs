//! Which trees of the client's registry have a deleted folder (change deleted-trees C1, C2).

use std::io;
use std::path::Path;

use crate::identity::TreeEntry;
use crate::platform::{self, AsFd};

/// Trees unused for longer are left to the build host's own expiry.
pub const MAX_AGE: u64 = 31 * 24 * 3600;

/// What is at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At {
    Dir,
    Symlink,
    Other,
}

/// The file system, as the check sees it.
pub trait Lookup {
    /// `lstat`.
    fn at(&self, path: &Path) -> io::Result<At>;
    /// The volume id of the directory at `path`, through a symlink.
    fn volume(&self, path: &Path) -> io::Result<[u8; 16]>;
}

/// The real file system.
pub struct Real;

impl Lookup for Real {
    fn at(&self, path: &Path) -> io::Result<At> {
        let t = std::fs::symlink_metadata(path)?.file_type();
        Ok(match () {
            () if t.is_dir() => At::Dir,
            () if t.is_symlink() => At::Symlink,
            () => At::Other,
        })
    }

    fn volume(&self, path: &Path) -> io::Result<[u8; 16]> {
        platform::volume_id(platform::open_root(path)?.as_fd())
    }
}

/// Ids of the entries used within [`MAX_AGE`] of `now` whose folder is deleted.
pub fn deleted(fs: &impl Lookup, entries: &[TreeEntry], now: u64) -> Vec<[u8; 16]> {
    entries
        .iter()
        .filter(|e| now.saturating_sub(e.used) <= MAX_AGE && is_deleted(fs, e))
        .map(|e| e.id)
        .collect()
}

/// Nothing is at the entry's path, and the nearest directory above it is on the tree's volume.
/// Any other answer, an unmounted disk or an error, is not a deleted folder.
fn is_deleted(fs: &impl Lookup, e: &TreeEntry) -> bool {
    if !e.path.is_absolute() || !matches!(fs.at(&e.path), Err(err) if missing(&err)) {
        return false;
    }
    for dir in e.path.ancestors().skip(1) {
        match fs.at(dir) {
            Err(err) if missing(&err) => {}
            Err(_) => return false,
            // A file took a parent's place.
            Ok(At::Other) => {}
            // A symlink that leads nowhere may lead to an unmounted disk: no volume, not deleted.
            Ok(At::Dir | At::Symlink) => return fs.volume(dir).is_ok_and(|v| v == e.volume),
        }
    }
    false
}

/// ENOENT or ENOTDIR.
fn missing(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

// Unix paths and errno.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use acola_proto::Secret;
    use std::collections::HashMap;
    use std::path::PathBuf;

    const NOW: u64 = 100 * 24 * 3600;
    const HOME: [u8; 16] = [1; 16];
    const DISK: [u8; 16] = [2; 16];

    /// What `at` and `volume` answer per path; a path not named does not exist.
    #[derive(Default)]
    struct Fake {
        at: HashMap<PathBuf, Result<At, i32>>,
        volumes: HashMap<PathBuf, Result<[u8; 16], i32>>,
    }

    impl Fake {
        fn dir(mut self, p: &str, volume: [u8; 16]) -> Fake {
            self.at.insert(p.into(), Ok(At::Dir));
            self.volumes.insert(p.into(), Ok(volume));
            self
        }
        fn with(mut self, p: &str, at: Result<At, i32>) -> Fake {
            self.at.insert(p.into(), at);
            self
        }
        fn volume(mut self, p: &str, v: Result<[u8; 16], i32>) -> Fake {
            self.volumes.insert(p.into(), v);
            self
        }
    }

    impl Lookup for Fake {
        fn at(&self, path: &Path) -> io::Result<At> {
            let r = self.at.get(path).copied().unwrap_or(Err(libc::ENOENT));
            r.map_err(io::Error::from_raw_os_error)
        }
        fn volume(&self, path: &Path) -> io::Result<[u8; 16]> {
            let r = self.volumes.get(path).copied();
            r.unwrap_or(Err(libc::ENOENT))
                .map_err(io::Error::from_raw_os_error)
        }
    }

    fn entry(path: &str, volume: [u8; 16], used: u64) -> TreeEntry {
        TreeEntry {
            id: [7; 16],
            key: Secret([0; 32]),
            volume,
            file_id: 5,
            path: path.into(),
            used,
        }
    }

    fn home() -> Fake {
        Fake::default().dir("/", [9; 16]).dir("/home/u", HOME)
    }

    fn gone(fs: &Fake, path: &str, volume: [u8; 16]) -> bool {
        !deleted(fs, &[entry(path, volume, NOW)], NOW).is_empty()
    }

    #[test]
    fn a_deleted_folder_is_found_also_with_its_parents() {
        assert!(gone(&home(), "/home/u/t", HOME));
        assert!(gone(&home(), "/home/u/a/b/t", HOME));
        // ENOTDIR: a file is where a parent was.
        let fs = home()
            .with("/home/u/a", Ok(At::Other))
            .with("/home/u/a/t", Err(libc::ENOTDIR));
        assert!(gone(&fs, "/home/u/a/t", HOME));
    }

    #[test]
    fn anything_at_the_path_is_not_a_deleted_folder() {
        for at in [At::Dir, At::Symlink, At::Other] {
            assert!(!gone(&home().with("/home/u/t", Ok(at)), "/home/u/t", HOME));
        }
    }

    #[test]
    fn an_unmounted_disk_is_not_a_deleted_folder() {
        // The mount point went with the disk, or stays empty.
        assert!(!gone(&home().dir("/mnt", HOME), "/mnt/disk/t", DISK));
        let fs = home().dir("/mnt", HOME).dir("/mnt/disk", HOME);
        assert!(!gone(&fs, "/mnt/disk/t", DISK));
        // A symlink to the disk that leads nowhere now, or to another volume.
        let fs = home().with("/home/u/work", Ok(At::Symlink));
        assert!(!gone(&fs, "/home/u/work/t", HOME));
        let fs = fs.volume("/home/u/work", Ok(DISK));
        assert!(!gone(&fs, "/home/u/work/t", HOME));
        assert!(gone(&fs, "/home/u/work/t", DISK));
    }

    #[test]
    fn an_error_is_not_a_deleted_folder() {
        for e in [libc::EACCES, libc::EPERM, libc::EIO, libc::ESTALE] {
            let at = home().with("/home/u/t", Err(e));
            assert!(!gone(&at, "/home/u/t", HOME), "errno {e}");
            let above = home().with("/home/u/a", Err(e));
            assert!(!gone(&above, "/home/u/a/t", HOME), "errno {e} above");
            let volume = home().volume("/home/u", Err(e));
            assert!(!gone(&volume, "/home/u/t", HOME), "errno {e}, volume");
        }
        assert!(!gone(&home(), "t", HOME), "a relative path");
    }

    #[test]
    fn trees_unused_for_over_31_days_are_left_to_the_expiry() {
        let ids = |used| deleted(&home(), &[entry("/home/u/t", HOME, used)], NOW).len();
        assert_eq!(ids(NOW - MAX_AGE), 1);
        assert_eq!(ids(NOW - MAX_AGE - 1), 0);
        assert_eq!(ids(NOW + 60), 1, "used after now: the clock was set back");
    }
}

#[cfg(test)]
mod real {
    use crate::identity::Registry;

    const NOW: u64 = 100 * 24 * 3600;

    #[test]
    fn real_directories() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().canonicalize().unwrap();
        let reg = Registry::at(p.join("data"));
        let ids = ["kept", "gone", "a/b/gone", "replaced", "moved"].map(|n| {
            std::fs::create_dir_all(p.join(n)).unwrap();
            reg.identify(&p.join(n), NOW).unwrap().id
        });
        assert_eq!(reg.deleted(NOW).unwrap(), Vec::<[u8; 16]>::new());
        std::fs::remove_dir(p.join("gone")).unwrap();
        std::fs::remove_dir_all(p.join("a")).unwrap();
        std::fs::remove_dir(p.join("replaced")).unwrap();
        std::fs::create_dir(p.join("replaced")).unwrap();
        // Looks deleted until it builds again: the host's wait covers it.
        std::fs::rename(p.join("moved"), p.join("moved2")).unwrap();
        assert_eq!(reg.deleted(NOW).unwrap(), [ids[1], ids[2], ids[4]]);
        reg.identify(&p.join("moved2"), NOW).unwrap();
        assert_eq!(reg.deleted(NOW).unwrap(), [ids[1], ids[2]]);
    }
}
