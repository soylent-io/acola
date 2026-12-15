//! Pulls from output directories (change pull-files): after the build, the files of the host's
//! output directories that `pull_files` names come back at their own paths. Each is made again
//! through the agent's file system, as the build would have made it, so it is staged, journaled
//! and uploaded as any other result (native-protocol D13), and the client applies it the same
//! way. A manifest on the host says what came back, so a file the build removed is removed
//! locally while the local copy is still the one that came back.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use acola_proto::{Kind, hex, unhex_bytes, wire_time};
use acola_tools::PullRules;

use crate::fs::{Attr, Done, Errno, Fs, Ino, ROOT, SetAttrs, UPLOAD_PIECE};

/// The host's copy of `rel`, a path in an in-tree output directory (native-protocol D23).
fn host_dir(work: &Path, rel: &Path) -> PathBuf {
    work.join("output").join(rel)
}

/// Where the tree's manifest is kept.
fn manifest_path(work: &Path) -> PathBuf {
    work.join("pull/manifest")
}

/// What a pulled path is: a file or a symlink, as it came back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// Permission bits, size, mtime in ns.
    File {
        mode: u32,
        size: u64,
        mtime: i64,
    },
    Symlink(Vec<u8>),
}

impl Entry {
    fn executable(&self) -> bool {
        matches!(self, Entry::File { mode, .. } if mode & 0o111 != 0)
    }
}

/// The client's tree, through the agent's file system. Paths are relative to the tree root.
pub trait Client {
    /// What is at `rel`; None when nothing is, or a directory above it is missing.
    fn stat(&mut self, rel: &[u8]) -> io::Result<Option<Attr>>;
    fn link_target(&mut self, rel: &[u8]) -> io::Result<Vec<u8>>;
    /// Writes the host file's content, mode and mtime to `rel`, making missing directories
    /// above it.
    fn put_file(&mut self, rel: &[u8], host: &Path, mode: u32, mtime: i64) -> io::Result<()>;
    /// Makes `rel` a symlink to `target`, making missing directories above it.
    fn put_symlink(&mut self, rel: &[u8], target: &[u8]) -> io::Result<()>;
    /// Removes the file or symlink at `rel`.
    fn remove(&mut self, rel: &[u8]) -> io::Result<()>;
    /// Removes the directory `rel` if it is empty; false when it is not, or is not there.
    fn remove_dir_if_empty(&mut self, rel: &[u8]) -> io::Result<bool>;
}

/// What a pull did, for `--stats`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub sent: u64,
    pub bytes: u64,
    pub unchanged: u64,
    pub removed: u64,
    /// Removed on the host, changed locally: kept.
    pub left: u64,
    pub failed: u64,
}

