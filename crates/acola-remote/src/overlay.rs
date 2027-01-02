//! The overlay mode's host state (change overlay-mode): one upper directory for both modes
//! (V12), session markers holding the boot id (V7), the journal of base versions (V4, V5), the
//! scan of the upper layer with its verdicts (V3, V6), and the removal after a confirmed
//! copy-back. Disk access goes through [`Disk`], so tests can drop unsynced writes.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::hostfile::HostFile;
use crate::stream::{self, Offer, Stamp};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

/// Below the tree's host directory: host outputs at their tree paths, in both modes; the
/// overlay's `upperdir`.
pub const UPPER: &str = "upper";

/// Where a tree keeps the mode's state, below `~/.acola/work/<tree id>/`.
#[derive(Debug, Clone)]
pub struct Paths {
    pub work: PathBuf,
}

impl Paths {
    /// [`UPPER`].
    pub fn upper(&self) -> PathBuf {
        self.work.join(UPPER)
    }
    /// The overlay's `workdir`.
    pub fn ovl_work(&self) -> PathBuf {
        self.work.join("ovl-work")
    }
    pub fn state(&self) -> PathBuf {
        self.work.join("overlay")
    }
    pub fn journal(&self) -> PathBuf {
        self.state().join("journal")
    }
    /// Exclusive for a session in the mode, shared for a plain one (V8).
    pub fn lock(&self) -> PathBuf {
        self.state().join("lock")
    }
    /// Held by a session in the mode while it waits for the lock: plain ones queue behind it.
    pub fn turn(&self) -> PathBuf {
        self.state().join("turn")
    }
    /// The client's versions of kept files it has too, at the last start (V6).
    pub fn kept(&self) -> PathBuf {
        self.state().join("kept")
    }
    /// Written by the namespace script: `overlay` or `plain`, the mode the build got.
    pub fn mounted(&self) -> PathBuf {
        self.state().join("mounted")
    }
    fn in_upper(&self, rel: &[u8]) -> PathBuf {
        self.upper().join(OsStr::from_bytes(rel))
    }
    fn result<'r>(&self, rel: &'r [u8]) -> HostFile<'r> {
        HostFile::new(self.upper(), rel)
    }
}

/// What stays on the host: output directories and file globs (V2).
#[derive(Debug, Clone)]
pub struct Keep {
    dirs: Vec<Vec<u8>>,
    globs: GlobSet,
}

impl Keep {
    pub fn new(dirs: &[Vec<u8>], globs: &[Vec<u8>]) -> Result<Keep, String> {
        let mut b = GlobSetBuilder::new();
        for g in globs {
            let g = std::str::from_utf8(g).map_err(|e| e.to_string())?;
            let glob = GlobBuilder::new(g)
                .literal_separator(true)
                .build()
                .map_err(|e| format!("pattern `{g}`: {e}"))?;
            b.add(glob);
        }
        Ok(Keep {
            dirs: dirs.to_vec(),
            globs: b.build().map_err(|e| e.to_string())?,
        })
    }

    pub fn none() -> Keep {
        Keep {
            dirs: Vec::new(),
            globs: GlobSet::empty(),
        }
    }

    pub fn dirs(&self) -> &[Vec<u8>] {
        &self.dirs
    }

    /// Whether `rel` or a directory above it is a host output.
    pub fn kept(&self, rel: &[u8]) -> bool {
        self.in_kept_dir(rel)
            || prefixes(rel).any(|a| self.globs.is_match(Path::new(OsStr::from_bytes(a))))
    }

    /// Whether an output directory is below `rel`.
    fn above_kept_dir(&self, rel: &[u8]) -> bool {
        self.dirs.iter().any(|d| is_below(d, rel))
    }

    /// Whether `rel` is in an output directory (not a file glob).
    fn in_kept_dir(&self, rel: &[u8]) -> bool {
        prefixes(rel).any(|a| self.dirs.iter().any(|d| d == a))
    }
}

/// `a`, `a/b`, `a/b/c` for `a/b/c`.
pub(crate) fn prefixes(rel: &[u8]) -> impl Iterator<Item = &[u8]> {
    rel.iter()
        .enumerate()
        .filter(|&(_, &b)| b == b'/')
        .map(|(i, _)| &rel[..i])
        .chain(std::iter::once(rel))
}

/// Whether `rel` is below the directory `dir`.
pub(crate) fn is_below(rel: &[u8], dir: &[u8]) -> bool {
    rel.strip_prefix(dir)
        .is_some_and(|r| r.first() == Some(&b'/'))
}

/// `name` in the directory `dir`, both from the tree root.
pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        name.to_vec()
    } else {
        [dir, b"/", name].concat()
    }
}

/// An entry of the upper layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    /// A deletion (V3): a character device 0/0 on overlayfs, a `DT_WHT` entry on unionfs.
    Whiteout,
    /// Anything else (a FIFO, a socket, a device): it cannot come back.
    Other,
}

/// An upper entry's attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    pub kind: Kind,
    /// Permission bits.
    pub mode: u32,
    pub size: u64,
    /// Nanoseconds since the epoch.
    pub mtime: i64,
    /// Nanoseconds since the epoch; changes with every change, whatever the mtime is set to.
    pub ctime: i64,
    /// Device and inode, for hard links.
    pub id: (u64, u64),
    pub nlink: u64,
    /// A directory with `user.overlay.opaque` (overlayfs) or `UF_OPAQUE` (unionfs). In a scan
    /// also one below it, which has no mark of its own but hides the client's entries too.
    pub opaque: bool,
}

impl Meta {
    /// A whiteout's: it has no inode, so nothing else to tell.
    pub const WHITEOUT: Meta = Meta {
        kind: Kind::Whiteout,
        mode: 0,
        size: 0,
        mtime: 0,
        ctime: 0,
        id: (0, 0),
        nlink: 1,
        opaque: false,
    };

    fn stamp(&self) -> Stamp {
        Stamp {
            id: self.id,
            mode: self.mode,
            size: self.size,
            mtime: self.mtime,
            ctime: self.ctime,
        }
    }

    /// The version the client has once it took this file, whiteout or symlink to `target`.
    pub fn version(&self, target: &[u8]) -> Base {
        match self.kind {
            Kind::Whiteout => Base::Absent,
            Kind::Symlink => Base::link(target),
            Kind::File => Base::Present(Seen {
                kind: acola_proto::Kind::File,
                mode: self.mode,
                size: self.size,
                mtime: self.mtime,
            }),
            Kind::Dir | Kind::Other => Base::Unknown,
        }
    }
}

/// A directory entry; `whiteout` where the listing says so (unionfs).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entry {
    pub name: Vec<u8>,
    pub whiteout: bool,
}

/// A version of a client file, as the agent saw it; equal by kind, size and mtime.
#[derive(Debug, Clone, Copy)]
pub struct Seen {
    pub kind: acola_proto::Kind,
    /// Permission bits; not part of a version, nor in the journal.
    pub mode: u32,
    pub size: u64,
    pub mtime: i64,
}

impl PartialEq for Seen {
    fn eq(&self, o: &Seen) -> bool {
        (self.kind, self.size, self.mtime) == (o.kind, o.size, o.mtime)
    }
}

impl Eq for Seen {}

impl Seen {
    fn is_dir(&self) -> bool {
        self.kind == acola_proto::Kind::Dir
    }
}

/// What the client had at a path when the build changed it (V4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Base {
    Absent,
    Present(Seen),
    /// A symlink acola sent, by the hash of its target: its time is the client's own.
    Link([u8; 16]),
    Unknown,
}

impl Base {
    /// The link with `target`.
    fn link(target: &[u8]) -> Base {
        Base::Link(blake3::hash(target).as_bytes()[..16].try_into().unwrap())
    }

    /// Whether the client, with `now` at the path (a symlink to `target`), still has this
    /// version. One with an unknown base is unchanged only when absent.
    pub fn still(self, now: Option<Seen>, target: Option<&[u8]>) -> bool {
        match (self, now) {
            (Base::Absent | Base::Unknown, None) => true,
            (Base::Present(b), Some(n)) => b == n,
            (Base::Link(_), Some(_)) => target.is_some_and(|t| Base::link(t) == self),
            _ => false,
        }
    }
}

/// The versions the client may have at a path without a change of its own: the base, and what
/// a copy-back sent since, which an interrupt may have kept from the client (V4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bases {
    pub base: Base,
    pub sent: Option<Base>,
    /// What streaming sent before `sent`: a client that lost power may have gone back to it.
    pub prev: Option<Base>,
    /// Streaming made the client's entry, a file of this ctime in the upper layer, or a directory
    /// (0): one the build has removed since goes on the client too.
    pub streamed: Option<i64>,
}

impl From<Base> for Bases {
    fn from(base: Base) -> Bases {
        Bases {
            base,
            sent: None,
            prev: None,
            streamed: None,
        }
    }
}

impl Bases {
    fn still(self, now: Option<Seen>, target: Option<&[u8]>) -> bool {
        self.any(|b| b.still(now, target))
    }

    fn any(self, f: impl Fn(Base) -> bool) -> bool {
        f(self.base) || self.sent.is_some_and(&f) || self.prev.is_some_and(f)
    }

    /// Whether it is of something streaming made where the client had nothing.
    fn made(self) -> bool {
        self.streamed.is_some() && self.base == Base::Absent
    }

    /// Whether it is of a directory streaming made.
    fn made_dir(self) -> bool {
        self.streamed == MADE_DIR.streamed
    }

    /// Whether the client may have a directory there.
    fn has_dir(self) -> bool {
        self.any(|b| matches!(b, Base::Present(s) if s.is_dir()))
    }

    /// Whether it may have something else there: a file or a symlink.
    fn has_other(self) -> bool {
        self.any(|b| match b {
            Base::Present(s) => !s.is_dir(),
            Base::Link(_) => true,
            Base::Absent | Base::Unknown => false,
        })
    }
}

/// The bases of a directory streaming makes on the client.
const MADE_DIR: Bases = Bases {
    base: Base::Absent,
    sent: Some(Base::Absent),
    prev: None,
    streamed: Some(0),
};

/// No file's ctime: a streamed file that may have changed since.
const CHANGED: i64 = i64::MIN;

/// What happens to a pending upper entry (V6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The client still has the base: the entry comes back.
    Send,
    /// The client already has the entry: it only leaves the upper layer.
    Drop,
    /// The client changed it since: the local file stays, the build's goes beside it.
    Conflict,
}

