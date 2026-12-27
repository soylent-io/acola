//! Staging on the build host's disk (design.md D13): the build's writes land in named files in a
//! directory only this session uses. At most [`OPEN_CAP`] of them stay open; the others reopen
//! by name. The session removes its directory when it ends; one killed leaves it to the next
//! session of the tree, which removes every directory whose lock no session holds.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::workdir::Lock;

/// Staged files kept open at once (default).
pub const OPEN_CAP: usize = 256;

/// A session's staging directory, `<tree dir>/staging/<id>/`, locked by `<id>.lock` beside it.
pub struct Staging {
    dir: PathBuf,
    /// Holds the lock for the session's life.
    _lock: Lock,
    cap: usize,
    open: Mutex<Open>,
}

#[derive(Default)]
struct Open {
    next: u64,
    /// Open files by blob id, least recently used first.
    files: VecDeque<(u64, Arc<File>)>,
}

/// One staged file. Its name goes when the last reference does.
pub struct Blob {
    id: u64,
    staging: Arc<Staging>,
}

impl Staging {
    /// A new session's staging below `tree_dir`, after removing the directories of sessions
    /// that ended without removing theirs.
    pub fn new(tree_dir: &Path, cap: usize) -> io::Result<Arc<Staging>> {
        let root = tree_dir.join("staging");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)?;
        remove_stale(&root);
        let (lock, file) = loop {
            let mut r = [0u8; 8];
            random(&mut r);
            let lock = root.join(format!("{}.lock", acola_proto::hex(&r)));
            let file = match open_lock(&lock, true) {
                Ok(f) => f,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            };
            file.lock()?;
            // A cleanup that took the lock first removed the name: try another.
            if fs::metadata(&lock).is_ok_and(|m| m.ino() == file.metadata().map_or(0, |m| m.ino()))
            {
                break (lock, file);
            }
        };
        let dir = lock.with_extension("");
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Arc::new(Staging {
            dir,
            _lock: file,
            cap: cap.max(1),
            open: Mutex::new(Open::default()),
        }))
    }

    /// Removes the directory and the lock file at the session's end; files still referenced
    /// stay readable while open.
    pub fn remove_all(&self) {
        let _ = fs::remove_dir_all(&self.dir);
        let _ = fs::remove_file(self.dir.with_extension("lock"));
    }

    /// The directory staged files are in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// A new empty staged file, and the file open.
    pub fn create(self: &Arc<Self>) -> io::Result<(Blob, Arc<File>)> {
        let id = {
            let mut o = self.lock_open();
            o.next += 1;
            o.next
        };
        let file = Arc::new(open(&self.path(id), true)?);
        self.keep(id, &file);
        let blob = Blob {
            id,
            staging: self.clone(),
        };
        Ok((blob, file))
    }

    /// Staged files open now, counting only those the cache holds.
    pub fn open_files(&self) -> usize {
        self.lock_open().files.len()
    }

    fn path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id:x}"))
    }

    fn lock_open(&self) -> MutexGuard<'_, Open> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Caches `file` as `id`'s, most recently used; the least recently used beyond the cap
    /// close once the lock is released.
    fn keep(&self, id: u64, file: &Arc<File>) {
        let mut o = self.lock_open();
        // Two readers that both missed: one entry.
        o.files.retain(|(k, _)| *k != id);
        o.files.push_back((id, file.clone()));
        let excess = o.files.len().saturating_sub(self.cap);
        let _closed: Vec<_> = o.files.drain(..excess).collect();
        drop(o);
    }

    fn file(&self, id: u64) -> io::Result<Arc<File>> {
        {
            let mut o = self.lock_open();
            if let Some(i) = o.files.iter().position(|(k, _)| *k == id) {
                let hit = o.files.remove(i).unwrap();
                let file = hit.1.clone();
                o.files.push_back(hit);
                return Ok(file);
            }
        }
        let file = Arc::new(open(&self.path(id), false)?);
        self.keep(id, &file);
        Ok(file)
    }

    fn remove(&self, id: u64) {
        let closed = {
            let mut o = self.lock_open();
            let i = o.files.iter().position(|(k, _)| *k == id);
            i.and_then(|i| o.files.remove(i))
        };
        drop(closed);
        let _ = fs::remove_file(self.path(id));
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        self.remove_all();
    }
}

