//! The build host's per-tree directories (design.md D24): `~/.acola/work/<tree id>/` holds the
//! mount point `src`, output directories, the metadata cache and kept outputs between sessions.
//! A tree unused for [`MAX_AGE`] is removed when the agent starts; `acola --forget` removes one
//! at once.
//!
//! A session holds a shared `flock` on `<tree>/lock` while it runs ([`TreeLock`]); a removal
//! takes it exclusively, so it never removes a tree in use, and a session that opens the tree
//! during a removal waits for it, then makes the tree again. The session takes it at HELLO,
//! before its file system exists, and keeps it until the agent exits: no other lock of the agent
//! is held while waiting for it. On NFS, where Linux emulates `flock` with POSIX locks, the check
//! for an older agent's staging lock may not see its session.

use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Host state of a tree unused this long is removed (default).
pub const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

/// The file whose modification time is the tree's last use.
const USED: &str = "used";
/// The file sessions lock shared and a removal exclusively.
const LOCK: &str = "lock";
/// Times [`open_tree`] makes the tree again after removals that came between.
const ATTEMPTS: usize = 10;

/// A session's hold on its tree: the tree is not removed while it is kept.
pub struct TreeLock {
    _file: File,
}

/// `~/.acola/work`.
pub fn work_root(home: &Path) -> PathBuf {
    home.join(".acola/work")
}

pub fn tree_dir(work_root: &Path, id: &[u8; 16]) -> PathBuf {
    work_root.join(acola_proto::hex(id))
}

/// Creates the tree's directory if needed, locks it for the session and marks it used now.
/// Waits while the tree is being removed.
pub fn open_tree(work_root: &Path, id: &[u8; 16]) -> io::Result<(PathBuf, TreeLock)> {
    let dir = tree_dir(work_root, id);
    for _ in 0..ATTEMPTS {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        #[cfg(test)]
        at_step(Step::Made, &dir);
        // A removal took the directory since it was made: make it again.
        let lock = match open_lock(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            r => r?,
        };
        #[cfg(test)]
        at_step(Step::Opened, &dir);
        lock.lock_shared()?;
        // A removal between the open and the lock took the file with the tree: make it again.
        if !same_file(&lock, &dir.join(LOCK))? {
            continue;
        }
        let used = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(USED))?;
        used.set_modified(SystemTime::now())?;
        return Ok((dir, TreeLock { _file: lock }));
    }
    Err(io::Error::other(format!(
        "{}: removed again while opening",
        dir.display()
    )))
}

/// Steps of [`open_tree`] where a test removes the tree.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The directory is made.
    Made,
    /// The lock file is open, not locked yet.
    Opened,
}

#[cfg(test)]
type StepHook = Box<dyn FnMut(Step, &Path)>;

#[cfg(test)]
thread_local! {
    static STEP_HOOK: std::cell::RefCell<Option<StepHook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn at_step(step: Step, dir: &Path) {
    STEP_HOOK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook(step, dir);
        }
    });
}

/// `<dir>/lock`, made if missing, never through a symlink.
fn open_lock(dir: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(LOCK))
}