/// V6's table: `still` says whether the client has a version known here, `same` whether it
/// already has the upper entry's content. With the content, only a mode the client lacks comes
/// back, whatever the base.
pub fn verdict(still: bool, same: bool, now: Option<Seen>, upper: &Meta) -> Verdict {
    if same {
        let mode = now.is_some_and(|n| upper.kind == Kind::File && n.mode != upper.mode);
        if mode { Verdict::Send } else { Verdict::Drop }
    } else if still {
        Verdict::Send
    } else {
        Verdict::Conflict
    }
}

/// The disk as the mode uses it: the real one, or a fake that loses what was not synced.
pub trait Disk {
    fn boot_id(&self) -> io::Result<String>;
    fn read(&self, p: &Path) -> io::Result<Option<Vec<u8>>>;
    /// Replaces `p` whole and durably.
    fn put(&self, p: &Path, data: &[u8]) -> io::Result<()>;
    /// Appends to `p` durably.
    fn append(&self, p: &Path, data: &[u8]) -> io::Result<()>;
    /// Removes a file or an empty directory; nothing there is no error.
    fn remove(&self, p: &Path) -> io::Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn mkdir_all(&self, p: &Path) -> io::Result<()>;
    fn read_link(&self, p: &Path) -> io::Result<Vec<u8>>;
    /// Removes `p` and everything below it, whatever its modes.
    fn remove_all(&self, p: &Path) -> io::Result<()>;
    /// The entries of `dir`; none for a directory that is not there.
    fn list(&self, dir: &Path) -> io::Result<Vec<Entry>>;
    fn meta(&self, p: &Path) -> io::Result<Option<Meta>>;
    /// The names in `dir`.
    fn names(&self, dir: &Path) -> io::Result<Vec<Vec<u8>>> {
        Ok(self.list(dir)?.into_iter().map(|e| e.name).collect())
    }
    /// The metadata of `e`, at `p`: a whiteout the listing named needs no lookup, which on
    /// unionfs would read its directory again (freebsd-overlay G2).
    fn entry_meta(&self, p: &Path, e: &Entry) -> io::Result<Option<Meta>> {
        if e.whiteout {
            Ok(Some(Meta::WHITEOUT))
        } else {
            self.meta(p)
        }
    }
    fn set_opaque(&self, dir: &Path, on: bool) -> io::Result<()>;
    /// Removes every whiteout below `dir`. unionfs leaves one for each removal, also in an
    /// opaque directory, where it hides nothing; overlayfs leaves none there, so on Linux this
    /// does nothing (change freebsd-overlay G3).
    fn clear_whiteouts(&self, dir: &Path) -> io::Result<()>;
    /// Makes every change below `p` so far durable (`syncfs`).
    fn sync(&self, p: &Path) -> io::Result<()>;
}

/// The client's side of a copy-back: the file system that journals results (`replay.rs`), or a
/// fake.
pub trait Client: stream::Client {
    /// The client's file at `rel` now; none when there is none.
    fn stat(&mut self, rel: &[u8]) -> io::Result<Option<Seen>>;
    /// The target of the client's symlink at `rel`.
    fn link_target(&mut self, rel: &[u8]) -> io::Result<Vec<u8>>;
    /// The entries of the client's directory at `rel`.
    fn list(&mut self, rel: &[u8]) -> io::Result<Vec<(Vec<u8>, Seen)>>;
    /// Copies the upper entry at `upper` (a file, a symlink or a whiteout) back to `rel`.
    fn put(&mut self, rel: &[u8], upper: &HostFile, meta: &Meta) -> io::Result<()>;
    /// Gives the client's file at `rel` the permission bits `mode`.
    fn chmod(&mut self, rel: &[u8], mode: u32) -> io::Result<()>;
    /// Gives `rel` the file just sent as `first`: a hard link.
    fn link(&mut self, rel: &[u8], first: &[u8]) -> io::Result<()>;
    /// Makes `rel` a directory with `mode`; with `only`, removes the local entries below it
    /// that `only` does not name (an opaque directory, V3).
    fn dir(&mut self, rel: &[u8], mode: u32, only: Option<&[Vec<u8>]>) -> io::Result<()>;
}

/// Whether the client has a directory at `rel`.
fn client_dir(client: &mut dyn Client, rel: &[u8]) -> io::Result<bool> {
    Ok(client.stat(rel)?.is_some_and(|s| s.is_dir()))
}

/// The target of the client's symlink at `rel`, where `now` is one.
fn target_of(
    client: &mut dyn Client,
    rel: &[u8],
    now: Option<Seen>,
) -> io::Result<Option<Vec<u8>>> {
    now.filter(|n| n.kind == acola_proto::Kind::Symlink)
        .map(|_| client.link_target(rel))
        .transpose()
}

/// An upper entry outside host outputs: a result not yet back on the client.
#[derive(Debug)]
pub struct Pending {
    pub rel: Vec<u8>,
    pub meta: Meta,
}

/// The journal (V5): base records, last one per path wins, then `confirmed` once the client
/// applied every result durably.
#[derive(Debug, Default, PartialEq)]
pub struct Journal {
    pub bases: BTreeMap<Vec<u8>, Bases>,
    pub confirmed: bool,
}

const REC_BASE: u8 = 1;
const REC_CONFIRMED: u8 = 2;

fn checksum(b: &[u8]) -> [u8; 4] {
    let h = blake3::hash(b);
    h.as_bytes()[..4].try_into().unwrap()
}

fn record(payload: &[u8]) -> Vec<u8> {
    let mut r = Vec::with_capacity(payload.len() + 8);
    r.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    r.extend_from_slice(&checksum(payload));
    r.extend_from_slice(payload);
    r
}

/// Before the parts of a record that an agent without streaming skips.
const STREAMED: u8 = 4;

/// `rel` with its base, then the version sent since if any, then what streaming adds.
fn base_record(rel: &[u8], bases: impl Into<Bases>) -> Vec<u8> {
    let bases = bases.into();
    let mut p = vec![REC_BASE];
    p.extend_from_slice(&(rel.len() as u32).to_le_bytes());
    p.extend_from_slice(rel);
    put_version(&mut p, bases.base);
    if let Some(sent) = bases.sent {
        put_version(&mut p, sent);
        if let Some(ctime) = bases.streamed {
            p.push(STREAMED);
            p.extend_from_slice(&ctime.to_le_bytes());
            if let Some(prev) = bases.prev {
                put_version(&mut p, prev);
            }
        }
    }
    record(&p)
}

fn put_version(p: &mut Vec<u8>, base: Base) {
    match base {
        Base::Absent => p.push(0),
        Base::Present(s) => {
            p.push(1);
            p.push(s.kind as u8);
            p.extend_from_slice(&s.size.to_le_bytes());
            p.extend_from_slice(&s.mtime.to_le_bytes());
        }
        Base::Unknown => p.push(2),
        Base::Link(target) => {
            p.push(3);
            p.extend_from_slice(&target);
        }
    }
}

impl Journal {
    /// The records of what is below the directory `dir`.
    fn below(&self, dir: &[u8]) -> impl Iterator<Item = (&Vec<u8>, &Bases)> {
        let prefix = join(dir, b"");
        self.bases
            .range(prefix.clone()..)
            .take_while(move |(rel, _)| rel.starts_with(&prefix))
    }

    /// Reads records up to the first torn or corrupt one, which a power loss may leave last.
    pub fn parse(mut b: &[u8]) -> Journal {
        let mut j = Journal::default();
        while b.len() >= 8 {
            let len = u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
            let Some(p) = b.get(8..8 + len) else { break };
            if checksum(p) != b[4..8] {
                break;
            }
            b = &b[8 + len..];
            match p.first() {
                Some(&REC_CONFIRMED) => j.confirmed = true,
                Some(&REC_BASE) => match parse_base(&p[1..]) {
                    Some((rel, bases)) => {
                        j.confirmed = false;
                        j.bases.insert(rel, bases);
                    }
                    None => break,
                },
                _ => break,
            }
        }
        j
    }
}

fn parse_base(p: &[u8]) -> Option<(Vec<u8>, Bases)> {
    let n = u32::from_le_bytes(p.get(..4)?.try_into().ok()?) as usize;
    let rel = p.get(4..4 + n)?.to_vec();
    let (base, rest) = take_version(&p[4 + n..])?;
    let mut bases = Bases::from(base);
    if !rest.is_empty() {
        let (sent, rest) = take_version(rest)?;
        bases.sent = Some(sent);
        if let Some(rest) = rest.strip_prefix(&[STREAMED]) {
            bases.streamed = Some(i64::from_le_bytes(rest.get(..8)?.try_into().ok()?));
            bases.prev = take_version(&rest[8..]).map(|(v, _)| v);
        }
    }
    Some((rel, bases))
}

/// The version at the start of `b`, and what follows it.
fn take_version(b: &[u8]) -> Option<(Base, &[u8])> {
    let (&tag, rest) = b.split_first()?;
    Some(match tag {
        0 => (Base::Absent, rest),
        1 => {
            let kind = kind_of(*rest.first()?)?;
            let size = u64::from_le_bytes(rest.get(1..9)?.try_into().ok()?);
            let mtime = i64::from_le_bytes(rest.get(9..17)?.try_into().ok()?);
            let seen = Seen {
                kind,
                mode: 0,
                size,
                mtime,
            };
            (Base::Present(seen), &rest[17..])
        }
        2 => (Base::Unknown, rest),
        3 => (Base::Link(rest.get(..16)?.try_into().ok()?), &rest[16..]),
        _ => return None,
    })
}

fn kind_of(b: u8) -> Option<acola_proto::Kind> {
    acola_proto::Kind::ALL
        .iter()
        .copied()
        .find(|k| *k as u8 == b)
}

fn show(rel: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(rel)
}

impl Report {
    /// Conflicts and client directories kept: what the build changed that did not come back.
    fn conflict_count(&self) -> usize {
        self.conflicts.len() + self.dirs_kept.len() + self.stayed.len()
    }