impl Counts {
    pub fn list(&self) -> [(&'static str, u64); 6] {
        [
            ("pull_sent", self.sent),
            ("pull_bytes", self.bytes),
            ("pull_unchanged", self.unchanged),
            ("pull_removed", self.removed),
            ("pull_left", self.left),
            ("pull_failed", self.failed),
        ]
    }
}

/// The manifest: what came back, by path relative to the tree root.
pub type Manifest = BTreeMap<Vec<u8>, Entry>;

/// Pulls what `rules` name from the output directories under `work` into `client`, removes
/// local copies of pulled files the build removed, and keeps the manifest. Problems go to
/// `warn`; none stops the pull.
pub fn pull(
    work: &Path,
    rules: &PullRules,
    client: &mut dyn Client,
    warn: &mut dyn FnMut(String),
) -> Counts {
    let path = manifest_path(work);
    let old = read_manifest(&path).unwrap_or_default();
    let mut found = Vec::new();
    for dir in rules.dirs() {
        scan(work, rules, dir, &mut found, warn);
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let mut counts = Counts::default();
    let mut new = Manifest::new();
    for (rel, entry) in found {
        match put(work, client, &rel, &entry, &mut counts) {
            Ok(()) => {
                new.insert(rel, entry);
            }
            Err(e) => {
                counts.failed += 1;
                warn(format!("pull: {}: {e}", show(&rel)));
            }
        }
    }
    // Directories the removals may have left empty, below their output directory.
    let mut emptied = BTreeSet::new();
    for (rel, entry) in &old {
        if new.contains_key(rel) {
            continue;
        }
        match removed(work, rules, client, rel, entry) {
            Ok(Gone::Removed) => {
                counts.removed += 1;
                emptied.extend(parent_below(rules, path_of(rel)));
            }
            Ok(Gone::Left) => {
                counts.left += 1;
                warn(format!(
                    "pull: {} was removed by the build and changed here: kept",
                    show(rel)
                ));
            }
            Ok(Gone::Forgotten) => {}
            Ok(Gone::Kept) => {
                new.insert(rel.clone(), entry.clone());
            }
            Err(e) => {
                // Kept in the manifest: the next build tries again.
                counts.failed += 1;
                warn(format!("pull: {}: {e}", show(rel)));
                new.insert(rel.clone(), entry.clone());
            }
        }
    }
    // Deepest first: a directory sorts after the directories above it.
    while let Some(d) = emptied.pop_last() {
        match client.remove_dir_if_empty(d.as_os_str().as_bytes()) {
            Ok(true) => emptied.extend(parent_below(rules, &d)),
            Ok(false) => {}
            Err(e) => warn(format!("pull: {}: {e}", d.display())),
        }
    }
    if new != old
        && let Err(e) = write_manifest(&path, &new)
    {
        warn(format!("pull: {}: {e}", path.display()));
    }
    counts
}

fn show(rel: &[u8]) -> String {
    String::from_utf8_lossy(rel).into_owned()
}

fn path_of(rel: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(rel))
}

/// The directory `rel` is in, when that is below `rel`'s output directory.
fn parent_below(rules: &PullRules, rel: &Path) -> Option<PathBuf> {
    let dir = rules.dir_of(rel)?;
    rel.parent()
        .filter(|p| p.starts_with(dir) && *p != dir)
        .map(Path::to_path_buf)
}

/// Adds the pulled files under the output directory `dir` to `found`; one that cannot be
/// read is left out, with a warning. An output directory inside it is scanned on its own.
fn scan(
    work: &Path,
    rules: &PullRules,
    dir: &Path,
    found: &mut Vec<(Vec<u8>, Entry)>,
    warn: &mut dyn FnMut(String),
) {
    let root = host_dir(work, dir);
    if !rules.reaches(dir) || !root.is_dir() {
        return;
    }
    let mut stack = vec![(dir.to_path_buf(), root)];
    while let Some((rel, host)) = stack.pop() {
        let entries = match fs::read_dir(&host) {
            Ok(e) => e,
            Err(e) => {
                warn(format!("pull: {}: {e}", rel.display()));
                continue;
            }
        };
        for e in entries {
            let rel = match &e {
                Ok(e) => rel.join(e.file_name()),
                Err(_) => rel.clone(),
            };
            match entry(rules, &rel, e) {
                Ok(Some(Found::Dir(host))) => stack.push((rel, host)),
                Ok(Some(Found::File(entry))) => {
                    found.push((rel.into_os_string().into_vec(), entry))
                }
                Ok(None) => {}
                Err(e) => warn(format!("pull: {}: {e}", rel.display())),
            }
        }
    }
}

enum Found {
    /// A directory to scan, by its host path.
    Dir(PathBuf),
    File(Entry),
}

/// What the scan does with the directory entry `e` at `rel`: none when it is not pulled.
fn entry(rules: &PullRules, rel: &Path, e: io::Result<fs::DirEntry>) -> io::Result<Option<Found>> {
    let e = e?;
    let t = e.file_type()?;
    let entry = if t.is_dir() {
        let own = rules.dirs().any(|d| d == rel);
        return Ok((!own && rules.reaches(rel)).then(|| Found::Dir(e.path())));
    } else if t.is_symlink() {
        Entry::Symlink(fs::read_link(e.path())?.into_os_string().into_vec())
    } else if t.is_file() {
        let m = e.metadata()?;
        Entry::File {
            mode: m.permissions().mode() & 0o7777,
            size: m.len(),
            mtime: wire_time(m.modified()?),
        }
    } else {
        return Ok(None);
    };
    Ok(rules
        .pulls(rel, entry.executable())
        .then_some(Found::File(entry)))
}

/// Whether `seen`, the client's object at `rel`, is `entry` already: a file of its size, mtime
/// and permission bits, or a symlink with its target.
fn has(
    client: &mut dyn Client,
    rel: &[u8],
    seen: Option<&Attr>,
    entry: &Entry,
) -> io::Result<bool> {
    let Some(seen) = seen else {
        return Ok(false);
    };
    Ok(match entry {
        Entry::File { mode, size, mtime } => {
            seen.kind == Kind::File
                && seen.size == *size
                && seen.mtime == *mtime
                && seen.mode & 0o777 == mode & 0o777
        }
        Entry::Symlink(target) => seen.kind == Kind::Symlink && client.link_target(rel)? == *target,
    })
}

/// Sends `entry` to `rel` unless the client has it.
fn put(
    work: &Path,
    client: &mut dyn Client,
    rel: &[u8],
    entry: &Entry,
    counts: &mut Counts,
) -> io::Result<()> {
    let seen = client.stat(rel)?;
    if has(client, rel, seen.as_ref(), entry)? {
        counts.unchanged += 1;
        return Ok(());
    }
    match entry {
        Entry::File { mode, size, mtime } => {
            client.put_file(rel, &host_dir(work, path_of(rel)), *mode, *mtime)?;
            counts.bytes += size;
        }
        Entry::Symlink(target) => client.put_symlink(rel, target)?,
    }
    counts.sent += 1;
    Ok(())
}

enum Gone {
    Removed,
    Left,
    /// Not acola's to remove any more: dropped from the manifest only.
    Forgotten,
    /// Still on the host and pulled, but not pulled this time (an error): kept in the manifest.
    Kept,
}

/// A file pulled before and not pulled now: removed locally when the build removed it, it would
/// still be pulled, and the local copy is the one that came back.
fn removed(
    work: &Path,
    rules: &PullRules,
    client: &mut dyn Client,
    rel: &[u8],
    entry: &Entry,
) -> io::Result<Gone> {
    let path = path_of(rel);
    // No longer pulled: the local copy is the user's now.
    if !rules.pulls(path, entry.executable()) {
        return Ok(Gone::Forgotten);
    }
    match fs::symlink_metadata(host_dir(work, path)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // Still on the host, or not known to be gone.
        _ => return Ok(Gone::Kept),
    }
    let Some(seen) = client.stat(rel)? else {
        return Ok(Gone::Forgotten);
    };
    if !has(client, rel, Some(&seen), entry)? {
        return Ok(Gone::Left);
    }
    client.remove(rel)?;
    Ok(Gone::Removed)
}

/// One line per entry: `F mode size mtime path` or `L target path`, paths and targets in hex.
fn read_manifest(path: &Path) -> io::Result<Manifest> {
    let text = fs::read_to_string(path)?;
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "bad manifest line");
    let mut m = Manifest::new();
    for line in text.lines() {
        let w: Vec<&str> = line.split(' ').collect();
        let (rel, entry) = match w.as_slice() {
            ["F", mode, size, mtime, rel] => (
                rel,
                Entry::File {
                    mode: mode.parse().map_err(|_| bad())?,
                    size: size.parse().map_err(|_| bad())?,
                    mtime: mtime.parse().map_err(|_| bad())?,
                },
            ),
            ["L", target, rel] => (rel, Entry::Symlink(unhex_bytes(target).ok_or_else(bad)?)),
            _ => return Err(bad()),
        };
        m.insert(unhex_bytes(rel).ok_or_else(bad)?, entry);
    }
    Ok(m)
}

