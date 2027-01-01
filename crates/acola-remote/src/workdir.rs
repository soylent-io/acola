//! The build host's per-tree directories (design.md D24): `~/.acola/work/<tree id>/` holds the
//! mount point `src`, output directories, the metadata cache and kept outputs between sessions.
//! A tree unused for [`MAX_AGE`] is removed when the agent starts; `acola --forget` removes one
//! at once.
//!
//! A session holds a shared `flock` on `<tree>/lock` while it runs ([`TreeLock`]); a removal
//! takes it exclusively, so it never removes a tree in use, renames the tree and deletes it under
//! the new name without the lock (change deleted-trees C5). A session that opens the tree
//! meanwhile waits for the rename, then makes the tree again. The session takes it at HELLO,
//! before its file system exists, and keeps it until the agent exits: no other lock of the agent
//! is held while waiting for it. On NFS, where Linux emulates `flock` with POSIX locks, the check
//! for an older agent's staging lock may not see its session.

use std::ffi::OsStr;
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::staging;

/// Host state of a tree unused this long is removed (default).
pub const MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

/// The file whose modification time is the tree's last use.
const USED: &str = "used";
/// The file sessions lock shared and a removal exclusively.
const LOCK: &str = "lock";
/// Times [`open_tree`] makes the tree again after removals that came between.
const ATTEMPTS: usize = 10;

/// An open lock file, unlocked when dropped. Closing alone is not enough: a child between fork
/// and exec holds a copy of the descriptor, and `flock` keeps the lock until the last copy goes.
pub struct Lock(pub(crate) File);

impl std::ops::Deref for Lock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// A session's hold on its tree: the tree is not removed while it is kept.
pub struct TreeLock {
    _file: Lock,
    used: File,
}

impl TreeLock {
    /// Marks the tree used now: a session may have run for days.
    pub fn touch(&self) -> io::Result<()> {
        self.used.set_modified(SystemTime::now())
    }
}

/// `~/.acola/work`.
pub fn work_root(home: &Path) -> PathBuf {
    home.join(".acola/work")
}

pub fn tree_dir(work_root: &Path, id: &[u8; 16]) -> PathBuf {
    work_root.join(acola_proto::hex(id))
}

/// Creates the tree's directory if needed, locks it for the session and marks it used now.
/// Waits while the tree is being set aside for removal.
pub fn open_tree(work_root: &Path, id: &[u8; 16]) -> io::Result<(PathBuf, TreeLock)> {
    open_tree_at(work_root, id, |_, _| {})
}

/// [`open_tree`], calling `at` at each [`Step`].
fn open_tree_at(
    work_root: &Path,
    id: &[u8; 16],
    mut at: impl FnMut(Step, &Path),
) -> io::Result<(PathBuf, TreeLock)> {
    let dir = tree_dir(work_root, id);
    for _ in 0..ATTEMPTS {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        at(Step::Made, &dir);
        // A removal took the directory since it was made: make it again.
        let lock = match open_lock(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            r => r?,
        };
        at(Step::Opened, &dir);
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
        let tree = TreeLock { _file: lock, used };
        tree.touch()?;
        return Ok((dir, tree));
    }
    Err(io::Error::other(format!(
        "{}: removed again while opening",
        dir.display()
    )))
}

/// Steps of [`open_tree`] where a test removes the tree.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The directory is made.
    Made,
    /// The lock file is open, not locked yet.
    Opened,
}

/// `<dir>/lock`, made if missing, never through a symlink.
pub(crate) fn open_lock(dir: &Path) -> io::Result<Lock> {
    open_lock_at(&dir.join(LOCK))
}

/// Opens the lock file `path`, made if missing.
pub(crate) fn open_lock_at(path: &Path) -> io::Result<Lock> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map(Lock)
}

/// The exclusive lock at `path`, which a removal takes with what it guards: never the lock of a
/// file `path` no longer names. None when `wait` is false and another holds it.
pub(crate) fn lock_at(path: &Path, wait: bool) -> io::Result<Option<Lock>> {
    loop {
        let lock = open_lock_at(path)?;
        if wait {
            lock.lock()?;
        } else {
            match lock.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(e)) => return Err(e),
            }
        }
        if same_file(&lock, path)? {
            return Ok(Some(lock));
        }
    }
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
    let mut aside = Vec::new();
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
        let expired = || unused_for(&dir, now, max_age);
        // Checked again under the lock: a session may have used it since.
        if expired()
            && let Ok(Some(gone)) = set_aside(&dir, expired)
        {
            removed.push(name);
            aside.push(gone);
        }
    }
    // All are set aside first: what the end of the session cuts short is left to a sweep.
    for gone in aside {
        let _ = delete_gone(&gone, &mut || ());
    }
    Ok(removed)
}