    /// What the user is told on stderr.
    pub fn lines(&self) -> Vec<String> {
        let conflicts = self.conflicts.iter().map(|rel| {
            format!(
                "acola: {} changed here since the build read it: kept, the build's file is beside it",
                show(rel)
            )
        });
        let failed = (self.failed.iter())
            .map(|(rel, e)| format!("acola: {}: not copied back: {e}", show(rel)));
        let unsupported = (self.unsupported.iter()).map(|rel| {
            format!(
                "acola: {}: not a file, link or directory; dropped",
                show(rel)
            )
        });
        let dirs_kept = self.dirs_kept.iter().map(|rel| {
            format!(
                "acola: {}: the build renamed or removed this directory without listing it; unionfs cannot rename a directory, so it stays here",
                show(rel)
            )
        });
        let stayed = self.stayed.iter().map(|rel| {
            format!(
                "acola: {}: the build put something else here, but renamed or removed the directory here, or one above, without listing it; what was here stays, the build's version is beside it",
                show(rel)
            )
        });
        let stopped = self.stopped.then(|| match self.left {
            0 => "acola: copy-back stopped; the next build settles the directories left".into(),
            n => format!(
                "acola: copy-back stopped: {n} results wait on the host; the next build settles them"
            ),
        });
        (conflicts.chain(failed).chain(unsupported))
            .chain(dirs_kept)
            .chain(stayed)
            .chain(stopped)
            .collect()
    }
}

impl Started {
    /// What the user is told on stderr.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.power_loss {
            out.push(format!(
                "acola: this host restarted after an interrupted build of this tree; {} of its results were dropped, {} already here",
                self.lost.len(),
                self.lost_here
            ));
            out.extend(
                self.lost
                    .iter()
                    .map(|rel| format!("acola:   dropped {}", show(rel))),
            );
            out.push("acola: host outputs written by that build may be empty or torn".into());
        }
        let r = &self.reconciled;
        if r.sent + r.dropped + r.conflict_count() > 0 {
            out.push(format!(
                "acola: results of an interrupted build: {} copied back, {} already here",
                r.sent, r.dropped
            ));
        }
        out.extend(r.lines());
        if !self.kept_dropped.is_empty() {
            out.push(format!(
                "acola: {} host outputs dropped: changed here, or their directory removed here",
                self.kept_dropped.len()
            ));
        }
        out
    }
}

/// The mode's counters for `--stats`: whether the build ran in it, its start and its copy-back.
pub fn stats(mounted: bool, st: &Started, back: Option<&Report>) -> [(&'static str, u64); 8] {
    let r = &st.reconciled;
    let n = |v: usize| v as u64;
    [
        ("overlay", mounted as u64),
        ("overlay_sent", n(back.map_or(0, |b| b.sent))),
        (
            "overlay_conflicts",
            n(r.conflict_count() + back.map_or(0, Report::conflict_count)),
        ),
        // The copy-back tries again what the start could not send.
        ("overlay_failed", n(back.unwrap_or(r).failed.len())),
        ("overlay_reconciled", n(r.sent + r.dropped)),
        ("overlay_lost", n(st.lost.len())),
        ("overlay_power_loss", st.power_loss as u64),
        ("overlay_kept_dropped", n(st.kept_dropped.len())),
    ]
}

/// A pending entry against what the client has.
struct Judged {
    now: Option<Seen>,
    /// The version the client has once it took the entry.
    sent: Base,
    /// The client already has the entry's content.
    same: bool,
    verdict: Verdict,
}

/// What a session's start or copy-back did, for stderr and `--stats`.
#[derive(Debug, Default)]
pub struct Report {
    /// Results sent back to the client.
    pub sent: usize,
    /// Results the client already had.
    pub dropped: usize,
    /// Paths changed on the client since the build read them: the local file stayed.
    pub conflicts: Vec<Vec<u8>>,
    /// Results that could not be sent, with why.
    pub failed: Vec<(Vec<u8>, String)>,
    /// Entries that cannot come back (FIFOs, sockets, devices).
    pub unsupported: Vec<Vec<u8>>,
    /// Client directories the build renamed or removed without listing them, where a rename
    /// loses a directory's content (unionfs): they stayed (change freebsd-overlay G5).
    pub dirs_kept: Vec<Vec<u8>>,
    /// What stayed for the same reason though the build put something else there, which went
    /// beside it: such directories, and anything the client has below one.
    pub stayed: Vec<Vec<u8>>,
    /// Stopped by a signal, with `left` results not sent (directories not counted).
    pub stopped: bool,
    pub left: usize,
}

/// How the session started (V6, V7).
#[derive(Default)]
pub struct Started {
    /// The host restarted (a power loss, for all acola can tell) since a session that did not end
    /// cleanly: its results were dropped unsent.
    pub power_loss: bool,
    /// Results dropped after a power loss.
    pub lost: Vec<Vec<u8>>,
    /// Results of that session the client already had.
    pub lost_here: usize,
    /// The reconcile of what an interrupted session left.
    pub reconciled: Report,
    /// The kept check ran: no pending result held it off (V6).
    pub kept_checked: bool,
    /// Host outputs dropped: changed on the client, or their directory gone there (V6).
    pub kept_dropped: Vec<Vec<u8>>,
}

/// Whether the kernel listed the client's directory at a path in this session.
pub type Listed<'a> = &'a (dyn Fn(&[u8]) -> bool + Sync);

/// What this session knows of the client's entries below a directory, each with its base.
pub type Below<'a> = &'a (dyn Fn(&[u8]) -> Vec<(Vec<u8>, Base)> + Sync);

/// The mode's host state for one session.
pub struct Host<'a, D: Disk> {
    disk: &'a D,
    paths: Paths,
    keep: Keep,
    /// This session's marker.
    marker: Option<PathBuf>,
    /// Entries this session sent, as they were then: not sent again unchanged.
    sent: HashMap<Vec<u8>, Meta>,
    /// The journal's bases of what is pending. Those of what the start reconciled stay for the
    /// copy-back, as the build can change such a path again.
    bases: HashMap<Vec<u8>, Bases>,
    /// Client directories streaming wrote into: their times are not what the build saw.
    touched: HashSet<Vec<u8>>,
    /// Streamed entries the build removed are still on the client: the journal stays.
    strays_left: bool,
    /// Where a rename loses a directory's content (unionfs): whether the kernel listed a
    /// directory in this session. None where every removal of a directory is one (overlayfs).
    listed: Option<Listed<'a>>,
    below: Below<'a>,
}