/// `path` names `file` now; false if it names nothing.
fn same_file(file: &File, path: &Path) -> io::Result<bool> {
    let m = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(p) => Ok(p.dev() == m.dev() && p.ino() == m.ino()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Removes the trees last used before `now - max_age`; returns their ids. A tree that cannot be
/// removed, in use by a session or with a mount still inside, stays for the next run.
pub fn expire(work_root: &Path, now: SystemTime, max_age: Duration) -> io::Result<Vec<String>> {
    let mut removed = Vec::new();
    let entries = match fs::read_dir(work_root) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(removed),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_tree_id(&name) || !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        let expired = || {
            let used = fs::metadata(dir.join(USED))
                .or_else(|_| fs::metadata(&dir))
                .and_then(|m| m.modified());
            used.is_ok_and(|u| now.duration_since(u).is_ok_and(|age| age > max_age))
        };
        // Checked again under the lock: a session may have used it since.
        if expired() && remove_tree(&dir, expired).is_ok_and(|r| r) {
            removed.push(name);
        }
    }
    Ok(removed)
}

/// Removes one tree's host state; false if there was none. A tree in use is an error.
pub fn forget(work_root: &Path, id: &[u8; 16]) -> io::Result<bool> {
    match remove_tree(&tree_dir(work_root, id), || true) {
        Ok(removed) => Ok(removed),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn is_tree_id(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Removes the tree `dir` if `still` holds once no session uses it; false if it no longer
/// held. Busy while a session holds the tree's lock, or, for a session of an older agent that
/// takes no tree lock, its staging lock. Removes everything below on the tree's own file
/// system: it follows no symlink and never descends into a mount, which it leaves in place and
/// reports as busy.
fn remove_tree(dir: &Path, still: impl FnOnce() -> bool) -> io::Result<bool> {
    let dev = fs::symlink_metadata(dir)?.dev();
    let busy = |why: &str| {
        io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!("{}: {why}", dir.display()),
        )
    };
    // Held, and its name kept, until everything else is gone: a session opening the tree
    // meanwhile waits, then makes it again.
    let lock_path = dir.join(LOCK);
    let lock = open_lock(dir)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(busy("in use by a session")),
        Err(TryLockError::Error(e)) => return Err(e),
    }
    if staging_in_use(dir) {
        return Err(busy("in use by a session"));
    }
    if !still() {
        return Ok(false);
    }
    if remove_below(dir, dev, Some(&lock_path))? {
        return Err(busy("a mount is inside"));
    }
    fs::remove_file(&lock_path)?;
    match fs::remove_dir(dir) {
        // A session opened the tree after the lock's name went: it keeps what it made.
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => Err(busy("in use by a session")),
        r => r.map(|()| true),
    }
}

/// A session holds one of the tree's staging locks (D13).
fn staging_in_use(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir.join("staging")) else {
        return false;
    };
    entries.flatten().any(|e| {
        let path = e.path();
        path.extension().is_some_and(|x| x == "lock")
            && fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&path)
                .is_ok_and(|f| matches!(f.try_lock(), Err(TryLockError::WouldBlock)))
    })
}