/// Removes one tree's host state; false if there was none. A tree in use is an error.
pub fn forget(work_root: &Path, id: &[u8; 16]) -> io::Result<bool> {
    match set_aside(&tree_dir(work_root, id), || true) {
        Ok(Some(gone)) => delete_gone(&gone, &mut || ()).map(|()| true),
        Ok(None) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether the tree `dir` was last used more than `max_age` before `now`; without its `used`
/// file, by the directory's own time.
pub(crate) fn unused_for(dir: &Path, now: SystemTime, max_age: Duration) -> bool {
    let used = dir.join(USED);
    match fs::metadata(&used) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => older_than(dir, now, max_age),
        _ => older_than(&used, now, max_age),
    }
}

/// Whether `path` was last modified more than `max_age` before `now`.
pub(crate) fn older_than(path: &Path, now: SystemTime, max_age: Duration) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| now.duration_since(t).ok())
        .is_some_and(|age| age > max_age)
}

pub(crate) fn is_tree_id(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Starts the name of state set aside for deletion: `gone-<32 hex digits>-<random>`. It is no
/// tree id, so nothing takes it for a tree, and whoever finds one may delete it (change
/// deleted-trees C5).
const GONE: &str = "gone-";

fn is_gone(name: &str) -> bool {
    name.strip_prefix(GONE)
        .and_then(|n| n.split_once('-'))
        .is_some_and(|(id, random)| {
            is_tree_id(id) && random.len() == 16 && random.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// What was set aside below `root` and is not deleted yet.
pub(crate) fn gone_below(root: &Path) -> Vec<PathBuf> {
    (fs::read_dir(root).into_iter().flatten().flatten())
        .filter(|e| e.file_name().to_str().is_some_and(is_gone))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

/// Renames the directory `dir`, state named by the 32 hex digits `id`, for deletion. The caller
/// holds its lock.
pub(crate) fn rename_gone(dir: &Path, id: &str) -> io::Result<PathBuf> {
    let mut random = [0u8; 8];
    staging::random(&mut random);
    let gone = dir.with_file_name(format!("{GONE}{id}-{}", acola_proto::hex(&random)));
    fs::rename(dir, &gone)?;
    Ok(gone)
}

fn busy(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::ResourceBusy,
        format!("{}: {why}", path.display()),
    )
}

/// The tree `dir`'s lock, held exclusively. Busy while a session holds it, or, for a session of
/// an older agent that takes no tree lock, its staging lock.
pub(crate) fn lock_unused(dir: &Path) -> io::Result<Lock> {
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    lock_at(&dir.join(LOCK), false)?
        .filter(|_| !staging::in_use(dir))
        .ok_or_else(|| busy(dir, "in use by a session"))
}

/// Whether the entry `name` of the open directory is the root of a mount.
type IsMount = dyn Fn(&File, &OsStr) -> io::Result<bool>;

fn is_mount(dir: &File, name: &OsStr) -> io::Result<bool> {
    let entry = acola_local::platform::stat_at(dir.as_fd(), name.as_bytes())?;
    Ok(entry.mount != acola_local::platform::fstat(dir.as_fd())?.mount)
}

/// Renames the tree `dir` for deletion, if no session uses it and `still` holds under its lock;
/// none if it does not hold. A tree with a mount among its entries stays and is reported as busy.
/// A session waiting for the lock then finds the name gone and makes the tree again.
pub(crate) fn set_aside(dir: &Path, still: impl FnOnce() -> bool) -> io::Result<Option<PathBuf>> {
    set_aside_with(dir, still, &is_mount)
}

fn set_aside_with(
    dir: &Path,
    still: impl FnOnce() -> bool,
    is_mount: &IsMount,
) -> io::Result<Option<PathBuf>> {
    let _lock = lock_unused(dir)?;
    if !still() {
        return Ok(None);
    }
    crate::samepath::release(dir);
    // A mount a killed agent left would make the tree busy (freebsd-host H4).
    let _ = crate::platform::clear_mounts(dir);
    let open = File::open(dir)?;
    for entry in fs::read_dir(dir)? {
        if is_mount(&open, &entry?.file_name())? {
            return Err(busy(dir, "a mount is inside"));
        }
    }
    let id = dir.file_name().unwrap_or_default().to_string_lossy();
    rename_gone(dir, &id).map(Some)
}

/// Deletes what was set aside at `gone`, calling `step` before each entry. It follows no symlink
/// and never descends into a mount, which it leaves in place and reports as busy; what cannot be
/// deleted stays, and the rest goes. Another deletion may be at it too.
pub(crate) fn delete_gone(gone: &Path, step: &mut dyn FnMut()) -> io::Result<()> {
    delete_gone_with(gone, step, &is_mount)
}

fn delete_gone_with(gone: &Path, step: &mut dyn FnMut(), is_mount: &IsMount) -> io::Result<()> {
    let mut d = Deletion {
        step,
        is_mount,
        error: None,
    };
    d.dir(gone);
    d.error.map_or(Ok(()), Err)
}

struct Deletion<'a> {
    step: &'a mut dyn FnMut(),
    is_mount: &'a IsMount,
    /// The first failure; a missing entry is none.
    error: Option<io::Error>,
}

impl Deletion<'_> {
    fn dir(&mut self, dir: &Path) {
        // The directories last, with no descriptor of this one held meanwhile.
        match self.files(dir) {
            Ok(dirs) => dirs.iter().for_each(|d| self.dir(d)),
            Err(e) => self.note(e),
        }
        (self.step)();
        self.done(fs::remove_dir(dir));
    }

    /// Deletes `dir`'s entries but directories, which it returns.
    fn files(&mut self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        // Builds leave read-only directories (Go's module cache).
        let mode = fs::symlink_metadata(dir)?.mode();
        if mode & 0o700 != 0o700 {
            fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700))?;
        }
        let open = File::open(dir)?;
        let mut dirs = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_dir() {
                (self.step)();
                self.done(fs::remove_file(&path));
                continue;
            }
            match (self.is_mount)(&open, &entry.file_name()) {
                Ok(false) => dirs.push(path),
                Ok(true) => self.note(busy(&path, "a mount is inside")),
                Err(e) => self.note(e),
            }
        }
        Ok(dirs)
    }

    fn done(&mut self, r: io::Result<()>) {
        if let Err(e) = r {
            self.note(e);
        }
    }

    fn note(&mut self, e: io::Error) {
        if e.kind() != io::ErrorKind::NotFound {
            self.error.get_or_insert(e);
        }
    }
}

