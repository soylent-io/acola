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
use std::path::{Path, PathBuf};

use acola_proto::{Kind, hex, unhex_bytes};
use acola_tools::PullRules;

use crate::fs::Attr;
use crate::hostfile::HostFile;
use crate::overlay::{Disk, RealDisk, is_below, is_union_whiteout, join, not_found_ok, prefixes};
use crate::stream::{self, Offer, Stamp};

/// The host's copy of `rel`, a path in an in-tree output directory: in the upper layer, in
/// either mode (overlay-mode V12).
fn host_file<'a>(work: &Path, rel: &'a [u8]) -> HostFile<'a> {
    HostFile::new(work.join(crate::overlay::UPPER), rel)
}

/// Where the tree's manifest is kept.
pub(crate) fn manifest_path(work: &Path) -> PathBuf {
    work.join("pull/manifest")
}

/// What was streamed since the manifest was written, in its format: written before a file goes,
/// so an interrupted build's are known too.
pub(crate) fn streamed_path(work: &Path) -> PathBuf {
    work.join("pull/streamed")
}

/// Left while results that no session marker covers are not all back: those of a build of a
/// commit, and of a pull cut short.
pub(crate) fn unsent_path(work: &Path) -> PathBuf {
    work.join("pull/unsent")
}

/// Leaves or removes [`unsent_path`].
pub(crate) fn set_unsent(work: &Path, unsent: bool) -> io::Result<()> {
    let p = unsent_path(work);
    if unsent {
        fs::create_dir_all(work.join("pull"))?;
        return fs::write(p, "");
    }
    not_found_ok(fs::remove_file(p))
}

/// The versions of each file that may have come back, oldest first: one logged may not have
/// reached the client.
pub(crate) type Versions = BTreeMap<Vec<u8>, Vec<Entry>>;

/// What came back to the client, as the host state `work` on `disk` says.
pub(crate) fn known(disk: &dyn Disk, work: &Path) -> io::Result<Versions> {
    let m = (disk.read(&manifest_path(work))?)
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| parse_manifest(&t).ok())
        .unwrap_or_default();
    let mut all: Versions = m.into_iter().map(|(rel, e)| (rel, vec![e])).collect();
    for (rel, more) in parse_streamed(&disk.read(&streamed_path(work))?.unwrap_or_default()) {
        all.entry(rel).or_default().extend(more);
    }
    Ok(all)
}

/// The whole lines of `text`: a power loss may have torn the last one of a session.
fn parse_streamed(text: &[u8]) -> Versions {
    let mut all = Versions::new();
    let lines = text
        .split_inclusive(|&b| b == b'\n')
        .filter(|l| l.ends_with(b"\n"))
        .filter_map(|l| parse_manifest(std::str::from_utf8(l).ok()?).ok());
    for (rel, e) in lines.flatten() {
        all.entry(rel).or_default().push(e);
    }
    all
}

/// The pulls of this session's build while it ran (P4).
#[derive(Debug, Default)]
pub struct Streamed {
    work: PathBuf,
    /// Each file as it was sent, with its ctime then; none once it may have changed since.
    files: BTreeMap<Vec<u8>, (Entry, Option<i64>)>,
    /// Files [`Streamed::remove_gone`] removed.
    removed: u64,
}

impl Streamed {
    pub fn new(work: &Path) -> Streamed {
        Streamed {
            work: work.to_path_buf(),
            files: BTreeMap::new(),
            removed: 0,
        }
    }

    /// After the build, before the copy-back: removes the files streamed outside output
    /// directories that the build has removed since, so the directories made for them can go.
    /// What fails or is changed here is left to the pull, which reports it.
    pub fn remove_gone(
        &mut self,
        rules: &PullRules,
        client: &mut dyn Client,
        stop: &dyn Fn() -> bool,
    ) {
        let scope = Outputs {
            streamed: self,
            rules,
        };
        let gone = (self.files.iter())
            .filter(|(rel, _)| rules.dir_of(path_of(rel)).is_none())
            .filter(|(rel, (entry, _))| {
                matches!(removed(&scope, client, rel, entry, stop), Ok(Gone::Removed))
            })
            .count();
        self.removed += gone as u64;
    }