impl<'a, D: Disk> Host<'a, D> {
    pub fn new(disk: &'a D, paths: Paths, keep: Keep) -> Host<'a, D> {
        Host {
            disk,
            paths,
            keep,
            marker: None,
            sent: HashMap::new(),
            bases: HashMap::new(),
            touched: HashSet::new(),
            strays_left: false,
            listed: None,
            below: &|_| Vec::new(),
        }
    }

    /// Where the bases of what a removed directory held come from: without records of them, it
    /// stays after an interrupt.
    pub fn bases_below(&mut self, below: Below<'a>) {
        self.below = below;
    }

    /// What replaces or removes a client directory comes back over it only where
    /// `listed` says the build listed it, as every removal through unionfs does; a rename
    /// does not (change freebsd-overlay G5).
    pub fn guard_dirs(&mut self, listed: Listed<'a>) {
        self.listed = Some(listed);
    }

    /// Whether what the build left at `rel` must leave the client's directory there as it is:
    /// unionfs renamed it, unlisted, without its entries (G5).
    fn keeps_dir(&self, rel: &[u8], now: Option<&Seen>) -> bool {
        now.is_some_and(Seen::is_dir)
            && self.listed.is_some_and(|listed| !listed(rel))
            && !self.bases.get(rel).is_some_and(|b| b.made_dir())
    }

    /// Whether a directory above `rel` keeps what the client has in it, as [`Self::settle`] will
    /// decide it: the build made it again where it renamed the client's (G5).
    fn in_renamed_dir(&self, client: &mut dyn Client, rel: &[u8]) -> io::Result<bool> {
        let above = crate::fs::split_path(rel).0;
        if self.listed.is_none() || above.is_empty() {
            return Ok(false);
        }
        for dir in prefixes(above) {
            let now = client.stat(dir)?;
            if self.keeps_dir(dir, now.as_ref())
                && (self.disk.meta(&self.paths.in_upper(dir))?).is_some_and(|m| m.opaque)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Takes unionfs's whiteouts over what streaming made where the client had nothing out of
    /// the upper layer and of `pending`: overlayfs leaves none, and [`Self::strays`] finds what
    /// has to go.
    fn drop_made_whiteouts(
        &self,
        pending: &mut Vec<Pending>,
        bases: &dyn Fn(&[u8]) -> Option<Bases>,
    ) -> io::Result<()> {
        let made = |p: &mut Pending| {
            p.meta.kind == Kind::Whiteout && bases(&p.rel).is_some_and(Bases::made)
        };
        for p in pending.extract_if(.., made) {
            self.disk.remove(&self.paths.in_upper(&p.rel))?;
        }
        Ok(())
    }

    /// G3: whiteouts in directory host outputs hide nothing.
    fn clear_kept_whiteouts(&self) -> io::Result<()> {
        for dir in self.keep.dirs() {
            self.disk.clear_whiteouts(&self.paths.in_upper(dir))?;
        }
        Ok(())
    }

    /// Before the build mounts, in either mode: what an earlier session left is settled (a
    /// power loss drops its results, an interrupt reconciles them), this session's marker is
    /// written, and the upper directory is made ready. With `settle`, the tree's overlay lock is
    /// held exclusively, so every marker found is a dead session's; without it, plain sessions
    /// that settled it run, and their markers stay.
    pub fn start(
        &mut self,
        client: &mut dyn Client,
        overlay: bool,
        settle: bool,
    ) -> io::Result<Started> {
        let d = self.disk;
        let state = self.paths.state();
        d.mkdir_all(&state)?;
        d.mkdir_all(&self.paths.upper())?;
        let boot = d.boot_id()?;
        let mut stale = Vec::new();
        for p in markers(d, &self.paths)?.into_iter().filter(|_| settle) {
            let theirs = d.read(&p)?.unwrap_or_default();
            stale.push((p, theirs.trim_ascii() == boot.as_bytes()));
        }
        let mut out = Started::default();
        if !stale.is_empty() {
            self.clear_kept_whiteouts()?;
            let journal = Journal::parse(&d.read(&self.paths.journal())?.unwrap_or_default());
            let mut pending = self.scan()?;
            if stale.iter().any(|(_, same_boot)| !same_boot) {
                // Files the lost session wrote may be empty or torn (V7). One the client has
                // with the same size and mtime came back before the loss: not listed.
                out.power_loss = true;
                for p in &pending {
                    if p.meta.kind == Kind::Dir {
                        continue;
                    }
                    let here = p.meta.kind == Kind::File
                        && client.stat(&p.rel)?.is_some_and(|s| {
                            s.kind == acola_proto::Kind::File
                                && (s.size, s.mtime) == (p.meta.size, p.meta.mtime)
                        });
                    d.remove(&self.paths.in_upper(&p.rel))?;
                    if here {
                        out.lost_here += 1;
                    } else {
                        out.lost.push(p.rel.clone());
                    }
                }
                self.tidy()?;
                d.sync(&self.paths.upper())?;
                d.remove(&self.paths.journal())?;
            } else if journal.confirmed {
                self.drop_all(&pending)?;
                // Its `confirmed` is not about what this session leaves.
                d.sync(&self.paths.upper())?;
                d.remove(&self.paths.journal())?;
            } else {
                let bases = |rel: &[u8]| journal.bases.get(rel).copied();
                self.drop_made_whiteouts(&mut pending, &bases)?;
                let strays = self.strays(&journal.bases, &pending);
                let r = self.remove_strays(client, &strays, &|| false)?;
                let (pending, aside) = self.set_dirs_aside(client, pending, r, false, &bases)?;
                self.note_reconcile(client, &pending, &journal, &strays)?;
                out.reconciled = self.settle(client, &pending, aside, false, &|| false)?;
                self.note_dirs(client, &pending)?;
            }
        }
        // Ours first, so a marker covers what is pending at every moment.
        let mut id = [0u8; 8];
        crate::staging::random(&mut id);
        let marker = state.join(format!("session-{}", acola_proto::hex(&id)));
        d.put(&marker, format!("{boot}\n").as_bytes())?;
        self.marker = Some(marker);
        for (p, _) in stale {
            d.remove(&p)?;
        }
        if settle {
            // Where agents before the shared host state kept output directories.
            for old in ["output", "scratch"] {
                d.remove_all(&self.paths.work.join(old))?;
            }
            // Host outputs are checked against the client's tree before the mode would show
            // them; a plain build never sees file globs (V12).
            if overlay && let Some(dropped) = self.check_kept(client)? {
                out.kept_checked = true;
                out.kept_dropped = dropped;
            }
        }
        if overlay {
            // Leftovers of a power loss in the work directory are of no use (V1).
            d.remove_all(&self.paths.ovl_work())?;
            d.mkdir_all(&self.paths.ovl_work())?;
        }
        for dir in self.keep.dirs() {
            let p = self.paths.in_upper(dir);
            // The build removed the directory itself: a whiteout, or a file put in its place.
            if d.meta(&p)?.is_some_and(|m| m.kind != Kind::Dir) {
                d.remove(&p)?;
            }
            d.mkdir_all(&p)?;
            // Hides local content under it from the build, as the bind mount does (V2).
            if overlay {
                d.set_opaque(&p, true)?;
            }
        }
        d.sync(&state)?;
        Ok(out)
    }

    /// After the build, with the overlay unmounted: base records for every pending entry, then
    /// each one sent, dropped or set aside (V3, V4). `bases` gives what the client had when the
    /// build changed a path.
    pub fn copy_back(
        &mut self,
        client: &mut dyn Client,
        bases: &dyn Fn(&[u8]) -> Base,
    ) -> io::Result<Report> {
        self.copy_back_until(client, bases, &|| false)
    }

    /// `copy_back` that ends between entries once `stop` says so (a Ctrl-C):
    /// the entries left wait, with their base records, for the next session's reconcile.
    pub fn copy_back_until(
        &mut self,
        client: &mut dyn Client,
        bases: &dyn Fn(&[u8]) -> Base,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Report> {
        let pending = self.note_pending(bases)?;
        // First: what the build put in a streamed directory's place finds it gone.
        let strays = self.strays(&self.bases, &pending);
        let r = self.remove_strays(client, &strays, stop)?;
        let bases = |rel: &[u8]| self.bases.get(rel).copied();
        let (pending, aside) = self.set_dirs_aside(client, pending, r, true, &bases)?;
        self.settle(client, &pending, aside, true, stop)
    }

    /// While the build runs: sends the files at `rels` the build has closed, each with a base
    /// record on disk before it goes (V3, V4), until `room` bytes go or `stop`. What cannot be
    /// sent plainly is left to the copy-back, whose scan decides: a file with other names, one a
    /// process of the build may read on the client, one the client changed. `bases` as for
    /// [`Host::copy_back`]; `busy` as [`stream::Watcher::busy`].
    pub fn stream(
        &mut self,
        client: &mut dyn Client,
        rels: &[Vec<u8>],
        bases: &dyn Fn(&[u8]) -> Base,
        busy: &dyn Fn(&[u8]) -> bool,
        mut room: u64,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Vec<Offer>> {
        let mut offers = vec![Offer::Again; rels.len()];
        let mut ready = Vec::new();
        let mut dirs = BTreeMap::new();
        let mut records = Vec::new();
        for (rel, offer) in rels.iter().zip(&mut offers) {
            if room == 0 || stop() {
                break;
            }
            match self.streamable(client, rel, bases, &mut dirs) {
                Ok((meta, known)) => {
                    let noted = Bases {
                        base: known.base,
                        prev: known.sent,
                        sent: Some(meta.version(b"")),
                        streamed: Some(meta.ctime),
                    };
                    records.extend(base_record(rel, noted));
                    room = room.saturating_sub(meta.size.max(1));
                    ready.push((rel, offer, meta, noted));
                }
                Err(o) => *offer = o,
            }
        }
        self.make_dirs(client, dirs, records)?;
        for (rel, offer, meta, noted) in ready {
            if stop() {
                break;
            }
            // After its stamp, which a write from now on changes.
            if busy(rel) {
                continue;
            }
            match client.stream(rel, &self.paths.result(rel), &meta.stamp(), stop) {
                Ok(true) => {
                    self.touch(rel);
                    self.bases.insert(rel.clone(), noted);
                    self.sent.insert(rel.clone(), meta);
                    *offer = Offer::Sent;
                }
                Ok(false) => {}
                Err(e) => *offer = e.into(),
            }
        }
        Ok(offers)
    }

    /// Makes `dirs` on the client, once they are on disk as what streaming made, with `records`.
    fn make_dirs(
        &mut self,
        client: &mut dyn Client,
        dirs: BTreeMap<Vec<u8>, u32>,
        mut records: Vec<u8>,
    ) -> io::Result<()> {
        for dir in dirs.keys() {
            records.extend(base_record(dir, MADE_DIR));
        }
        if !records.is_empty() {
            self.disk.append(&self.paths.journal(), &records)?;
        }
        for (dir, mode) in dirs {
            self.touch(&dir);
            self.bases.insert(dir.clone(), MADE_DIR);
            // A failure shows at the files below it.
            let _ = client.dir(&dir, mode, None);
        }
        Ok(())
    }

    /// Before the kept files `rels` are pulled while the build runs: makes the directories they
    /// need, which are the copy-back's to remove or replace when the build does. Returns those
    /// to pull now; the others are left to the end.
    pub fn dirs_for_pulls(
        &mut self,
        client: &mut dyn Client,
        mut rels: Vec<Vec<u8>>,
        bases: &dyn Fn(&[u8]) -> Base,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Vec<Vec<u8>>> {
        let mut dirs = BTreeMap::new();
        rels.retain(|rel| {
            // A kept directory is not the copy-back's.
            if self.keep.kept(crate::fs::split_path(rel).0) {
                return true;
            }
            let above = (!stop()).then(|| self.dirs_above(client, rel, bases, &dirs));
            match above {
                Some(Ok(above)) => {
                    dirs.extend(above);
                    true
                }
                _ => false,
            }
        });
        self.make_dirs(client, dirs, Vec::new())?;
        for rel in rels.iter() {
            self.touch(rel);
        }
        Ok(rels)
    }

    /// The directories to make on the client above `rel` beside `dirs`, with their modes.
    fn dirs_above(
        &self,
        client: &mut dyn Client,
        rel: &[u8],
        bases: &dyn Fn(&[u8]) -> Base,
        dirs: &BTreeMap<Vec<u8>, u32>,
    ) -> Result<Vec<(Vec<u8>, u32)>, Offer> {
        // From the nearest one: those above a directory are there.
        let mut above = Vec::new();
        let mut dir = crate::fs::split_path(rel).0;
        while !dir.is_empty() && !dirs.contains_key(dir) {
            match client.stat(dir)? {
                Some(s) if s.is_dir() => break,
                Some(_) => return Err(Offer::Left),
                None => {}
            }
            let known = self.bases.get(dir).copied();
            let absent = known.map_or_else(|| bases(dir), |b| b.base) == Base::Absent;
            match self.disk.meta(&self.paths.in_upper(dir))? {
                Some(m) if m.kind == Kind::Dir && absent => above.push((dir.to_vec(), m.mode)),
                _ => return Err(Offer::Left),
            }
            dir = crate::fs::split_path(dir).0;
        }
        Ok(above)
    }

    /// The upper file at `rel` and its bases, when it can be streamed, and in `dirs` the
    /// directories to make above it, with their modes.
    fn streamable(
        &self,
        client: &mut dyn Client,
        rel: &[u8],
        bases: &dyn Fn(&[u8]) -> Base,
        dirs: &mut BTreeMap<Vec<u8>, u32>,
    ) -> Result<(Meta, Bases), Offer> {
        let earlier = self.bases.get(rel).copied();
        let again = earlier.is_some_and(|b| b.streamed.is_some());
        if again {
            stream::answered(client, rel)?;
        }
        // A symlink may have taken a directory's place since: what is behind it is not `rel`.
        for dir in prefixes(rel).filter(|&d| d != rel) {
            let dir = self.disk.meta(&self.paths.in_upper(dir))?;
            if dir.is_none_or(|m| m.kind != Kind::Dir) {
                return Err(Offer::Left);
            }
        }
        let meta = match self.disk.meta(&self.paths.in_upper(rel))? {
            Some(m) if m.kind == Kind::File && m.nlink == 1 => m,
            _ => return Err(Offer::Left),
        };
        let known = earlier.unwrap_or_else(|| bases(rel).into());
        if known.base == Base::Unknown {
            return Err(Offer::Left);
        }
        let above = self.dirs_above(client, rel, bases, dirs)?;
        let now = client.stat(rel)?;
        let other = now.is_some_and(|n| n.kind != acola_proto::Kind::File);
        let same = !again && meta.version(b"").still(now, None);
        if other || same || !known.still(now, None) || client.held(rel)? {
            return Err(Offer::Left);
        }
        if now.is_some() && !again && self.in_renamed_dir(client, rel)? {
            return Err(Offer::Left);
        }
        dirs.extend(above);
        Ok((meta, known))
    }

    /// The client's directory of `rel` gets or loses an entry.
    fn touch(&mut self, rel: &[u8]) {
        let (dir, _) = crate::fs::split_path(rel);
        self.touched.insert(dir.to_vec());
    }

    /// The build changed `rel`, or may have, since it was streamed: the copy-back sends it again.
    pub fn unsent(&mut self, rel: &[u8]) {
        if let Some(b) = self.bases.get_mut(rel).filter(|b| b.streamed.is_some()) {
            b.streamed = Some(CHANGED);
            self.sent.remove(rel);
        }
    }

    /// [`Host::unsent`] for everything streamed: the watcher lost events.
    pub fn unsent_all(&mut self) {
        for (rel, b) in &mut self.bases {
            if b.streamed.is_some() && !b.made_dir() {
                b.streamed = Some(CHANGED);
                self.sent.remove(rel);
            }
        }
    }

    /// Whether the upper file `meta` may differ from the one streamed, whatever its size and
    /// mtime say.
    fn stale(bases: Bases, meta: &Meta) -> bool {
        meta.kind == Kind::File && bases.streamed.is_some_and(|c| c != meta.ctime)
    }

    /// What streaming made on the client and the build has removed since without a trace in the
    /// upper layer, as the client did not have it before; children before parents.
    fn strays<'b>(
        &self,
        bases: impl IntoIterator<Item = (&'b Vec<u8>, &'b Bases)>,
        pending: &[Pending],
    ) -> Vec<(Vec<u8>, Bases)> {
        let mut streamed = (bases.into_iter())
            .filter(|(_, b)| b.streamed.is_some())
            .peekable();
        if streamed.peek().is_none() {
            return Vec::new();
        }
        let here: HashMap<&[u8], Kind> =
            (pending.iter().map(|p| (&p.rel[..], p.meta.kind))).collect();
        // A directory made also goes where something else is in its place.
        let gone = |rel: &[u8], b: &Bases| {
            (here.get(rel)).is_none_or(|&kind| b.made_dir() && kind != Kind::Dir)
        };
        let mut out: Vec<(Vec<u8>, Bases)> = streamed
            .filter(|(rel, b)| gone(rel, b) && !self.keep.kept(rel))
            .map(|(rel, b)| (rel.clone(), *b))
            .collect();
        out.sort_by(|a, b| b.0.cmp(&a.0));
        out
    }

    /// Removes `strays` on the client where it still has what was streamed.
    fn remove_strays(
        &mut self,
        client: &mut dyn Client,
        strays: &[(Vec<u8>, Bases)],
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Report> {
        let mut r = Report::default();
        for (rel, b) in strays {
            if stop() {
                r.stopped = true;
                break;
            }
            self.bases.insert(rel.clone(), *b);
            self.sent.remove(rel);
            let done = match client.stat(rel)? {
                None => continue,
                _ if client.taken(rel)? == Some(false) => continue,
                Some(now) if now.is_dir() => client.remove_dir_if_empty(rel).map(drop),
                // Its own file is there, or the one from before the build.
                now if b.base.still(now, None) => continue,
                now if b.still(now, None) => {
                    client.put(rel, &self.paths.result(rel), &Meta::WHITEOUT)
                }
                Some(_) => {
                    r.conflicts.push(rel.clone());
                    continue;
                }
            };
            self.touch(rel);
            if let Err(e) = done {
                r.failed.push((rel.clone(), e.to_string()));
            }
        }
        self.strays_left = r.stopped || !r.failed.is_empty();
        Ok(r)
    }

    fn streamed(&self, rel: &[u8]) -> bool {
        self.bases.get(rel).is_some_and(|b| b.streamed.is_some())
    }

    /// Before acola itself takes streamed entries out of the upper layer: records that the build
    /// did not remove them.
    fn retire<'p>(&mut self, rels: impl IntoIterator<Item = &'p Vec<u8>>) -> io::Result<()> {
        let mut records = Vec::new();
        for rel in rels {
            if let Some(b) = self.bases.get_mut(rel).filter(|b| b.streamed.is_some()) {
                (b.streamed, b.prev) = (None, None);
                records.extend(base_record(rel, *b));
            }
        }
        if !records.is_empty() {
            self.disk.append(&self.paths.journal(), &records)?;
        }
        Ok(())
    }

    /// Base records for every pending entry, for the next session's reconcile (V4).
    pub fn note_bases(&mut self, bases: &dyn Fn(&[u8]) -> Base) -> io::Result<()> {
        self.note_pending(bases).map(drop)
    }

    fn note_pending(&mut self, bases: &dyn Fn(&[u8]) -> Base) -> io::Result<Vec<Pending>> {
        self.clear_kept_whiteouts()?;
        let mut pending = self.scan()?;
        self.drop_made_whiteouts(&mut pending, &|rel| self.bases.get(rel).copied())?;
        let mut records = Vec::new();
        for p in &pending {
            if self.was_sent(p) {
                continue;
            }
            let known = self.bases.entry(p.rel.clone());
            let known = *known.or_insert_with(|| bases(&p.rel).into());
            let dir = p.meta.kind == Kind::Dir;
            if dir && !known.has_other() {
                // It replaces nothing.
                continue;
            }
            records.extend(base_record(&p.rel, known));
            if !dir && known.has_dir() {
                for (rel, base) in (self.below)(&p.rel) {
                    let bases = self.bases.get(&rel).copied().unwrap_or(base.into());
                    records.extend(base_record(&rel, bases));
                }
            }
        }
        if !records.is_empty() {
            self.disk.append(&self.paths.journal(), &records)?;
        }
        Ok(pending)
    }

    /// Before a reconcile sends anything: the bases of each pending entry from here on, in a
    /// journal that replaces the earlier one, whose other records are of entries settled since.
    /// For an entry it sends or drops, what the client has now and the entry itself; for a
    /// conflict, the bases the journal had, so that the client's change stays one. The records
    /// of what a removed directory held stay as they are.
    fn note_reconcile(
        &mut self,
        client: &mut dyn Client,
        pending: &[Pending],
        journal: &Journal,
        strays: &[(Vec<u8>, Bases)],
    ) -> io::Result<()> {
        // Until the client confirms their removal.
        let mut records: Vec<u8> = (strays.iter())
            .flat_map(|(rel, b)| base_record(rel, *b))
            .collect();
        for p in pending {
            let old = journal.bases.get(&p.rel).copied();
            let (noted, known) = match (p.meta.kind, old) {
                (Kind::Other, _) | (Kind::Dir, None) => continue,
                (Kind::Dir, Some(old)) => (old, old),
                (_, old) => {
                    let old = old.unwrap_or(Base::Unknown.into());
                    let j = self.judge(client, p, old)?;
                    let taken = match old.streamed.is_some() && !j.same {
                        true => Bases {
                            sent: Some(j.sent),
                            // The client may not have got the last one sent.
                            prev: (j.now.filter(|_| j.verdict == Verdict::Send))
                                .map(Base::Present)
                                .or(old.sent),
                            streamed: Some(CHANGED),
                            ..old
                        },
                        false => Bases {
                            sent: Some(j.sent),
                            ..j.now.map_or(Base::Absent, Base::Present).into()
                        },
                    };
                    if j.now.is_some_and(|n| n.is_dir()) {
                        for (rel, bases) in journal.below(&p.rel) {
                            records.extend(base_record(rel, *bases));
                        }
                        // The directory's own times do not count: they tell nothing of an edit
                        // deeper in it, and change as acola removes what it holds.
                        let same = !self.keeps_dir(&p.rel, j.now.as_ref())
                            && old.has_dir()
                            && unchanged_below(client, &p.rel, journal)?;
                        // With an unknown base, `settle` finds the conflict too.
                        match same {
                            true => (taken, taken),
                            false => (old, Base::Unknown.into()),
                        }
                    } else if j.verdict == Verdict::Conflict {
                        (old, old)
                    } else {
                        (taken, taken)
                    }
                }
            };
            records.extend(base_record(&p.rel, noted));
            self.bases.insert(p.rel.clone(), known);
        }
        if !records.is_empty() {
            self.disk.put(&self.paths.journal(), &records)?;
        }
        Ok(())
    }

    /// After a reconcile: the directories it made or wrote into, as it left them, for a build
    /// that removes one. What was there before stays the base, should the client not get them.
    fn note_dirs(&mut self, client: &mut dyn Client, pending: &[Pending]) -> io::Result<()> {
        for p in pending.iter().filter(|p| p.meta.kind == Kind::Dir) {
            if let Some(now) = client.stat(&p.rel)? {
                let now = Base::Present(now);
                (self.bases.entry(p.rel.clone()))
                    .and_modify(|b| b.sent = Some(now))
                    .or_insert(now.into());
            }
        }
        Ok(())
    }

    /// V6's verdict on the pending file, symlink or whiteout `p`.
    fn judge(&self, client: &mut dyn Client, p: &Pending, bases: Bases) -> io::Result<Judged> {
        let now = client.stat(&p.rel)?;
        let target = target_of(client, &p.rel, now)?;
        let upper = match p.meta.kind {
            Kind::Symlink => self.disk.read_link(&self.paths.in_upper(&p.rel))?,
            _ => Vec::new(),
        };
        let sent = p.meta.version(&upper);
        let same = sent.still(now, target.as_deref()) && !Self::stale(bases, &p.meta);
        let still = bases.still(now, target.as_deref())
            || (self.touched.contains(&p.rel)
                && bases.has_dir()
                && now.is_some_and(|n| n.is_dir()));
        Ok(Judged {
            now,
            sent,
            same,
            verdict: verdict(still, same, now, &p.meta),
        })
    }

    /// The client applied every result durably (BYE): they leave the upper layer, host outputs
    /// are synced, and the marker goes (V5, V7).
    /// An entry that did not come back stays, with the journal and the marker, for the next
    /// session's reconcile.
    pub fn confirm(&mut self) -> io::Result<()> {
        let d = self.disk;
        let (done, left): (Vec<Pending>, Vec<Pending>) =
            (self.scan()?.into_iter()).partition(|p| self.was_sent(p));
        if !left.is_empty() || self.strays_left {
            self.retire(done.iter().map(|p| &p.rel))?;
            self.drop_all(&done)?;
            return d.sync(&self.paths.upper());
        }
        if !done.is_empty() {
            d.append(&self.paths.journal(), &record(&[REC_CONFIRMED]))?;
            self.drop_all(&done)?;
        }
        d.sync(&self.paths.upper())?;
        d.remove(&self.paths.journal())?;
        if let Some(marker) = self.marker.take() {
            d.remove(&marker)?;
            d.sync(&self.paths.state())?;
        }
        Ok(())
    }

    /// Whether this session sent `p` as it is now: a directory by its name and mode, as removals
    /// in it change its times, unless the build replaced it since (it is opaque); other entries
    /// by what came back (a link's count can change).
    fn was_sent(&self, p: &Pending) -> bool {
        self.sent.get(&p.rel).is_some_and(|m| {
            (m.kind, m.mode) == (p.meta.kind, p.meta.mode)
                && match m.kind {
                    Kind::Dir => m.opaque || !p.meta.opaque,
                    _ => (m.size, m.mtime) == (p.meta.size, p.meta.mtime),
                }
                && (!self.streamed(&p.rel) || m.ctime == p.meta.ctime)
        })
    }

    fn drop_all(&self, pending: &[Pending]) -> io::Result<()> {
        for p in pending {
            if p.meta.kind != Kind::Dir {
                self.disk.remove(&self.paths.in_upper(&p.rel))?;
            }
        }
        self.tidy()
    }

    /// The pending directories over a file or symlink that `bases` does not know go beside it,
    /// with all they hold, as [`Self::set_aside`] does with a file: the user put it there. So do,
    /// with `live`, those over any below a directory that stays (G5).
    /// Returns what is pending then, and `r` with what stayed.
    fn set_dirs_aside(
        &self,
        client: &mut dyn Client,
        mut pending: Vec<Pending>,
        mut r: Report,
        live: bool,
        bases: &dyn Fn(&[u8]) -> Option<Bases>,
    ) -> io::Result<(Vec<Pending>, Report)> {
        let mut moved: Option<&[u8]> = None;
        let mut kept: Option<&[u8]> = None;
        for p in pending.iter().filter(|p| p.meta.kind == Kind::Dir) {
            if self.was_sent(p) || moved.is_some_and(|m| is_below(&p.rel, m)) {
                continue;
            }
            let now = client.stat(&p.rel)?;
            let below_kept = kept.is_some_and(|dir| is_below(&p.rel, dir));
            if now.is_none_or(|n| n.is_dir()) {
                // As `settle` decides it.
                if live && p.meta.opaque && !below_kept && self.keeps_dir(&p.rel, now.as_ref()) {
                    kept = Some(&p.rel);
                }
                continue;
            }
            if self.keep.above_kept_dir(&p.rel) {
                continue;
            }
            let target = target_of(client, &p.rel, now)?;
            let bases = bases(&p.rel).unwrap_or(Base::Unknown.into());
            let still = bases.still(now, target.as_deref());
            if !still || below_kept {
                let aside = self.paths.in_upper(&aside_name(&p.rel));
                self.disk.rename(&self.paths.in_upper(&p.rel), &aside)?;
                moved = Some(&p.rel);
                let list = if still {
                    &mut r.stayed
                } else {
                    &mut r.conflicts
                };
                list.push(p.rel.clone());
            }
        }
        if moved.is_some() {
            // What moved has no records: new entries.
            pending = self.scan()?;
        }
        Ok((pending, r))
    }

    /// Each pending entry by V6's table, parents first, with `r` the report of
    /// [`Self::set_dirs_aside`] before it. With `live`, an opaque directory removes
    /// the local entries it hides; a reconcile has no bases for them, keeps them and takes the
    /// mark off, so the build sees them as the client has them.
    fn settle(
        &mut self,
        client: &mut dyn Client,
        pending: &[Pending],
        mut r: Report,
        live: bool,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Report> {
        let d = self.disk;
        // Hard links: the first name sent, by inode.
        let mut first: HashMap<(u64, u64), Vec<u8>> = HashMap::new();
        for (i, p) in pending.iter().enumerate() {
            let upper = self.paths.in_upper(&p.rel);
            if self.was_sent(p) {
                r.sent += (live && p.meta.kind == Kind::File && self.streamed(&p.rel)) as usize;
                continue;
            }
            // Before directories too: an opaque one replaces what the client has.
            if stop() {
                r.left = (pending[i..].iter())
                    .filter(|p| p.meta.kind != Kind::Dir && !self.was_sent(p))
                    .count();
                r.stopped = true;
                break;
            }
            // Sent again, it would be lost with the one the client did not take.
            let refused = live
                && p.meta.kind != Kind::Dir
                && self.streamed(&p.rel)
                && !client.wait_taken(&p.rel)?;
            // Then nothing the client has there goes (G5).
            let below_kept = (r.dirs_kept.last()).is_some_and(|dir| is_below(&p.rel, dir));
            // What the client has afterwards, unless it kept its own.
            let mut sent = Some(p.meta.clone());
            let res = match p.meta.kind {
                Kind::Dir => {
                    let now = client.stat(&p.rel)?;
                    let here = now.is_some_and(|n| n.is_dir());
                    let mut only = None;
                    if live && p.meta.opaque && here && !below_kept {
                        if self.keeps_dir(&p.rel, now.as_ref()) {
                            r.dirs_kept.push(p.rel.clone());
                        } else if !self.bases.get(&p.rel).is_some_and(|b| b.made_dir()) {
                            // In one streaming made, what it sent is gone with the strays: the
                            // rest is the user's.
                            only = Some(d.names(&upper)?);
                        }
                    }
                    let made = if now.is_some() && !here && self.keep.above_kept_dir(&p.rel) {
                        // acola made the output directory's parent, so it replaces nothing.
                        Err(io::Error::from_raw_os_error(libc::ENOTDIR))
                    } else {
                        client.dir(&p.rel, p.meta.mode, only.as_deref())
                    };
                    if made.is_ok()
                        && !live
                        && p.meta.opaque
                        && d.set_opaque(&upper, false).is_ok()
                        && let Some(m) = &mut sent
                    {
                        m.opaque = false;
                    }
                    made
                }
                Kind::Other => {
                    r.unsupported.push(p.rel.clone());
                    self.retire([&p.rel])?;
                    d.remove(&upper)
                }
                Kind::Whiteout
                    if below_kept || self.keeps_dir(&p.rel, client.stat(&p.rel)?.as_ref()) =>
                {
                    if !below_kept {
                        r.dirs_kept.push(p.rel.clone());
                    }
                    self.bases.remove(&p.rel);
                    sent = None;
                    d.remove(&upper)
                }
                Kind::File | Kind::Symlink | Kind::Whiteout => {
                    let bases = self.bases.get(&p.rel).copied();
                    let j = self.judge(client, p, bases.unwrap_or(Base::Unknown.into()))?;
                    let now = j.now.as_ref();
                    // Streaming put it there, where the client had nothing.
                    let ours = bases.is_some_and(|b| b.made() && b.still(j.now, None));
                    let stays = !j.same
                        && (self.keeps_dir(&p.rel, now) || (below_kept && now.is_some() && !ours));
                    let verdict = match stays || refused {
                        true => Verdict::Conflict,
                        false => j.verdict,
                    };
                    if verdict != Verdict::Send {
                        self.retire([&p.rel])?;
                    }
                    match verdict {
                        Verdict::Drop => {
                            r.dropped += 1;
                            d.remove(&upper)
                        }
                        Verdict::Send => {
                            let linked = (p.meta.kind == Kind::File && p.meta.nlink > 1)
                                .then(|| first.get(&p.meta.id))
                                .flatten();
                            let put = match linked {
                                Some(f) => client.link(&p.rel, f),
                                // Only the mode changed: no content goes back.
                                None if j.same => client.chmod(&p.rel, p.meta.mode),
                                None => client.put(&p.rel, &self.paths.result(&p.rel), &p.meta),
                            };
                            if put.is_ok() {
                                r.sent += 1;
                                if p.meta.kind == Kind::File {
                                    first.entry(p.meta.id).or_insert_with(|| p.rel.clone());
                                }
                            }
                            put
                        }
                        Verdict::Conflict => {
                            if stays {
                                r.stayed.push(p.rel.clone());
                            } else {
                                r.conflicts.push(p.rel.clone());
                            }
                            // The build sees the client's version from here on.
                            self.bases.remove(&p.rel);
                            sent = None;
                            self.set_aside(client, p, j.sent)
                        }
                    }
                }
            };
            match res {
                Ok(()) => {
                    self.sent.extend(sent.map(|m| (p.rel.clone(), m)));
                }
                Err(e) => r.failed.push((p.rel.clone(), e.to_string())),
            }
        }
        Ok(r)
    }

    /// The build's file goes beside the client's as `<name>.acola-build-<hex>`; a deletion of a
    /// changed file is dropped. `version` is the one the client has once it took the file.
    fn set_aside(&mut self, client: &mut dyn Client, p: &Pending, version: Base) -> io::Result<()> {
        let d = self.disk;
        let upper = self.paths.in_upper(&p.rel);
        if p.meta.kind == Kind::Whiteout {
            return d.remove(&upper);
        }
        let aside = aside_name(&p.rel);
        let moved = self.paths.in_upper(&aside);
        d.rename(&upper, &moved)?;
        let bases = Bases {
            sent: Some(version),
            ..Base::Absent.into()
        };
        d.append(&self.paths.journal(), &base_record(&aside, bases))?;
        self.bases.insert(aside.clone(), bases);
        client.put(&aside, &self.paths.result(&aside), &p.meta)?;
        self.sent.insert(aside, p.meta.clone());
        Ok(())
    }

    /// Host outputs the client's tree no longer backs (V6, V12). A kept file the client has
    /// too goes when the client's version changed since the last check, so a local file is not
    /// hidden by an older host copy: plain builds' objects win over dormant file globs. A local
    /// copy that a pull left is no change (change pull-files P8). A kept
    /// entry goes when a directory above it is gone from the client. Results still pending hold
    /// the check off: they keep their directories until they come back. Returns the entries
    /// dropped; none when held off.
    fn check_kept(&self, client: &mut dyn Client) -> io::Result<Option<Vec<Vec<u8>>>> {
        let d = self.disk;
        let before = d.read(&self.paths.kept())?.unwrap_or_default();
        let old = Journal::parse(&before).bases;
        let pulled = crate::pull::known(d, &self.paths.work)?;
        let mut c = Check {
            old,
            pulled,
            seen: Vec::new(),
            drop: Vec::new(),
        };
        if !self.check_dir(client, b"", &mut c)? {
            return Ok(None);
        }
        for rel in &c.drop {
            d.remove_all(&self.paths.in_upper(rel))?;
        }
        if c.seen != before {
            d.put(&self.paths.kept(), &c.seen)?;
        }
        if !c.drop.is_empty() {
            d.sync(&self.paths.upper())?;
        }
        Ok(Some(c.drop))
    }

    /// Walks `dir` for `check_kept`; false at a pending result.
    fn check_dir(&self, client: &mut dyn Client, dir: &[u8], c: &mut Check) -> io::Result<bool> {
        let d = self.disk;
        let mut entries = d.list(&self.paths.in_upper(dir))?;
        entries.sort();
        for e in entries {
            let rel = join(dir, &e.name);
            if self.keep.in_kept_dir(&rel) {
                continue;
            }
            if self.keep.kept(&rel) {
                // The client's version is recorded either way: once the host copy went, a
                // later one the build makes wins until the client's changes again.
                // A directory a glob matches is kept as it is: its mtime changes with any entry.
                if let Some(now) = client
                    .stat(&rel)?
                    .filter(|s| s.kind != acola_proto::Kind::Dir)
                {
                    let pulled = now.kind == acola_proto::Kind::File
                        && crate::pull::pulled_as(&c.pulled, &rel, now.size, now.mtime);
                    if c.old.get(&rel) != Some(&Base::Present(now).into()) && !pulled {
                        c.drop.push(rel.clone());
                    }
                    c.seen.extend(base_record(&rel, Base::Present(now)));
                }
                continue;
            }
            match d
                .entry_meta(&self.paths.in_upper(&rel), &e)?
                .map(|m| m.kind)
            {
                None => {}
                Some(Kind::Dir) => {
                    // A parent of an output directory may exist only here: the mode does not
                    // make output directories in the client's tree.
                    let here = self.keep.above_kept_dir(&rel) || client_dir(client, &rel)?;
                    if !here {
                        c.drop.push(rel);
                    } else if !self.check_dir(client, &rel, c)? {
                        return Ok(false);
                    }
                }
                Some(_) => return Ok(false),
            }
        }
        Ok(true)
    }

    /// The upper entries outside host outputs, parents before children. A whiteout never stays
    /// as a host output, unless an output directory holds it.
    fn scan(&self) -> io::Result<Vec<Pending>> {
        let mut out = Vec::new();
        self.scan_dir(b"", false, &mut out)?;
        Ok(out)
    }

    /// `opaque` says whether `dir` hides what the client has in it.
    fn scan_dir(&self, dir: &[u8], opaque: bool, out: &mut Vec<Pending>) -> io::Result<()> {
        let mut entries = self.disk.list(&self.paths.in_upper(dir))?;
        entries.sort();
        for e in entries {
            let rel = join(dir, &e.name);
            // A copy-up or whiteout the agent's union left half made (macos-overlay U4).
            if e.name.starts_with(UNION_TEMP) {
                self.disk.remove(&self.paths.in_upper(&rel))?;
                continue;
            }
            let Some(mut meta) = self.disk.entry_meta(&self.paths.in_upper(&rel), &e)? else {
                continue;
            };
            let kept = match meta.kind {
                Kind::Whiteout => self.keep.in_kept_dir(&rel),
                _ => self.keep.kept(&rel),
            };
            if kept {
                continue;
            }
            let is_dir = meta.kind == Kind::Dir;
            meta.opaque |= is_dir && opaque;
            let opaque = meta.opaque;
            out.push(Pending {
                rel: rel.clone(),
                meta,
            });
            if is_dir {
                self.scan_dir(&rel, opaque, out)?;
            }
        }
        Ok(())
    }

    /// Directories outside host outputs: empty ones go, deepest first; the others lose their
    /// opaque mark, so the local tree shows through again (V3).
    fn tidy(&self) -> io::Result<()> {
        self.tidy_dir(b"").map(drop)
    }

    /// Whether `dir` is empty afterwards.
    fn tidy_dir(&self, dir: &[u8]) -> io::Result<bool> {
        let mut empty = true;
        for e in self.disk.list(&self.paths.in_upper(dir))? {
            let rel = join(dir, &e.name);
            let p = self.paths.in_upper(&rel);
            let Some(meta) = self.disk.entry_meta(&p, &e)? else {
                continue;
            };
            if meta.kind != Kind::Dir || self.keep.kept(&rel) {
                empty = false;
                continue;
            }
            if self.tidy_dir(&rel)? {
                self.disk.remove(&p)?;
            } else {
                empty = false;
                if meta.opaque {
                    self.disk.set_opaque(&p, false)?;
                }
            }
        }
        Ok(empty)
    }
}

/// Whether each entry below the client's directory `dir` is as `journal` has it. The listings
/// are those its removal needs, the upper ones first: each may take a round trip.
fn unchanged_below(client: &mut dyn Client, dir: &[u8], journal: &Journal) -> io::Result<bool> {
    let mut dirs = VecDeque::from([dir.to_vec()]);
    while let Some(dir) = dirs.pop_front() {
        for (name, now) in client.list(&dir)? {
            let rel = join(&dir, &name);
            let Some(bases) = journal.bases.get(&rel) else {
                return Ok(false);
            };
            let still = if now.is_dir() {
                bases.has_dir()
            } else {
                let target = target_of(client, &rel, Some(now))?;
                bases.still(Some(now), target.as_deref())
            };
            if !still {
                return Ok(false);
            }
            if now.is_dir() {
                dirs.push_back(rel);
            }
        }
    }
    Ok(true)
}

/// Where the build's version of `rel` goes when the client keeps its own: beside it, with the
/// end of a long name cut off, at a UTF-8 character, as a name has at most 255 bytes.
pub(crate) fn aside_name(rel: &[u8]) -> Vec<u8> {
    let mut r = [0u8; 6];
    crate::staging::random(&mut r);
    let id = [&b".acola-build-"[..], acola_proto::hex(&r).as_bytes()].concat();
    let name = rel.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
    let mut end = rel.len().min(name + 255 - id.len());
    while end > name && rel.get(end).is_some_and(|b| b & 0xc0 == 0x80) {
        end -= 1;
    }
    [&rel[..end], &id].concat()
}

/// The names of the agent's union's temporary files in the upper layer.
pub const UNION_TEMP: &[u8] = b".acola-union-";

/// The real disk.
pub struct RealDisk;

pub(crate) fn not_found_ok<T: Default>(r: io::Result<T>) -> io::Result<T> {
    match r {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        r => r,
    }
}

/// Runs `op`, which reads or changes the directory `dir` or its entries: where the build took
/// the owner's permissions for that, with them, and takes them again after it.
fn accessible<T>(dir: &Path, op: impl Fn() -> io::Result<T>) -> io::Result<T> {
    use std::os::unix::fs::PermissionsExt;
    match op() {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let old = std::fs::symlink_metadata(dir)?.permissions();
            let mode = std::fs::Permissions::from_mode(old.mode() | 0o700);
            std::fs::set_permissions(dir, mode)?;
            let done = op();
            std::fs::set_permissions(dir, old)?;
            done
        }
        r => r,
    }
}

/// The directory that holds `p`.
fn dir_of(p: &Path) -> &Path {
    p.parent().unwrap_or(Path::new("."))
}

/// Whether the directory `p`, with `m` its metadata, is opaque.
fn is_opaque(p: &Path, m: &std::fs::Metadata) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let _ = m;
        crate::xattr::opaque_path(p)
    }
    #[cfg(target_os = "freebsd")]
    {
        use std::os::freebsd::fs::MetadataExt;
        let _ = p;
        m.st_flags() & unionfs::OPAQUE != 0
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
    {
        let _ = (p, m);
        false
    }
}

/// Whether the empty file `p` is a whiteout of the agent's union (change macos-overlay U2).
pub(crate) fn is_union_whiteout(p: &Path) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return crate::xattr::whiteout_path(p);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = p;
        false
    }
}

#[cfg(target_os = "freebsd")]
mod unionfs {
    //! A unionfs upper layer (change freebsd-overlay G2): whiteouts are `DT_WHT` entries that
    //! only `getdirentries(2)` shows and only `undelete(2)` removes; opacity is `UF_OPAQUE`.

    use std::ffi::OsStr;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub const OPAQUE: u32 = libc::UF_OPAQUE as u32;
    pub const DT_WHT: u8 = 14;

    unsafe extern "C" {
        fn getdirentries(
            fd: libc::c_int,
            buf: *mut libc::c_char,
            nbytes: libc::size_t,
            basep: *mut libc::off_t,
        ) -> libc::ssize_t;
        fn undelete(path: *const libc::c_char) -> libc::c_int;
    }

    /// The entries of `dir` with their `d_type`, whiteouts included; not `.` and `..`.
    pub fn entries(dir: &Path) -> io::Result<Vec<(Vec<u8>, u8)>> {
        let f = std::fs::File::open(dir)?;
        let mut buf = vec![0u8; 64 * 1024];
        let mut base: libc::off_t = 0;
        let mut out = Vec::new();
        loop {
            // SAFETY: a buffer of the length given.
            let n = unsafe {
                getdirentries(f.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), &mut base)
            };
            match n {
                0 => return Ok(out),
                n if n < 0 => return Err(io::Error::last_os_error()),
                n => parse(&buf[..n as usize], &mut out),
            }
        }
    }

    /// `struct dirent` records as `getdirentries` packs them.
    pub fn parse(buf: &[u8], out: &mut Vec<(Vec<u8>, u8)>) {
        let reclen_at = std::mem::offset_of!(libc::dirent, d_reclen);
        let type_at = std::mem::offset_of!(libc::dirent, d_type);
        let name_at = std::mem::offset_of!(libc::dirent, d_name);
        let mut at = 0;
        while let Some(rec) = buf.get(at..).filter(|r| r.len() > name_at) {
            let len = u16::from_ne_bytes([rec[reclen_at], rec[reclen_at + 1]]) as usize;
            let Some(name) = rec.get(name_at..len) else {
                break;
            };
            let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
            if name != b"." && name != b".." {
                out.push((name.to_vec(), rec[type_at]));
            }
            at += len;
        }
    }

    /// Whether `p` is a whiteout: `lstat` finds none, its directory lists one.
    pub fn is_whiteout(p: &Path) -> io::Result<bool> {
        let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else {
            return Ok(false);
        };
        let name = name.as_bytes();
        Ok(
            super::not_found_ok(super::accessible(dir, || entries(dir)))?
                .iter()
                .any(|(n, t)| n == name && *t == DT_WHT),
        )
    }

    /// Removes the whiteout `p`.
    pub fn remove(p: &Path) -> io::Result<()> {
        let c = crate::platform::c(p)?;
        // SAFETY: a valid C string.
        crate::platform::cvt(unsafe { undelete(c.as_ptr()) }).map(drop)
    }

    /// Removes every whiteout below `dir`.
    pub fn clear(dir: &Path) -> io::Result<()> {
        for (name, t) in super::accessible(dir, || entries(dir))? {
            let p = dir.join(OsStr::from_bytes(&name));
            match t {
                DT_WHT => super::accessible(dir, || remove(&p))?,
                libc::DT_DIR => clear(&p)?,
                _ => {}
            }
        }
        Ok(())
    }
}

impl Disk for RealDisk {
    fn boot_id(&self) -> io::Result<String> {
        #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
        {
            crate::platform::boot_id()
        }
        #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
        Ok("unknown".into())
    }