/// Makes the tree `dir` last used at `at`.
#[cfg(test)]
pub(crate) fn set_used(dir: &Path, at: SystemTime) {
    let f = File::options().write(true).open(dir.join(USED));
    f.unwrap().set_modified(at).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dropped_lock_is_free_while_a_child_holds_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let lock = open_lock(dir.path()).unwrap();
        lock.lock().unwrap();
        // As a child between fork and exec holds it.
        let _copy = lock.try_clone().unwrap();
        let other = open_lock(dir.path()).unwrap();
        assert!(other.try_lock().is_err());
        drop(lock);
        other.try_lock().unwrap();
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
        age(&old_dir, now);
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

        assert!(forget(&root, &new).unwrap());
        assert!(!forget(&root, &new).unwrap());
        assert!(!new_dir.exists());
    }

    /// Makes `dir` last used long before `now`.
    fn age(dir: &Path, now: SystemTime) {
        set_used(dir, now - MAX_AGE - Duration::from_secs(60));
    }

    #[test]
    fn a_long_session_ends_as_the_last_use() {
        let home = tempfile::tempdir().unwrap();
        let (dir, lock) = open_tree(&work_root(home.path()), &[4; 16]).unwrap();
        let now = SystemTime::now();
        age(&dir, now);
        assert!(unused_for(&dir, now, MAX_AGE));
        lock.touch().unwrap();
        assert!(!unused_for(&dir, now + Duration::from_secs(60), MAX_AGE));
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
        assert!(forget(&root, &id).unwrap());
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
        let (dir, lock) = open_tree_at(&root, &id, move |step, dir| {
            if step == Step::Made && std::mem::take(&mut once) {
                fs::remove_dir_all(dir).unwrap();
            }
        })
        .unwrap();
        opened_whole(&dir, &lock);
        drop(lock);

        // A removal locks the tree after the session opened the lock file and removes it while
        // the session waits for the lock.
        let mut once = true;
        let (dir, lock) = open_tree_at(&root, &id, move |step, dir| {
            if step == Step::Opened && std::mem::take(&mut once) {
                let removal = open_lock(dir).unwrap();
                removal.lock().unwrap();
                let dir = dir.to_path_buf();
                std::thread::spawn(move || {
                    fs::remove_dir_all(&dir).unwrap();
                    drop(removal);
                });
            }
        })
        .unwrap();
        opened_whole(&dir, &lock);
        // Held: the tree is in use.
        assert!(forget(&root, &id).is_err());
    }

    /// The one thing set aside below `root`.
    fn only_gone(root: &Path) -> PathBuf {
        let gone = gone_below(root);
        assert_eq!(gone.len(), 1, "{gone:?}");
        gone.into_iter().next().unwrap()
    }

    #[test]
    fn a_session_does_not_wait_for_the_deletion() {
        let home = tempfile::tempdir().unwrap();
        let root = work_root(home.path());
        let id = [6u8; 16];
        let (dir, lock) = open_tree(&root, &id).unwrap();
        drop(lock);
        fs::create_dir_all(dir.join("upper/target")).unwrap();
        fs::write(dir.join("upper/target/x.o"), "obj").unwrap();
        let gone = set_aside(&dir, || true).unwrap().unwrap();
        // In the middle of the deletion the tree opens, empty, and is in use.
        let mut opened = None;
        delete_gone(&gone, &mut || {
            opened.get_or_insert_with(|| open_tree(&root, &id).unwrap());
        })
        .unwrap();
        let (dir, lock) = opened.unwrap();
        opened_whole(&dir, &lock);
        assert!(!dir.join("upper").exists() && !gone.exists());
        assert!(forget(&root, &id).is_err());
    }

    #[test]
    fn a_deletion_stopped_halfway_leaves_no_tree() {
        let home = tempfile::tempdir().unwrap();
        let root = work_root(home.path());
        let id = [7u8; 16];
        let dir = open_tree(&root, &id).unwrap().0;
        fs::create_dir(dir.join("upper")).unwrap();
        fs::write(dir.join("upper/a"), "a").unwrap();
        let gone = set_aside(&dir, || true).unwrap().unwrap();
        let stopped = std::panic::catch_unwind(|| {
            let mut steps = 0;
            let _ = delete_gone(&gone, &mut || {
                steps += 1;
                assert!(steps < 3, "stopped");
            });
        });
        assert!(stopped.is_err());
        assert!(!dir.exists());
        assert_eq!(only_gone(&root), gone);
        // No tree to the expiry, however old; anyone may end it.
        let later = SystemTime::now() + 2 * MAX_AGE;
        assert!(expire(&root, later, MAX_AGE).unwrap().is_empty());
        assert!(gone.exists());
        delete_gone(&gone, &mut || ()).unwrap();
        assert!(!gone.exists());
    }

    #[test]
    fn a_mount_among_the_entries_leaves_the_tree_in_place() {
        let home = tempfile::tempdir().unwrap();
        let root = work_root(home.path());
        let dir = open_tree(&root, &[8; 16]).unwrap().0;
        fs::create_dir(dir.join("src")).unwrap();
        fs::write(dir.join("src/f"), "x").unwrap();
        let src: &IsMount = &|_, name| Ok(name == "src");
        let e = set_aside_with(&dir, || true, src).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ResourceBusy);
        // A mount that cannot be looked at, as of a dead FUSE session.
        let dead: &IsMount = &|_, _| Err(io::Error::from_raw_os_error(libc::ENOTCONN));
        set_aside_with(&dir, || true, dead).unwrap_err();
        assert!(dir.join("src/f").exists() && gone_below(&root).is_empty());
    }

    #[test]
    fn a_mount_further_down_stays_and_the_rest_goes() {
        let home = tempfile::tempdir().unwrap();
        let root = work_root(home.path());
        let dir = open_tree(&root, &[9; 16]).unwrap().0;
        fs::create_dir_all(dir.join("upper/mnt")).unwrap();
        fs::write(dir.join("upper/mnt/f"), "x").unwrap();
        fs::write(dir.join("upper/g"), "x").unwrap();
        let gone = set_aside(&dir, || true).unwrap().unwrap();
        let mnt: &IsMount = &|_, name| Ok(name == "mnt");
        let e = delete_gone_with(&gone, &mut || (), mnt).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ResourceBusy);
        assert!(gone.join("upper/mnt/f").exists() && !gone.join("upper/g").exists());
    }

    #[test]
    fn a_plain_directory_is_no_mount() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("sub")).unwrap();
        let open = File::open(d.path()).unwrap();
        assert!(!is_mount(&open, OsStr::new("sub")).unwrap());
        let root = File::open("/").unwrap();
        assert!(is_mount(&root, OsStr::new("dev")).unwrap());
    }

    #[test]
    fn only_names_made_by_a_removal_are_deleted() {
        let root = tempfile::tempdir().unwrap();
        let id = "ab".repeat(16);
        let gone = format!("gone-{id}-{}", "0".repeat(16));
        let others = [
            id.clone(),
            "gone-".into(),
            format!("gone-{id}"),
            format!("gone-{id}-1"),
            format!("gone-mine-{}", "0".repeat(16)),
        ];
        for n in others.iter().chain([&gone]) {
            fs::create_dir(root.path().join(n)).unwrap();
        }
        let link = format!("gone-{id}-{}", "1".repeat(16));
        std::os::unix::fs::symlink(root.path().join(&id), root.path().join(link)).unwrap();
        fs::write(root.path().join(gone.replace('0', "2")), "").unwrap();
        assert_eq!(only_gone(root.path()), root.path().join(&gone));
        assert!(!is_tree_id(&gone));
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