    /// Sends the `files` that `rules` name and the client lacks, until `room` bytes go or `stop`.
    /// Everything else is the end scan's. `busy` as [`stream::Watcher::busy`].
    pub fn stream(
        &mut self,
        rules: &PullRules,
        client: &mut dyn Client,
        files: &[Vec<u8>],
        busy: &dyn Fn(&[u8]) -> bool,
        mut room: u64,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Vec<Offer>> {
        let mut offers = vec![Offer::Again; files.len()];
        let mut ready = Vec::new();
        let mut lines = Vec::new();
        for (rel, offer) in files.iter().zip(&mut offers) {
            if room == 0 || stop() {
                break;
            }
            match self.streamable(rules, client, rel) {
                Ok(stamp) => {
                    write_line(&mut lines, rel, &Entry::file(&stamp))?;
                    room = room.saturating_sub(stamp.size.max(1));
                    ready.push((rel, offer, stamp));
                }
                Err(o) => *offer = o,
            }
        }
        append_lines(&streamed_path(&self.work), lines)?;
        for (rel, offer, stamp) in ready {
            if stop() {
                break;
            }
            // After its stamp, which a write from now on changes.
            if busy(rel) {
                continue;
            }
            match client.stream(rel, &host_file(&self.work, rel), &stamp, stop) {
                Ok(true) => {
                    let sent = (Entry::file(&stamp), Some(stamp.ctime));
                    self.files.insert(rel.clone(), sent);
                    *offer = Offer::Sent;
                }
                Ok(false) => {}
                Err(e) => *offer = e.into(),
            }
        }
        Ok(offers)
    }

    /// The host file at `rel`, when it can be streamed.
    fn streamable(
        &self,
        rules: &PullRules,
        client: &mut dyn Client,
        rel: &[u8],
    ) -> Result<Stamp, Offer> {
        let again = self.files.contains_key(rel);
        if again {
            stream::answered(client, rel)?;
        }
        let host = host_file(&self.work, rel);
        let m = host.meta()?;
        let stamp = Stamp::of(&m);
        let entry = Entry::file(&stamp);
        if !m.is_file()
            || !rules.pulls(path_of(rel), entry.executable())
            || (stamp.size == 0 && is_union_whiteout(&host.path()))
        {
            return Err(Offer::Left);
        }
        let seen = client.stat(rel)?;
        if seen.as_ref().is_some_and(|s| s.kind != Kind::File)
            || (!again && has(client, rel, seen.as_ref(), &entry)?)
            || client.held(rel)?
        {
            return Err(Offer::Left);
        }
        Ok(stamp)
    }

    /// The build changed `rel`, or may have, since it was streamed.
    pub fn unsent(&mut self, rel: &[u8]) {
        if let Some((_, ctime)) = self.files.get_mut(rel) {
            *ctime = None;
        }
    }

    pub fn unsent_all(&mut self) {
        for (_, ctime) in self.files.values_mut() {
            *ctime = None;
        }
    }

    /// Whether `rel` was streamed, and as it is now.
    fn state(&self, rel: &[u8]) -> Option<bool> {
        let (_, ctime) = self.files.get(rel)?;
        let now = host_file(&self.work, rel)
            .meta()
            .map(|m| Stamp::of(&m).ctime);
        Some(ctime.is_some_and(|c| now.is_ok_and(|n| n == c)))
    }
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
    /// The file or symlink `e`, of type `t`; none for other kinds.
    pub(crate) fn of(e: &fs::DirEntry, t: fs::FileType) -> io::Result<Option<Entry>> {
        Ok(Some(if t.is_symlink() {
            Entry::Symlink(fs::read_link(e.path())?.into_os_string().into_vec())
        } else if t.is_file() {
            Entry::file(&Stamp::of(&e.metadata()?))
        } else {
            return Ok(None);
        }))
    }

    fn file(s: &Stamp) -> Entry {
        Entry::File {
            mode: s.mode,
            size: s.size,
            mtime: s.mtime,
        }
    }

    pub(crate) fn executable(&self) -> bool {
        matches!(self, Entry::File { mode, .. } if mode & 0o111 != 0)
    }
}

/// The client's tree, through the agent's file system. Paths are relative to the tree root.
pub trait Client: stream::Client {
    /// What is at `rel`; None when nothing is, or a directory above it is missing.
    fn stat(&mut self, rel: &[u8]) -> io::Result<Option<Attr>>;
    fn link_target(&mut self, rel: &[u8]) -> io::Result<Vec<u8>>;
    /// Writes the host file's content, mode and mtime to `rel`, making missing directories
    /// above it.
    fn put_file(&mut self, rel: &[u8], host: &HostFile, mode: u32, mtime: i64) -> io::Result<()>;
    /// Makes `rel` a symlink to `target`, making missing directories above it.
    fn put_symlink(&mut self, rel: &[u8], target: &[u8]) -> io::Result<()>;
    /// Removes the file or symlink at `rel`.
    fn remove(&mut self, rel: &[u8]) -> io::Result<()>;
    /// Removes the directory `rel` if no more than directories are in it; false when it stays.
    fn remove_empty_tree(&mut self, rel: &[u8]) -> io::Result<bool>;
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
    /// Changed locally, and the build wrote it again: kept, the build's version beside it.
    pub aside: u64,
    /// Not read on the host, not sent or not removed: acola exits 70.
    pub failed: u64,
    /// Requests the pull sent to the client.
    pub round_trips: u64,
    /// Stopped by a signal, with this many files not pulled or removals held.
    pub stopped: Option<u64>,
}

impl Counts {
    /// Nothing is left to come back.
    pub fn complete(&self) -> bool {
        self.failed == 0 && self.stopped.is_none()
    }

