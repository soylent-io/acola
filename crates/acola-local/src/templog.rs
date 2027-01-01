//! Durable applies (change overlay-mode V5): the directories that may hold the applier's
//! temporary files, recorded on disk before the first one is made there, so the next session
//! removes what a killed client or a power loss left.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::apply::is_temp;
use crate::platform;

/// The list of a tree's directories with temporary files: one hex-encoded path, relative to
/// the tree root, per line.
pub struct TempLog {
    file: File,
    /// Keeps the lock until the log is dropped.
    _lock: File,
    noted: HashSet<Vec<u8>>,
}

/// The list's file for tree `id` in the client's data directory.
pub fn path(data_dir: &Path, id: &[u8; 16]) -> PathBuf {
    data_dir.join(format!("pending-{}", acola_proto::hex(id)))
}

impl TempLog {
    /// Opens the list at `path` for this session. When no other session of the tree uses it,
    /// first removes the temporary files of the directories it lists, below `root`, and empties
    /// it. Returns the log and how many files went.
    pub fn open(path: &Path, root: &Path) -> io::Result<(TempLog, usize)> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file =
            platform::private_file(OpenOptions::new().create(true).append(true)).open(path)?;
        let lock = platform::lock_of(path, &file)?;
        // Held shared for the session: a session that finds it held leaves the list alone.
        let removed = match lock.try_lock() {
            Ok(()) => {
                let removed = clean(path, root)?;
                // Usually empty; a truncate lost to a power cut only lists files gone.
                if file.metadata()?.len() > 0 {
                    // Windows cuts no file through a handle that only appends.
                    let whole = OpenOptions::new().write(true).truncate(true).open(path)?;
                    whole.sync_all()?;
                }
                platform::downgrade(&lock)?;
                removed
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                lock.lock_shared()?;
                0
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        };
        let log = TempLog {
            file,
            _lock: lock,
            noted: HashSet::new(),
        };
        Ok((log, removed))
    }

    /// Records `dir` (relative to the tree root, `/`-separated) once, on disk, before a
    /// temporary file is made in it.
    pub fn note(&mut self, dir: &[u8]) -> io::Result<()> {
        if self.noted.contains(dir) {
            return Ok(());
        }
        let mut line = acola_proto::hex(dir).into_bytes();
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.file.sync_data()?;
        self.noted.insert(dir.to_vec());
        Ok(())
    }
}

/// Removes the temporary files in the directories listed at `path`; a missing list or
/// directory is nothing to do.
fn clean(path: &Path, root: &Path) -> io::Result<usize> {
    let mut text = String::new();
    match File::open(path) {
        Ok(mut f) => f.read_to_string(&mut text)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut removed = 0;
    // A torn last line from a power loss decodes to nothing.
    for rel in text.lines().filter_map(unhex) {
        if rel.split(|&b| b == b'/').any(|c| c == b"..") {
            continue;
        }
        let dir = root.join(platform::name_os(&rel));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            if is_temp(&platform::name_bytes(&e.file_name()))
                && std::fs::remove_file(e.path()).is_ok()
            {
                removed += 1;
            }
        }
    }
    Ok(removed)
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_directories_lose_their_temporary_files() {
        let root = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let log_path = path(data.path(), &[7; 16]);
        std::fs::create_dir_all(root.path().join("a b/c")).unwrap();
        let tmp = ".acola-1f-0123456789ab.tmp";
        for f in [tmp, "keep.txt"] {
            std::fs::write(root.path().join("a b/c").join(f), "x").unwrap();
            std::fs::write(root.path().join(f), "x").unwrap();
        }
        let (mut log, removed) = TempLog::open(&log_path, root.path()).unwrap();
        assert_eq!(removed, 0);
        log.note(b"a b/c").unwrap();
        log.note(b"a b/c").unwrap();
        log.note(b"").unwrap();
        drop(log);
        // A torn last line and a path out of the tree are skipped.
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(b"2e2e\n6").unwrap();
        let text = std::fs::read_to_string(&log_path).unwrap();
        assert_eq!(text.lines().count(), 4, "{text}");
        let (_log, removed) = TempLog::open(&log_path, root.path()).unwrap();
        assert_eq!(removed, 2);
        assert!(!root.path().join("a b/c").join(tmp).exists());
        assert!(root.path().join("a b/c/keep.txt").exists());
        assert!(root.path().join("keep.txt").exists());
        assert_eq!(std::fs::read(&log_path).unwrap(), b"");
    }

    #[test]
    fn a_session_running_keeps_its_temporary_files() {
        let root = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let log_path = path(data.path(), &[8; 16]);
        let (mut first, _) = TempLog::open(&log_path, root.path()).unwrap();
        first.note(b"").unwrap();
        let tmp = root.path().join(".acola-1f-0123456789ab.tmp");
        std::fs::write(&tmp, "x").unwrap();
        let (mut second, removed) = TempLog::open(&log_path, root.path()).unwrap();
        assert_eq!(removed, 0);
        assert!(tmp.exists());
        second.note(b"d").unwrap();
        drop((first, second));
        let (_third, removed) = TempLog::open(&log_path, root.path()).unwrap();
        assert_eq!(removed, 1);
    }
}