    fn read(&self, p: &Path) -> io::Result<Option<Vec<u8>>> {
        not_found_ok(std::fs::read(p).map(Some))
    }

    fn put(&self, p: &Path, data: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let mut r = [0u8; 6];
        crate::staging::random(&mut r);
        let tmp = p.with_extension(format!("tmp-{}", acola_proto::hex(&r)));
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, p)?;
        sync_dir(dir_of(p))
    }

    fn append(&self, p: &Path, data: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)?;
        f.write_all(data)?;
        f.sync_data()
    }

    fn remove(&self, p: &Path) -> io::Result<()> {
        not_found_ok(accessible(dir_of(p), || {
            match std::fs::symlink_metadata(p) {
                Ok(m) if m.is_dir() => std::fs::remove_dir(p),
                Ok(_) => std::fs::remove_file(p),
                #[cfg(target_os = "freebsd")]
                Err(e) if e.kind() == io::ErrorKind::NotFound => unionfs::remove(p),
                Err(e) => Err(e),
            }
        }))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        accessible(dir_of(from), || std::fs::rename(from, to))
    }

    fn mkdir_all(&self, p: &Path) -> io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(p)
    }

    fn read_link(&self, p: &Path) -> io::Result<Vec<u8>> {
        Ok(std::fs::read_link(p)?.into_os_string().into_vec())
    }

    fn remove_all(&self, p: &Path) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let Some(m) = not_found_ok(std::fs::symlink_metadata(p).map(Some))? else {
            // A whiteout on unionfs.
            return self.remove(p);
        };
        if !m.is_dir() {
            return accessible(dir_of(p), || std::fs::remove_file(p));
        }
        // The overlay leaves `work/work` with mode 000.
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700))?;
        for name in self.names(p)? {
            self.remove_all(&p.join(OsStr::from_bytes(&name)))?;
        }
        accessible(dir_of(p), || std::fs::remove_dir(p))
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<Entry>> {
        #[cfg(target_os = "freebsd")]
        let entries = accessible(dir, || unionfs::entries(dir)).map(|v| {
            v.into_iter()
                .map(|(name, t)| Entry {
                    name,
                    whiteout: t == unionfs::DT_WHT,
                })
                .collect()
        });
        // An overlayfs whiteout is a device: only its `rdev` tells, and `meta` reads that.
        #[cfg(not(target_os = "freebsd"))]
        let entries = accessible(dir, || std::fs::read_dir(dir)).and_then(|r| {
            r.map(|e| {
                Ok(Entry {
                    name: e?.file_name().into_vec(),
                    whiteout: false,
                })
            })
            .collect()
        });
        not_found_ok(entries)
    }

    fn meta(&self, p: &Path) -> io::Result<Option<Meta>> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let m = accessible(dir_of(p), || std::fs::symlink_metadata(p));
        let Some(m) = not_found_ok(m.map(Some))? else {
            #[cfg(target_os = "freebsd")]
            if unionfs::is_whiteout(p)? {
                return Ok(Some(Meta::WHITEOUT));
            }
            return Ok(None);
        };
        let t = m.file_type();
        let kind = if t.is_file() && m.size() == 0 && is_union_whiteout(p) {
            Kind::Whiteout
        } else if t.is_file() {
            Kind::File
        } else if t.is_dir() {
            Kind::Dir
        } else if t.is_symlink() {
            Kind::Symlink
        } else if t.is_char_device() && m.rdev() == 0 {
            Kind::Whiteout
        } else {
            Kind::Other
        };
        let Stamp {
            id,
            mode,
            size,
            mtime,
            ctime,
        } = Stamp::of(&m);
        Ok(Some(Meta {
            kind,
            mode,
            size,
            mtime,
            ctime,
            id,
            nlink: m.nlink(),
            opaque: kind == Kind::Dir && is_opaque(p, &m),
        }))
    }

    fn set_opaque(&self, dir: &Path, on: bool) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            use std::os::fd::AsFd;
            accessible(dir, || {
                crate::xattr::set_opaque(std::fs::File::open(dir)?.as_fd(), on)
            })
        }
        #[cfg(target_os = "freebsd")]
        {
            use std::os::freebsd::fs::MetadataExt;
            let flags = std::fs::symlink_metadata(dir)?.st_flags();
            let flags = if on {
                flags | unionfs::OPAQUE
            } else {
                flags & !unionfs::OPAQUE
            };
            let c = crate::platform::c(dir)?;
            // SAFETY: a valid C string.
            crate::platform::cvt(unsafe { libc::lchflags(c.as_ptr(), flags.into()) }).map(drop)
        }
        #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "macos")))]
        {
            let _ = (dir, on);
            Ok(())
        }
    }

    fn clear_whiteouts(&self, dir: &Path) -> io::Result<()> {
        #[cfg(target_os = "freebsd")]
        return not_found_ok(unionfs::clear(dir));
        #[cfg(not(target_os = "freebsd"))]
        {
            let _ = dir;
            Ok(())
        }
    }

    fn sync(&self, p: &Path) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let f = std::fs::File::open(p)?;
        #[cfg(target_os = "linux")]
        // SAFETY: a valid descriptor.
        let r = unsafe { libc::syncfs(f.as_raw_fd()) };
        #[cfg(not(target_os = "linux"))]
        // SAFETY: a valid descriptor.
        let r = unsafe { libc::fsync(f.as_raw_fd()) };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    std::fs::File::open(dir)?.sync_all()
}