    pub fn list(&self) -> [(&'static str, u64); 8] {
        [
            ("pull_sent", self.sent),
            ("pull_bytes", self.bytes),
            ("pull_unchanged", self.unchanged),
            ("pull_removed", self.removed),
            ("pull_left", self.left),
            ("pull_aside", self.aside),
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
    let streamed = Streamed::new(work);
    pull_until(&streamed, rules, dropped, client, warn, &|| false)
}

/// `pull` after what was `streamed` while the build ran; it ends between files once `stop` says so (a Ctrl-C): the files left and the
/// removals wait for the next build, their manifest entries kept.
pub fn pull_until(
    streamed: &Streamed,
    rules: &PullRules,
    dropped: &[Vec<u8>],
    client: &mut dyn Client,
    warn: &mut dyn FnMut(String),
    stop: &dyn Fn() -> bool,
) -> Counts {
    let work = &streamed.work;
    let mut found = Vec::new();
    let mut unread = 0;
    let mut missed = |w| {
        unread += 1;
        warn(w);
    };
    for dir in rules.dirs() {
        scan(work, rules, dir, &mut found, &mut missed);
    }
    // Files kept by file globs, outside output directories (P8): the scan from the root skips
    // the output directories.
    if rules.has_globs() {
        scan(work, rules, Path::new(""), &mut found, &mut missed);
    }
    let scope = Outputs { streamed, rules };
    let mut counts = sync(
        &scope,
        Record {
            manifest: &manifest_path(work),
            log: &streamed_path(work),
        },
        found,
        dropped,
        client,
        warn,
        stop,
    );
    counts.failed += unread;
    counts.removed += streamed.removed;
    counts
}

/// Where the files of a sync are on the host, and what a file that came back before and is not
/// found now means.
pub(crate) trait Scope {
    /// The host's copy of `rel`.
    fn host<'r>(&self, rel: &'r [u8]) -> HostFile<'r>;
    /// A file that came back before and was not found now: none when it is removed locally if
    /// it is gone from the host and the local copy is the one that came back.
    fn gone(&self, rel: &Path, entry: &Entry) -> Option<Gone>;
    /// What a file still on the host and not found now is.
    fn still_there(&self) -> Gone;
    /// The directory `rel` is in, when a removal may leave it empty to remove.
    fn parent_below(&self, rel: &Path) -> Option<PathBuf>;
    /// A local file that is not the copy that came back is kept, the build's beside it.
    fn guards_local(&self) -> bool;
    /// What was sent while the build ran.
    fn streamed(&self) -> Option<&Streamed> {
        None
    }
}

/// The output directories of a tree (pull-files).
struct Outputs<'a> {
    streamed: &'a Streamed,
    rules: &'a PullRules,
}

impl Scope for Outputs<'_> {
    fn host<'r>(&self, rel: &'r [u8]) -> HostFile<'r> {
        host_file(&self.streamed.work, rel)
    }
    fn gone(&self, rel: &Path, entry: &Entry) -> Option<Gone> {
        // Kept by a file glob, which applies only in the overlay mode: not this session's to
        // judge.
        if self.rules.dir_of(rel).is_none() && !self.rules.has_globs() {
            return Some(Gone::Kept);
        }
        // No longer pulled: the local copy is the user's now.
        if !self.rules.pulls(rel, entry.executable()) {
            return Some(Gone::Forgotten);
        }
        // Not looked at: see `scan`.
        let dir = self.rules.dir_of(rel)?.as_os_str().as_bytes();
        self.host(dir).behind_symlink().then_some(Gone::Kept)
    }
    fn still_there(&self) -> Gone {
        // Still on the host, or not known to be gone.
        Gone::Kept
    }
    fn parent_below(&self, rel: &Path) -> Option<PathBuf> {
        parent_below(self.rules, rel)
    }
    fn guards_local(&self) -> bool {
        false
    }
    fn streamed(&self) -> Option<&Streamed> {
        Some(self.streamed)
    }
}