impl Blob {
    /// The staged file, opened again if the cache closed it.
    pub fn file(&self) -> io::Result<Arc<File>> {
        self.staging.file(self.id)
    }
}

impl Drop for Blob {
    fn drop(&mut self) {
        self.staging.remove(self.id);
    }
}

/// Removes the session directories in `root` whose lock no session holds, and directories
/// left without a lock file by a removal that failed halfway.
fn remove_stale(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.extension().is_some_and(|x| x == "lock") {
            // Held until the files are gone.
            let Ok(f) = open_lock(&path, false) else {
                continue;
            };
            if f.try_lock().is_ok() {
                let _ = fs::remove_dir_all(path.with_extension(""));
                let _ = fs::remove_file(&path);
            }
        } else if e.file_type().is_ok_and(|t| t.is_dir()) && !path.with_extension("lock").exists() {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// A session holds one of the staging locks below `tree_dir`.
pub fn in_use(tree_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(tree_dir.join("staging")) else {
        return false;
    };
    entries.flatten().any(|e| {
        let path = e.path();
        path.extension().is_some_and(|x| x == "lock")
            && open_lock(&path, false)
                .is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)))
    })
}

/// A session's lock file, as [`open`] opens it.
fn open_lock(path: &Path, new: bool) -> io::Result<Lock> {
    open(path, new).map(Lock)
}

/// A staged or lock file, read-write, owner-only; never through a symlink.
fn open(path: &Path, new: bool) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(new)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// Random bytes; the names only need to differ between concurrent sessions.
pub(crate) fn random(buf: &mut [u8]) {
    use std::hash::{BuildHasher, Hasher};
    for chunk in buf.chunks_mut(8) {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        h.write_u32(std::process::id());
        let v = h.finish().to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    fn names(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    #[test]
    fn blobs_reopen_by_name_beyond_the_cap() {
        let d = tempfile::tempdir().unwrap();
        let s = Staging::new(d.path(), 4).unwrap();
        let blobs: Vec<Blob> = (0..100u8)
            .map(|i| {
                let (b, f) = s.create().unwrap();
                f.write_all_at(&[i; 3], 0).unwrap();
                b
            })
            .collect();
        assert!(s.open_files() <= 4);
        for (i, b) in blobs.iter().enumerate() {
            let mut buf = [0; 3];
            b.file().unwrap().read_exact_at(&mut buf, 0).unwrap();
            assert_eq!(buf, [i as u8; 3]);
            assert!(s.open_files() <= 4);
        }
        assert_eq!(names(s.dir()), 100);
        drop(blobs);
        assert_eq!(names(s.dir()), 0);
        assert_eq!(s.open_files(), 0);
    }

    #[test]
    fn an_ended_session_leaves_nothing() {
        let d = tempfile::tempdir().unwrap();
        let s = Staging::new(d.path(), OPEN_CAP).unwrap();
        let (b, _) = s.create().unwrap();
        drop(s);
        assert_eq!(names(&d.path().join("staging")), 2);
        drop(b);
        assert_eq!(names(&d.path().join("staging")), 0);
    }

    #[test]
    fn a_new_session_removes_unlocked_directories_only() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("staging");
        let live = Staging::new(d.path(), OPEN_CAP).unwrap();
        let (kept, _) = live.create().unwrap();
        // A killed session: its directory and lock file stay, the lock is free.
        fs::create_dir_all(root.join("dead")).unwrap();
        fs::write(root.join("dead/0"), b"x").unwrap();
        fs::write(root.join("dead.lock"), b"").unwrap();
        fs::create_dir(root.join("orphan")).unwrap();
        let next = Staging::new(d.path(), OPEN_CAP).unwrap();
        assert!(!root.join("dead").exists() && !root.join("dead.lock").exists());
        assert!(!root.join("orphan").exists());
        assert!(live.dir().exists() && kept.file().is_ok());
        assert!(next.dir().exists());
    }
}