fn write_manifest(path: &Path, m: &Manifest) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    // Sessions of one tree side by side (D23) each write their own.
    let tmp = dir.join(format!("manifest.{}.tmp", std::process::id()));
    let mut f = io::BufWriter::new(fs::File::create(&tmp)?);
    for (rel, e) in m {
        match e {
            Entry::File { mode, size, mtime } => {
                writeln!(f, "F {mode} {size} {mtime} {}", hex(rel))?
            }
            Entry::Symlink(t) => writeln!(f, "L {} {}", hex(t), hex(rel))?,
        }
    }
    f.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    fs::rename(&tmp, path)
}

/// How long an answer from the client may take.
const ANSWER: Duration = Duration::from_secs(600);
/// How often a wait for an answer looks at the link.
const POLL: Duration = Duration::from_secs(1);
/// Directories a pull makes.
const DIR_MODE: u32 = 0o755;

/// [`Client`] over the session's file system: what it writes are results, as the build's
/// writes through FUSE are.
pub struct FsClient<'a> {
    fs: &'a Fs,
    /// Whether the link to the client is gone: then nothing waits for its answers.
    stopped: &'a dyn Fn() -> bool,
    /// Directories resolved, by path from the tree root.
    dirs: HashMap<Vec<u8>, Ino>,
    buf: Vec<u8>,
}