/// The checkout of a commit (change git-source G5): what the walk found comes back; a file
/// that is no longer a result while still on the host is the user's now.
pub(crate) struct Checkout<'a> {
    pub dir: &'a Path,
}

impl Scope for Checkout<'_> {
    fn host<'r>(&self, rel: &'r [u8]) -> HostFile<'r> {
        HostFile::new(self.dir, rel)
    }
    fn gone(&self, _: &Path, _: &Entry) -> Option<Gone> {
        None
    }
    fn still_there(&self) -> Gone {
        Gone::Forgotten
    }
    fn parent_below(&self, rel: &Path) -> Option<PathBuf> {
        rel.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
    }
    fn guards_local(&self) -> bool {
        true
    }
}

/// The name a build's version of `rel` takes when the local file is kept.
pub(crate) fn aside(rel: &[u8]) -> Vec<u8> {
    [rel, b".acola-build"].concat()
}

/// The files that say what came back.
pub(crate) struct Record<'a> {
    pub manifest: &'a Path,
    /// The versions the client may have beside those of the manifest. Where local files are
    /// guarded, [`sync`] adds to it before it sends, and it stays until the client has confirmed
    /// the results; else [`sync`] puts it into the manifest.
    pub log: &'a Path,
}

/// Sends `found` to `client` unless it has it, removes local copies of files that came back
/// before and are gone, and keeps the manifest of `record`. `dropped`: entries that are not
/// acola's any more (overlay-mode V6). Problems go to `warn`; none stops the sync. Ends between
/// files once `stop` says so.
pub(crate) fn sync(
    scope: &dyn Scope,
    record: Record,
    mut found: Vec<(Vec<u8>, Entry)>,
    dropped: &[Vec<u8>],
    client: &mut dyn Client,
    warn: &mut dyn FnMut(String),
    stop: &dyn Fn() -> bool,
) -> Counts {
    let Record { manifest, log } = record;
    let mut old = read_manifest(manifest).unwrap_or_default();
    let guards = scope.guards_local();
    let read_log = || RealDisk.read(log).ok().flatten();
    let logged = read_log();
    // Else the manifest on disk is `old`.
    let merged = logged.is_some();
    let requests = client.requests();
    for (rel, versions) in parse_streamed(logged.as_deref().unwrap_or_default()) {
        if (scope.streamed()).is_some_and(|s| s.files.contains_key(&rel)) {
            continue;
        }
        // The one the client has: the last may not have reached it.
        let seen = client.stat(&rel).ok().flatten();
        let mut all = old.remove(&rel).into_iter().chain(versions).rev();
        let last = all.next();
        let here = (last.iter().cloned().chain(all))
            .find(|e| has(client, &rel, seen.as_ref(), e).unwrap_or(false));
        // A guarded file that is none of them is the user's.
        old.extend(here.or(last.filter(|_| !guards)).map(|e| (rel, e)));
    }
    old.retain(|rel, _| !dropped.contains(rel));
    for (rel, (entry, _)) in scope.streamed().iter().flat_map(|s| &s.files) {
        old.insert(rel.clone(), entry.clone());
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    if guards && let Err(e) = log_changes(log, &old, &found) {
        warn(format!("pull: {}: {e}", log.display()));
    }
    // What takes the place of a directory files came back in goes after their removal; what has
    // a directory in its place now is removed before the files in that.
    let (later, found): (Vec<_>, Vec<_>) = found.into_iter().partition(|(rel, _)| {
        (old.range(join(rel, b"")..).next()).is_some_and(|(k, _)| is_below(k, rel))
    });
    let (first, rest): (Vec<_>, Vec<_>) = old.iter().partition(|(rel, _)| {
        let i = found.partition_point(|(f, _)| f < &join(rel, b""));
        found.get(i).is_some_and(|(f, _)| is_below(f, rel))
    });
    let mut run = Sync {
        scope,
        old: &old,
        client,
        warn,
        stop,
        places: later.iter().map(|(rel, _)| rel.clone()).collect(),
        new: Manifest::new(),
        counts: Counts::default(),
    };
    run.remove(first);
    run.put(found);
    run.remove(rest);
    run.put(later);
    let Sync {
        new,
        mut counts,
        client,
        warn,
        ..
    } = run;
    if (merged || new != old)
        && let Err(e) = write_manifest(manifest, &new)
    {
        warn(format!("pull: {}: {e}", manifest.display()));
    } else if merged && !guards && read_log() == logged {
        // The manifest has it all now. Else a session beside this one added to it.
        let _ = fs::remove_file(log);
    }
    counts.round_trips = client.requests() - requests;
    counts
}

/// Adds to `log` what a sync of `found`, sorted, after `old` changes on the client, with what it
/// has now.
fn log_changes(log: &Path, old: &Manifest, found: &[(Vec<u8>, Entry)]) -> io::Result<()> {
    let sent = |rel: &Vec<u8>| {
        let i = found.binary_search_by(|(r, _)| r.cmp(rel)).ok()?;
        Some(&found[i].1)
    };
    let mut lines = Vec::new();
    for (rel, e) in old.iter().filter(|(rel, e)| sent(rel) != Some(*e)) {
        write_line(&mut lines, rel, e)?;
    }
    for (rel, e) in found.iter().filter(|(rel, e)| old.get(rel) != Some(e)) {
        write_line(&mut lines, rel, e)?;
    }
    append_lines(log, lines)
}

/// Adds `lines` to `log`, unless there are none.
fn append_lines(log: &Path, mut lines: Vec<u8>) -> io::Result<()> {
    if lines.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(log.parent().unwrap_or(Path::new(".")))?;
    // A line of its own, should the last one be torn.
    lines.insert(0, b'\n');
    RealDisk.append(log, &lines)
}

/// A sync under way.
struct Sync<'s> {
    scope: &'s dyn Scope,
    /// What came back before.
    old: &'s Manifest,
    client: &'s mut dyn Client,
    warn: &'s mut dyn FnMut(String),
    stop: &'s dyn Fn() -> bool,
    /// Where files came back in a directory and something else is now.
    places: BTreeSet<Vec<u8>>,
    new: Manifest,
    counts: Counts,
}