/// What `check_kept` found: the client's versions recorded last time, those of now, and the
/// entries to drop.
struct Check {
    old: BTreeMap<Vec<u8>, Bases>,
    /// The pull manifest: local copies a pull left.
    pulled: crate::pull::Versions,
    seen: Vec<u8>,
    drop: Vec<Vec<u8>>,
}

/// Takes the tree's overlay lock (V8): exclusively, then shared for a plain session once its
/// start is done. Says once on `waiting` when another session holds it.
/// A plain session (`!overlay`) joins plain sessions that run without waiting: shared, and
/// false, as their start settled the state already; it does not join while a session in the
/// mode waits.
pub fn lock_tree(
    paths: &Paths,
    overlay: bool,
    waiting: impl FnOnce(),
) -> io::Result<(crate::workdir::Lock, bool)> {
    use std::fs::{File, TryLockError};
    let got = |r: Result<(), TryLockError>| match r {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    };
    let mut waiting = Some(waiting);
    // Takes `f`, shared or not, saying once on `waiting` if it has to wait.
    let mut take = |f: &File, shared: bool| -> io::Result<()> {
        let free = got(if shared {
            f.try_lock_shared()
        } else {
            f.try_lock()
        })?;
        if !free {
            if let Some(w) = waiting.take() {
                w();
            }
            if shared { f.lock_shared() } else { f.lock() }?;
        }
        Ok(())
    };
    RealDisk.mkdir_all(&paths.state())?;
    let f = crate::workdir::open_lock(&paths.state())?;
    // Every session waiting for the lock exclusively holds the turnstile meanwhile: plain
    // sessions that come later queue behind it instead of joining the plain ones running, and
    // `share_tree` lets no waiter in.
    let turn = crate::workdir::open_lock_at(&paths.turn())?;
    if !overlay {
        take(&turn, true)?;
        if got(f.try_lock())? {
            return Ok((f, true));
        }
        if got(f.try_lock_shared())? {
            return Ok((f, false));
        }
    }
    take(&turn, false)?;
    take(&f, false)?;
    Ok((f, true))
}