fn errno(e: Errno) -> io::Error {
    io::Error::from_raw_os_error(e)
}

/// Where `rel` is: its parent directory, its name, and what is there now.
struct Place<'r> {
    parent: Ino,
    name: &'r [u8],
    now: Option<Attr>,
}

impl<'a> FsClient<'a> {
    pub fn new(fs: &'a Fs, stopped: &'a dyn Fn() -> bool) -> FsClient<'a> {
        FsClient {
            fs,
            stopped,
            dirs: HashMap::new(),
            buf: Vec::new(),
        }
    }

    /// Runs an operation of the file system and waits for its answer, while the link lasts.
    fn call<T: Send + 'static>(&self, f: impl FnOnce(Done<T>)) -> io::Result<T> {
        let (tx, rx) = mpsc::channel();
        f(Box::new(move |r| {
            let _ = tx.send(r);
        }));
        let end = Instant::now() + ANSWER;
        loop {
            match rx.recv_timeout(POLL) {
                Ok(r) => return r.map_err(errno),
                Err(mpsc::RecvTimeoutError::Timeout)
                    if Instant::now() < end && !(self.stopped)() => {}
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "no answer from the client",
                    ));
                }
            }
        }
    }

    /// The directory `dir`; with `make`, made with the missing ones above it. None when it is
    /// missing (without `make`) or not a directory.
    fn dir(&mut self, dir: &[u8], make: bool) -> io::Result<Option<Ino>> {
        if dir.is_empty() {
            return Ok(Some(ROOT));
        }
        if let Some(&ino) = self.dirs.get(dir) {
            return Ok(Some(ino));
        }
        let Some(p) = self.place(dir, make)? else {
            return Ok(None);
        };
        let ino = match p.now {
            Some(a) if a.kind == Kind::Dir => a.ino,
            None if make => {
                self.call(|done| self.fs.mkdir(p.parent, p.name, DIR_MODE, done))?
                    .ino
            }
            _ => return Ok(None),
        };
        self.dirs.insert(dir.to_vec(), ino);
        Ok(Some(ino))
    }

    /// Resolves `rel`; with `make`, missing directories above it are made. None when a
    /// directory above it is missing (without `make`) or not a directory.
    fn place<'r>(&mut self, rel: &'r [u8], make: bool) -> io::Result<Option<Place<'r>>> {
        let (dir, name) = match rel.iter().rposition(|&b| b == b'/') {
            Some(i) => (&rel[..i], &rel[i + 1..]),
            None => (&rel[..0], rel),
        };
        let Some(parent) = self.dir(dir, make)? else {
            return Ok(None);
        };
        let now = self.call(|done| self.fs.lookup(parent, name, done))?;
        Ok(Some(Place { parent, name, now }))
    }

    /// Resolves `rel`, making the directories above it, and clears what is there unless it is
    /// a file and `file`.
    fn target<'r>(&mut self, rel: &'r [u8], file: bool) -> io::Result<Place<'r>> {
        let mut p = self.place(rel, true)?.ok_or_else(|| errno(libc::ENOTDIR))?;
        match &p.now {
            Some(a) if a.kind == Kind::Dir => return Err(errno(libc::EISDIR)),
            Some(a) if !(file && a.kind == Kind::File) => {
                self.call(|done| self.fs.unlink(p.parent, p.name, false, done))?;
                p.now = None;
            }
            _ => {}
        }
        Ok(p)
    }
}