impl Sync<'_> {
    fn put(&mut self, found: Vec<(Vec<u8>, Entry)>) {
        let total = found.len();
        let mut found = found.into_iter().enumerate();
        while let Some((i, (rel, entry))) = found.next() {
            if (self.stop)() {
                *self.counts.stopped.get_or_insert(0) += (total - i) as u64;
                self.unsent(&rel);
                found.for_each(|(_, (rel, _))| self.unsent(&rel));
                break;
            }
            let old = self.old.get(&rel);
            let counts = &mut self.counts;
            match put(
                self.scope,
                self.client,
                &rel,
                &entry,
                old,
                counts,
                self.warn,
            ) {
                Ok(()) => {
                    self.new.insert(rel, entry);
                }
                Err(e) => {
                    self.failed(&rel, e);
                    self.unsent(&rel);
                }
            }
        }
    }

    /// `rel` was found but not sent: what came back before still counts.
    fn unsent(&mut self, rel: &[u8]) {
        if let Some(e) = self.old.get(rel) {
            self.new.insert(rel.to_vec(), e.clone());
        }
    }

    fn failed(&mut self, rel: &[u8], e: io::Error) {
        self.counts.failed += 1;
        (self.warn)(format!("pull: {}: {e}", show(rel)));
    }

    /// Removes those of `gone`, entries of `old`, that did not come back again and are gone from
    /// the host, and the directories that leaves empty.
    fn remove(&mut self, gone: Vec<(&Vec<u8>, &Entry)>) {
        let mut emptied = BTreeSet::new();
        for (rel, entry) in gone {
            if self.new.contains_key(rel) {
                continue;
            }
            let keep = match removed(self.scope, self.client, rel, entry, self.stop) {
                Ok(Gone::Removed) => {
                    self.counts.removed += 1;
                    emptied.extend(self.parent(path_of(rel)));
                    false
                }
                Ok(Gone::Absent) => {
                    emptied.extend(self.parent(path_of(rel)));
                    false
                }
                Ok(Gone::Left) => {
                    self.counts.left += 1;
                    (self.warn)(format!(
                        "pull: {} was removed by the build and changed here: kept",
                        show(rel)
                    ));
                    false
                }
                Ok(Gone::Forgotten) => false,
                Ok(Gone::Kept) => true,
                Ok(Gone::Held) => {
                    *self.counts.stopped.get_or_insert(0) += 1;
                    true
                }
                Err(e) => {
                    // The next build tries again.
                    self.failed(rel, e);
                    true
                }
            };
            if keep {
                self.new.insert(rel.clone(), entry.clone());
            }
        }
        // Deepest first: a directory sorts after the directories above it.
        while let Some(d) = emptied.pop_last() {
            match self.client.remove_dir_if_empty(d.as_os_str().as_bytes()) {
                Ok(true) => emptied.extend(self.parent(&d)),
                // Gone here already.
                Ok(false) if matches!(self.client.stat(d.as_os_str().as_bytes()), Ok(None)) => {
                    emptied.extend(self.parent(&d));
                }
                Ok(false) => {}
                Err(e) => (self.warn)(format!("pull: {}: {e}", d.display())),
            }
        }
    }

    /// The directory `rel` is in, when it goes once it is empty.
    fn parent(&self, rel: &Path) -> Option<PathBuf> {
        let needed = |d: &&Path| {
            let d = d.as_os_str().as_bytes();
            prefixes(d).any(|p| self.places.contains(p))
        };
        (self.scope.parent_below(rel))
            .or_else(|| rel.parent().filter(needed).map(Path::to_path_buf))
    }
}