/// Turns the tree's lock `f`, held exclusive, shared (V8), unless a session waits for it: flock's
/// conversion lets a waiter in between, which must not settle or mount beside a running build.
/// Waiters hold the turnstile until they have the lock, and newcomers queue behind them.
pub fn share_tree(paths: &Paths, f: &std::fs::File) -> io::Result<()> {
    let turn = crate::workdir::open_lock_at(&paths.turn())?;
    match turn.try_lock_shared() {
        Ok(()) => f.lock_shared(),
        Err(std::fs::TryLockError::WouldBlock) => Ok(()),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Removes the upper layer, the journal and any stale marker; the caller holds the tree's
/// lock. False if there was nothing to remove.
pub fn drop_outputs(disk: &dyn Disk, paths: &Paths) -> io::Result<bool> {
    let mut any = false;
    for p in [paths.upper(), paths.journal()] {
        if disk.meta(&p)?.is_some() {
            disk.remove_all(&p)?;
            any = true;
        }
    }
    for p in markers(disk, paths)? {
        disk.remove(&p)?;
    }
    disk.mkdir_all(&paths.upper())?;
    disk.sync(&paths.state())?;
    Ok(any)
}

/// An interrupted session's results may not all be back: its marker is left, or its log of what it
/// streamed, or the mark of unsent results, or the state cannot be read. Under the tree's lock no
/// session runs.
pub(crate) fn unsettled(work: &Path) -> bool {
    let paths = Paths { work: work.into() };
    markers(&RealDisk, &paths).map_or(true, |m| !m.is_empty())
        || [crate::pull::streamed_path, crate::pull::unsent_path]
            .iter()
            .any(|path| path(work).try_exists().unwrap_or(true))
}

/// The session markers in the state directory.
fn markers(disk: &dyn Disk, paths: &Paths) -> io::Result<Vec<PathBuf>> {
    let state = paths.state();
    Ok(disk
        .names(&state)?
        .into_iter()
        .filter(|n| n.starts_with(b"session-"))
        .map(|n| state.join(OsStr::from_bytes(&n)))
        .collect())
}
