//! Pulls from output directories (change pull-files): after the build, the files of the host's
//! output directories that `pull_files` names come back at their own paths. Each is made again
//! through the agent's file system, as the build would have made it, so it is staged, journaled
//! and uploaded as any other result (native-protocol D13), and the client applies it the same
//! way. A manifest on the host says what came back, so a file the build removed is removed
//! locally while the local copy is still the one that came back.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use acola_proto::{Kind, hex, unhex_bytes, wire_time};
use acola_tools::PullRules;

use crate::fs::Attr;

/// The host's copy of `rel`, a path in an in-tree output directory: in the upper layer, in
/// either mode (overlay-mode V12).
fn host_dir(work: &Path, rel: &Path) -> PathBuf {
    work.join(crate::overlay::UPPER).join(rel)
}

/// Where the tree's manifest is kept.
pub(crate) fn manifest_path(work: &Path) -> PathBuf {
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
    /// Requests sent to the client so far, by anyone: the pull's round trips (P5).
    fn requests(&self) -> u64 {
        0
    }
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
    /// Requests the pull sent to the client.
    pub round_trips: u64,
    /// Stopped by a signal, with this many files not pulled or removals held.
    pub stopped: Option<u64>,
}

impl Counts {
    pub fn list(&self) -> [(&'static str, u64); 7] {
        [
            ("pull_sent", self.sent),
            ("pull_bytes", self.bytes),
            ("pull_unchanged", self.unchanged),
            ("pull_removed", self.removed),
            ("pull_left", self.left),
            ("pull_failed", self.failed),
            ("pull_round_trips", self.round_trips),
        ]
    }
}

/// The manifest: what came back, by path relative to the tree root.
pub type Manifest = BTreeMap<Vec<u8>, Entry>;

/// Pulls what `rules` name from the output directories under `work` into `client`, removes
/// local copies of pulled files the build removed, and keeps the manifest. `dropped`: host
/// copies the overlay mode's start dropped because the local file changed (overlay-mode V6);
/// their local copies are not acola's any more. Problems go to `warn`; none stops the pull.
pub fn pull(
    work: &Path,
    rules: &PullRules,
    dropped: &[Vec<u8>],
    client: &mut dyn Client,
    warn: &mut dyn FnMut(String),
) -> Counts {
    pull_until(work, rules, dropped, client, warn, &|| false)
}

/// `pull` that ends between files once `stop` says so (a Ctrl-C): the files left and the
/// removals wait for the next build, their manifest entries kept.
pub fn pull_until(
    work: &Path,
    rules: &PullRules,
    dropped: &[Vec<u8>],
    client: &mut dyn Client,
    warn: &mut dyn FnMut(String),
    stop: &dyn Fn() -> bool,
) -> Counts {
    let path = manifest_path(work);
    let mut old = read_manifest(&path).unwrap_or_default();
    old.retain(|rel, _| !dropped.contains(rel));
    let requests = client.requests();
    let mut found = Vec::new();
    for dir in rules.dirs() {
        scan(work, rules, dir, &mut found, warn);
    }
    // Files kept by file globs, outside output directories (P8): the scan from the root skips
    // the output directories.
    if rules.has_globs() {
        scan(work, rules, Path::new(""), &mut found, warn);
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    let mut counts = Counts::default();
    let mut new = Manifest::new();
    let total = found.len();
    for (i, (rel, entry)) in found.into_iter().enumerate() {
        if stop() {
            counts.stopped = Some((total - i) as u64);
            break;
        }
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
        match removed(work, rules, client, rel, entry, stop) {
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
            Ok(Gone::Held) => {
                *counts.stopped.get_or_insert(0) += 1;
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
    counts.round_trips = client.requests() - requests;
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

/// Adds the pulled files under `dir`, an output directory or the tree root (for files kept by
/// file globs), to `found`; one that cannot be read is left out, with a warning. An output
/// directory inside it is scanned on its own.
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
    /// To remove, but a signal came: kept in the manifest for the next build.
    Held,
}

/// A file pulled before and not pulled now: removed locally when the build removed it, it would
/// still be pulled, and the local copy is the one that came back.
fn removed(
    work: &Path,
    rules: &PullRules,
    client: &mut dyn Client,
    rel: &[u8],
    entry: &Entry,
    stop: &dyn Fn() -> bool,
) -> io::Result<Gone> {
    let path = path_of(rel);
    // Kept by a file glob, which applies only in the overlay mode: not this session's to judge.
    if rules.dir_of(path).is_none() && !rules.has_globs() {
        return Ok(Gone::Kept);
    }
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
    if stop() {
        return Ok(Gone::Held);
    }
    client.remove(rel)?;
    Ok(Gone::Removed)
}

/// One line per entry: `F mode size mtime path` or `L target path`, paths and targets in hex.
fn read_manifest(path: &Path) -> io::Result<Manifest> {
    parse_manifest(&fs::read_to_string(path)?)
}

pub(crate) fn parse_manifest(text: &str) -> io::Result<Manifest> {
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

/// Whether the client's file of `size` and `mtime` at `rel` is the copy a pull left there.
pub(crate) fn pulled_as(m: &Manifest, rel: &[u8], size: u64, mtime: i64) -> bool {
    matches!(m.get(rel), Some(Entry::File { size: s, mtime: t, .. }) if *s == size && *t == mtime)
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

#[cfg(test)]
mod tests;