fn show(rel: &[u8]) -> String {
    String::from_utf8_lossy(rel).into_owned()
}

pub(crate) fn path_of(rel: &[u8]) -> &Path {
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
    let root = host_file(work, dir.as_os_str().as_bytes());
    if !rules.reaches(dir) {
        return;
    }
    if root.behind_symlink() {
        let dir = dir.display();
        return warn(format!("pull: {dir}: a symlink on the host: not followed"));
    }
    if !root.meta().is_ok_and(|m| m.is_dir()) {
        return;
    }
    let mut stack = vec![(dir.to_path_buf(), root.path())];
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
    let own = || rules.dirs().any(|d| d == rel);
    if t.is_dir() {
        return Ok((!own() && rules.reaches(rel)).then(|| Found::Dir(e.path())));
    }
    let Some(entry) = Entry::of(&e, t)? else {
        return Ok(None);
    };
    let own_link = || t.is_symlink() && own();
    let whiteout = || matches!(entry, Entry::File { size: 0, .. }) && is_union_whiteout(&e.path());
    Ok(
        (rules.pulls(rel, entry.executable()) && !own_link() && !whiteout())
            .then_some(Found::File(entry)),
    )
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

/// Sends `entry` to `rel` unless the client has it. Where `scope` guards local files, one
/// that is not `old`, the copy that came back before, stays and the build's goes beside it,
/// once.
fn put(
    scope: &dyn Scope,
    client: &mut dyn Client,
    rel: &[u8],
    entry: &Entry,
    old: Option<&Entry>,
    counts: &mut Counts,
    warn: &mut dyn FnMut(String),
) -> io::Result<()> {
    let mut seen = client.stat(rel)?;
    // Left of a directory that came back: only files hold the place.
    if seen.as_ref().is_some_and(|s| s.kind == Kind::Dir) && client.remove_empty_tree(rel)? {
        seen = None;
    }
    let streamed = (scope.streamed()).and_then(|s| s.state(rel));
    // One rewritten since goes again, whatever its size and mtime.
    if streamed != Some(false) && has(client, rel, seen.as_ref(), entry)? {
        match (streamed, entry) {
            (Some(_), Entry::File { size, .. }) => {
                counts.sent += 1;
                counts.bytes += size;
            }
            _ => counts.unchanged += 1,
        }
        return Ok(());
    }
    // The client did not take the one streamed: its file changed during the build, and stays.
    let mut kept = streamed == Some(false) && !client.wait_taken(rel)?;
    if scope.guards_local() && seen.is_some() {
        let ours = match old {
            Some(o) => has(client, rel, seen.as_ref(), o)?,
            None => false,
        };
        if !ours && old == Some(entry) {
            counts.unchanged += 1;
            return Ok(());
        }
        kept |= !ours;
    }
    let mut target = rel.to_vec();
    if kept {
        target = aside(rel);
        counts.aside += 1;
        warn(format!(
            "{}: changed here; kept; the build's version is in {}",
            show(rel),
            show(&target)
        ));
    }
    match entry {
        Entry::File { mode, size, mtime } => {
            client.put_file(&target, &scope.host(rel), *mode, *mtime)?;
            counts.bytes += size;
        }
        Entry::Symlink(target_path) => client.put_symlink(&target, target_path)?,
    }
    counts.sent += 1;
    Ok(())
}

pub(crate) enum Gone {
    Removed,
    /// From here too.
    Absent,
    Left,
    /// Not acola's to remove any more: dropped from the manifest only.
    Forgotten,
    /// Still on the host and pulled, but not pulled this time (an error): kept in the manifest.
    Kept,
    /// To remove, but a signal came: kept in the manifest for the next build.
    Held,
}

/// A file that came back before and not now: removed locally when the scope says so, it is
/// gone from the host, and the local copy is the one that came back.
fn removed(
    scope: &dyn Scope,
    client: &mut dyn Client,
    rel: &[u8],
    entry: &Entry,
    stop: &dyn Fn() -> bool,
) -> io::Result<Gone> {
    let path = path_of(rel);
    if let Some(g) = scope.gone(path, entry) {
        return Ok(g);
    }
    let dir = match scope.host(rel).meta() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        // Only files and symlinks come back.
        Ok(m) if m.is_dir() => true,
        _ => return Ok(scope.still_there()),
    };
    let Some(seen) = client.stat(rel)? else {
        return Ok(Gone::Absent);
    };
    if dir && seen.kind == Kind::Dir {
        return Ok(Gone::Forgotten);
    }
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

/// Whether the client's file of `size` and `mtime` at `rel` is a copy a pull left there.
pub(crate) fn pulled_as(all: &Versions, rel: &[u8], size: u64, mtime: i64) -> bool {
    (all.get(rel).into_iter().flatten())
        .any(|e| matches!(e, Entry::File { size: s, mtime: t, .. } if *s == size && *t == mtime))
}

fn write_line(f: &mut impl Write, rel: &[u8], e: &Entry) -> io::Result<()> {
    match e {
        Entry::File { mode, size, mtime } => writeln!(f, "F {mode} {size} {mtime} {}", hex(rel)),
        Entry::Symlink(t) => writeln!(f, "L {} {}", hex(t), hex(rel)),
    }
}

fn write_manifest(path: &Path, m: &Manifest) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    // Sessions of one tree side by side (D23) each write their own.
    let tmp = dir.join(format!("manifest.{}.tmp", std::process::id()));
    let mut f = io::BufWriter::new(fs::File::create(&tmp)?);
    for (rel, e) in m {
        write_line(&mut f, rel, e)?;
    }
    f.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
pub(crate) mod tests;