impl Client for FsClient<'_> {
    fn stat(&mut self, rel: &[u8]) -> io::Result<Option<Attr>> {
        Ok(self.place(rel, false)?.and_then(|p| p.now))
    }

    fn link_target(&mut self, rel: &[u8]) -> io::Result<Vec<u8>> {
        let a = self.stat(rel)?.ok_or_else(|| errno(libc::ENOENT))?;
        self.fs.readlink(a.ino).map_err(errno)
    }

    /// Writes through a handle of its own, opened truncated: the upload waits for its
    /// release, and none of the old content is copied. Where the kernel opens files itself,
    /// CREATE answers no handle (fuse-no-open N2), so a new file is opened after it too.
    fn put_file(&mut self, rel: &[u8], host: &Path, mode: u32, mtime: i64) -> io::Result<()> {
        let f = fs::File::open(host)?;
        let p = self.target(rel, true)?;
        let ino = match &p.now {
            Some(a) => a.ino,
            None => {
                let (a, fh) = self.call(|done| self.fs.create(p.parent, p.name, mode, done))?;
                self.fs.release(fh);
                a.ino
            }
        };
        let fh = self
            .call(|done| self.fs.open(ino, true, true, false, done))?
            .fh;
        let mut buf = std::mem::take(&mut self.buf);
        buf.resize(UPLOAD_PIECE, 0);
        let written = self.write_from(&f, fh, &mut buf).and_then(|()| {
            let set = SetAttrs {
                mode: Some(mode),
                mtime: Some(mtime),
                ..SetAttrs::default()
            };
            self.call(|done| self.fs.setattr(ino, set, done)).map(drop)
        });
        self.fs.release(fh);
        self.buf = buf;
        written
    }

    fn put_symlink(&mut self, rel: &[u8], target: &[u8]) -> io::Result<()> {
        let p = self.target(rel, false)?;
        self.call(|done| self.fs.symlink(p.parent, p.name, target, done))
            .map(drop)
    }

    fn remove(&mut self, rel: &[u8]) -> io::Result<()> {
        match self.place(rel, false)? {
            Some(p) if p.now.is_some() => {
                self.call(|done| self.fs.unlink(p.parent, p.name, false, done))
            }
            _ => Ok(()),
        }
    }

    fn remove_dir_if_empty(&mut self, rel: &[u8]) -> io::Result<bool> {
        let Some(p) = self.place(rel, false)? else {
            return Ok(false);
        };
        if p.now.is_none_or(|a| a.kind != Kind::Dir) {
            return Ok(false);
        }
        match self.call(|done| self.fs.unlink(p.parent, p.name, true, done)) {
            Ok(()) => {
                self.dirs.remove(rel);
                Ok(true)
            }
            Err(e) if e.raw_os_error() == Some(libc::ENOTEMPTY) => Ok(false),
            Err(e) => Err(e),
        }
    }
}

impl FsClient<'_> {
    /// Writes all of `f` to the handle `fh` through `buf`.
    fn write_from(&self, f: &fs::File, fh: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut off = 0u64;
        loop {
            let n = match f.read_at(buf, off) {
                Ok(0) => return Ok(()),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            let mut done = 0;
            while done < n {
                let at = off + done as u64;
                match self.fs.write(fh, at, &buf[done..n]).map_err(errno)? {
                    0 => return Err(io::ErrorKind::WriteZero.into()),
                    w => done += w as usize,
                }
            }
            off += n as u64;
        }
    }
}

#[cfg(test)]
mod tests;