/// Removes what is below `dir` on device `dev` but `keep`; true if a mount was left in place.
fn remove_below(dir: &Path, dev: u64, keep: Option<&Path>) -> io::Result<bool> {
    // Builds leave read-only directories (Go's module cache).
    let mode = fs::symlink_metadata(dir)?.mode();
    if mode & 0o700 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700))?;
    }
    let mut busy = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if keep == Some(path.as_path()) {
            continue;
        }
        if !entry.file_type()?.is_dir() {
            fs::remove_file(&path)?;
        } else if fs::symlink_metadata(&path)?.dev() != dev || remove_below(&path, dev, None)? {
            busy = true;
        } else {
            fs::remove_dir(&path)?;
        }
    }
    Ok(busy)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waits up to 10 s until no lock of the tree `dir` is held: a child another test forks
    /// holds a copy of a dropped lock's descriptor until its exec.
    fn free(dir: &Path) {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while open_lock(dir).unwrap().try_lock().is_err() || staging_in_use(dir) {
            assert!(std::time::Instant::now() < end, "the tree stays locked");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn trees_expire_and_are_forgotten() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("keep"), "x").unwrap();
        let root = work_root(home.path());
        let (old, new) = ([1u8; 16], [2u8; 16]);
        let old_dir = open_tree(&root, &old).unwrap().0;
        let new_dir = open_tree(&root, &new).unwrap().0;
        assert_eq!(old_dir, root.join("01".repeat(16)));
        fs::create_dir_all(old_dir.join("output/target")).unwrap();
        fs::write(old_dir.join("output/target/x.o"), "obj").unwrap();
        std::os::unix::fs::symlink(outside.path(), old_dir.join("output/link")).unwrap();
        // A read-only directory, as Go's module cache leaves them.
        fs::set_permissions(
            old_dir.join("output/target"),
            fs::Permissions::from_mode(0o555),
        )
        .unwrap();
        fs::create_dir(root.join("not-a-tree")).unwrap();

        let now = SystemTime::now();
        fs::File::options()
            .write(true)
            .open(old_dir.join(USED))
            .unwrap()
            .set_modified(now - MAX_AGE - Duration::from_secs(60))
            .unwrap();
        free(&old_dir);
        assert_eq!(expire(&root, now, MAX_AGE).unwrap(), ["01".repeat(16)]);
        assert!(!old_dir.exists() && new_dir.exists() && root.join("not-a-tree").exists());
        // A symlink inside is removed, not followed.
        assert!(outside.path().join("keep").exists());

        // Using a tree again keeps it.
        open_tree(&root, &new).unwrap();
        assert!(
            expire(&root, now + MAX_AGE - Duration::from_secs(60), MAX_AGE)
                .unwrap()
                .is_empty()
        );

        free(&new_dir);
        assert!(forget(&root, &new).unwrap());
        assert!(!forget(&root, &new).unwrap());
        assert!(!new_dir.exists());
    }

    /// Makes `dir` last used long before `now`.
    fn age(dir: &Path, now: SystemTime) {
        fs::File::options()
            .write(true)
            .open(dir.join(USED))
            .unwrap()
            .set_modified(now - MAX_AGE - Duration::from_secs(60))
            .unwrap();
    }

    #[test]
    fn a_tree_in_use_is_neither_expired_nor_forgotten() {
        let home = tempfile::tempdir().unwrap();
        let root = work_root(home.path());
        let id = [3u8; 16];
        let (dir, lock) = open_tree(&root, &id).unwrap();
        fs::create_dir_all(dir.join("staging/s1")).unwrap();
        let now = SystemTime::now();
        age(&dir, now);
        assert!(expire(&root, now, MAX_AGE).unwrap().is_empty());
        let e = forget(&root, &id).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ResourceBusy);
        assert!(e.to_string().contains("in use by a session"), "{e}");
        assert!(dir.join("staging/s1").exists());
        drop(lock);
        free(&dir);
        assert_eq!(expire(&root, now, MAX_AGE).unwrap(), ["03".repeat(16)]);
        assert!(!dir.exists());
    }

    #[test]
    fn a_session_of_an_older_agent_blocks_expiry_by_its_staging_lock() {
        let home = tempfile::tempdir().unwrap();
        let root = work_root(home.path());
        let id = [4u8; 16];
        // An older agent's session: no tree lock, only its staging lock.
        let dir = open_tree(&root, &id).unwrap().0;
        let staging = crate::staging::Staging::new(&dir, 1).unwrap();
        let now = SystemTime::now();
        age(&dir, now);
        assert!(expire(&root, now, MAX_AGE).unwrap().is_empty());
        assert_eq!(
            forget(&root, &id).unwrap_err().kind(),
            io::ErrorKind::ResourceBusy
        );
        assert!(staging.dir().exists());
        drop(staging);
        free(&dir);
        assert!(forget(&root, &id).unwrap());
    }

    /// Runs `hook` at each step of [`open_tree`] on this thread.
    fn on_step(hook: impl FnMut(Step, &Path) + 'static) {
        STEP_HOOK.with_borrow_mut(|h| *h = Some(Box::new(hook)));
    }

    fn opened_whole(dir: &Path, lock: &TreeLock) {
        assert!(same_file(&lock._file, &dir.join(LOCK)).unwrap());
        assert!(dir.join(USED).exists());
    }

    #[test]
    fn a_tree_removed_while_opening_is_made_again() {
        let home = tempfile::tempdir().unwrap();
        let root = work_root(home.path());
        let id = [5u8; 16];
        drop(open_tree(&root, &id).unwrap());

        // Removed between making the directory and opening the lock file.
        let mut once = true;
        on_step(move |step, dir| {
            if step == Step::Made && std::mem::take(&mut once) {
                fs::remove_dir_all(dir).unwrap();
            }
        });
        let (dir, lock) = open_tree(&root, &id).unwrap();
        opened_whole(&dir, &lock);
        drop(lock);

        // A removal locks the tree after the session opened the lock file and removes it while
        // the session waits for the lock.
        let mut once = true;
        on_step(move |step, dir| {
            if step == Step::Opened && std::mem::take(&mut once) {
                let removal = open_lock(dir).unwrap();
                removal.lock().unwrap();
                let dir = dir.to_path_buf();
                std::thread::spawn(move || {
                    fs::remove_dir_all(&dir).unwrap();
                    drop(removal);
                });
            }
        });
        let (dir, lock) = open_tree(&root, &id).unwrap();
        opened_whole(&dir, &lock);
        // Held: the tree is in use.
        assert!(forget(&root, &id).is_err());
    }

    #[test]
    fn no_work_root_is_nothing_to_expire() {
        let home = tempfile::tempdir().unwrap();
        assert!(
            expire(&work_root(home.path()), SystemTime::now(), MAX_AGE)
                .unwrap()
                .is_empty()
        );
    }
}
