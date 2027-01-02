//! Result applier (design.md D13): the remote's journal applied to the tree in order, file
//! content written to a temporary name and renamed into place, so an output is whole or absent.
//! A file on disk with other hard links is rewritten in place instead, so all its names get the
//! content.
//!
//! A file waits for its content without holding up the journal: the applier keeps the file's
//! names, mode and times as later operations change them, and renames the content into place
//! once the last byte arrives. Operations that cannot be applied are collected for APPLIED and
//! for exit 70.
//!
//! Setuid and setgid are dropped from the modes the applier sets, unless the user keeps them
//! ([`Applier::keep_setid`]): the build host decides content, so it must not make a program that
//! runs as the user's group or as the user. Setgid stays on a directory, where it only gives new
//! files the directory's group.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use acola_proto::{
    Applied, AppliedOutput, ApplyError, DeltaEnd, HashAnswer, Kind, LocalMsg, NodeRef, RemoteMsg,
    Signature,
};

use crate::delta;
use crate::node::{Located, Tree};
use crate::platform::{
    self, AsFd, BorrowedFd, FileExt, OwnedFd, RawEntry, Stat, err, errno, rename_flags,
};
use crate::serve::Transport;

/// A journal operation (U3), owned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Op {
    pub seq: u64,
    pub kind: OpKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpKind {
    Create {
        parent: NodeRef,
        name: Vec<u8>,
        object: NodeRef,
        mode: u32,
    },
    Mkdir {
        parent: NodeRef,
        name: Vec<u8>,
        object: NodeRef,
        mode: u32,
    },
    Symlink {
        parent: NodeRef,
        name: Vec<u8>,
        object: NodeRef,
        target: Vec<u8>,
    },
    Link {
        parent: NodeRef,
        name: Vec<u8>,
        object: NodeRef,
    },
    Unlink {
        parent: NodeRef,
        name: Vec<u8>,
    },
    Rmdir {
        parent: NodeRef,
        name: Vec<u8>,
    },
    Rename {
        parent: NodeRef,
        name: Vec<u8>,
        new_parent: NodeRef,
        new_name: Vec<u8>,
        flags: u32,
    },
    SetAttr {
        object: NodeRef,
        mode: Option<u32>,
        size: Option<u64>,
        atime: Option<i64>,
        mtime: Option<i64>,
    },
    CloseWrite {
        object: NodeRef,
        content: u64,
        size: u64,
        hash: Option<[u8; 32]>,
        /// The agent takes a delta: a file this replaces is answered with its signature.
        delta: bool,
    },
}

impl Op {
    /// The journal operation a message carries.
    pub fn from_msg(msg: &RemoteMsg<'_>) -> Option<Op> {
        use OpKind::*;
        let (seq, kind) = match msg {
            RemoteMsg::Create(m) => (
                m.seq,
                Create {
                    parent: m.parent,
                    name: m.name.to_vec(),
                    object: m.object,
                    mode: m.mode,
                },
            ),
            RemoteMsg::Mkdir(m) => (
                m.seq,
                Mkdir {
                    parent: m.parent,
                    name: m.name.to_vec(),
                    object: m.object,
                    mode: m.mode,
                },
            ),
            RemoteMsg::Symlink(m) => (
                m.seq,
                Symlink {
                    parent: m.parent,
                    name: m.name.to_vec(),
                    object: m.object,
                    target: m.target.to_vec(),
                },
            ),
            RemoteMsg::Link(m) => (
                m.seq,
                Link {
                    parent: m.parent,
                    name: m.name.to_vec(),
                    object: m.object,
                },
            ),
            RemoteMsg::Unlink(m) => (
                m.seq,
                Unlink {
                    parent: m.parent,
                    name: m.name.to_vec(),
                },
            ),
            RemoteMsg::Rmdir(m) => (
                m.seq,
                Rmdir {
                    parent: m.parent,
                    name: m.name.to_vec(),
                },
            ),
            RemoteMsg::Rename(m) => (
                m.seq,
                Rename {
                    parent: m.parent,
                    name: m.name.to_vec(),
                    new_parent: m.new_parent,
                    new_name: m.new_name.to_vec(),
                    flags: m.flags,
                },
            ),
            RemoteMsg::SetAttr(m) => (
                m.seq,
                SetAttr {
                    object: m.object,
                    mode: m.mode,
                    size: m.size,
                    atime: m.atime,
                    mtime: m.mtime,
                },
            ),
            RemoteMsg::CloseWrite(m) => (
                m.seq,
                CloseWrite {
                    object: m.object,
                    content: m.content,
                    size: m.size,
                    hash: m.hash,
                    delta: m.delta == Some(true),
                },
            ),
            _ => return None,
        };
        Some(Op { seq, kind })
    }
}

/// An operation that could not be applied: exit 70 lists them (D13).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub seq: u64,
    /// Linux errno.
    pub errno: u32,
    /// The paths involved and what went wrong.
    pub detail: String,
    /// A file changed here, kept as it is (D13): decided, not lost, so nothing to send again.
    pub kept: bool,
}

/// What APPLIED reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub seq: u64,
    pub errors: Vec<Failure>,
    pub outputs: Vec<AppliedOutput>,
    pub hashed: Vec<HashAnswer>,
    /// Answers to hashed CLOSE_WRITEs that asked for a delta (delta-copy-back D3).
    pub signatures: Vec<Sums>,
    pub delta_ends: Vec<DeltaEnd>,
}

/// SIGNATURE, owned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sums {
    pub content: u64,
    pub size: u64,
    pub block: u32,
    pub sums: Vec<u8>,
}

impl Sums {
    pub fn msg(&self) -> Signature<'_> {
        Signature {
            content: self.content,
            size: self.size,
            block: self.block,
            sums: &self.sums,
        }
    }
}

impl Report {
    pub fn send(&self, out: &dyn Transport) -> io::Result<()> {
        let errors = self
            .errors
            .iter()
            .map(|f| ApplyError {
                seq: f.seq,
                errno: f.errno,
                detail: f.detail.as_bytes(),
            })
            .collect();
        out.send(&LocalMsg::Applied(Applied {
            seq: self.seq,
            errors,
            outputs: self.outputs.clone(),
            hashed: self.hashed.clone(),
        }))?;
        for s in &self.signatures {
            out.send(&LocalMsg::Signature(s.msg()))?;
        }
        for e in &self.delta_ends {
            out.send(&LocalMsg::DeltaEnd(e.clone()))?;
        }
        Ok(())
    }
}

type Name = (NodeRef, Box<[u8]>);

const S_ISUID: u32 = 0o4000;
const S_ISGID: u32 = 0o2000;
/// The owner's read, write and search permission, which a directory keeps until the end of the
/// session so the files on their way into it can be placed: the applier opens directories to
/// read them, and creates and renames files in them.
const HOLD: u32 = 0o700;

/// CLOSE_WRITE's content: its id, size and journal sequence number.
#[derive(Clone, Copy)]
struct Content {
    id: u64,
    size: u64,
    seq: u64,
}

/// A file whose content has not been put in place yet.
#[derive(Default)]
struct Pending {
    /// Where the content goes first, then further hard links. Parents are local NodeRefs.
    names: Vec<Name>,
    /// Names that still hold an object on disk that the content replaces: the file's own old
    /// content, or a file the build renamed one of its names over.
    replaced: HashSet<Name>,
    /// A file on disk with other hard links: the content is written into this object, so every
    /// name gets it. `names` is then empty.
    inode: Option<NodeRef>,
    /// The operation that made it pending: CREATE, or CLOSE_WRITE of a file on disk.
    seq: u64,
    mode: Option<u32>,
    content: Option<Content>,
    truncate: Option<u64>,
    atime: Option<i64>,
    mtime: Option<i64>,
}

/// The client file a delta is built against (delta-copy-back D3), open since its signature.
struct Base {
    file: File,
    /// Its directory.
    parent: NodeRef,
    /// Size, mtime and ctime when it was summed: a change since asks for the whole file.
    seen: (u64, i64, i64),
    block: u32,
    /// The content's hash, from CLOSE_WRITE.
    hash: [u8; 32],
}

/// Content arriving in WDATA, in a temporary file.
struct Upload {
    file: File,
    parent: NodeRef,
    dir: OwnedFd,
    name: Box<[u8]>,
    received: u64,
}

/// What a remote id stands for once its operation was applied.
#[derive(Clone, Copy)]
enum Object {
    Local(NodeRef),
    Failed,
    /// Removed before its content was put in place: later operations on it have nothing to do.
    Gone,
}

/// An operation that did not apply: reported with its paths, or skipped because an earlier
/// failure was reported.
enum Fail {
    Skip,
    Err(io::Error, String),
    /// A file changed here during the build, kept as it is (ESTALE): its object fails, so
    /// later operations leave it alone.
    Kept(String),
}

type Step = Result<(), Fail>;

/// Attaches the path an error is about.
trait At<T> {
    fn at(self, path: impl FnOnce() -> String) -> Result<T, Fail>;
}

impl<T> At<T> for io::Result<T> {
    fn at(self, path: impl FnOnce() -> String) -> Result<T, Fail> {
        self.map_err(|e| fail_at(e, path()))
    }
}

fn fail_at(e: io::Error, path: String) -> Fail {
    let detail = format!("{path}: {e}");
    Fail::Err(e, detail)
}

fn collision(path: String, other: String) -> Fail {
    Fail::Err(
        err(errno::EEXIST),
        format!("{path} and {other}: names that differ only in case"),
    )
}

pub struct Applier {
    tree: Arc<Tree>,
    next_seq: u64,
    queued: BTreeMap<u64, Op>,
    objects: HashMap<NodeRef, Object>,
    pending: HashMap<NodeRef, Pending>,
    by_name: HashMap<Name, NodeRef>,
    /// Object on disk → the pending file rewritten in place into it.
    in_place: HashMap<NodeRef, NodeRef>,
    /// Content id → the pending file it belongs to.
    owners: HashMap<u64, NodeRef>,
    uploads: HashMap<u64, Upload>,
    /// The file whose CLOSE_WRITE was the last operation applied: its times come with the next
    /// one, and it is put in place with them, so a client killed in between leaves no file with
    /// another time than the build host's record of it. At the end it counts as not arrived.
    closed: Option<NodeRef>,
    /// Content of files removed before it arrived: its WDATA is dropped.
    dropped: HashSet<u64>,
    /// Content whose upload failed before its CLOSE_WRITE: the failure, reported with it.
    broken: HashMap<u64, Fail>,
    failures: Vec<Failure>,
    /// Failures already in a report.
    reported: usize,
    outputs: Vec<AppliedOutput>,
    /// Answers to hashed CLOSE_WRITEs not reported yet.
    hashed: Vec<HashAnswer>,
    /// Contents coming as a delta, by content id.
    bases: HashMap<u64, Base>,
    signatures: Vec<Sums>,
    delta_ends: Vec<DeltaEnd>,
    /// Set by [`Applier::finish`], or by another thread through [`Applier::stopper`].
    stopped: Arc<AtomicBool>,
    /// Setuid and setgid in the build's modes are applied (`--keep-setid`).
    keep_setid: bool,
    durable: Option<Durable>,
    /// Directories given a mode without the owner's read, write or search permission: they keep
    /// all three until [`Applier::finish`], so files still on the way can be placed in them. The mode and
    /// the operation that set it.
    held_modes: HashMap<NodeRef, (u32, u64)>,
    /// Called before each piece of a file is hashed.
    #[cfg(test)]
    pub(crate) on_hash: Option<Box<dyn FnMut() + Send>>,
    /// Called before a file is opened to be rewritten in place.
    #[cfg(test)]
    pub(crate) on_open: Option<Box<dyn Fn() + Send>>,
    /// Called after a read-only file was made writable, before it is opened to be rewritten.
    #[cfg(test)]
    pub(crate) on_writable: Option<Box<dyn Fn() + Send>>,
}

/// Durable applies (overlay-mode V5): each file synced before its rename, its directory recorded
/// in the log before a temporary file is made there (the set: those noted), the volume flushed at
/// the end once a file was synced.
struct Durable {
    log: std::sync::Mutex<(crate::templog::TempLog, HashSet<NodeRef>)>,
    /// Files of later journal operations need no sync: the build ran without the overlay (PLAIN).
    plain_after: Arc<AtomicU64>,
    synced: AtomicBool,
}

impl Applier {
    /// The journal's first sequence number is 1.
    pub fn new(tree: Arc<Tree>) -> Applier {
        Applier {
            tree,
            next_seq: 1,
            queued: BTreeMap::new(),
            objects: HashMap::new(),
            pending: HashMap::new(),
            by_name: HashMap::new(),
            in_place: HashMap::new(),
            owners: HashMap::new(),
            uploads: HashMap::new(),
            closed: None,
            dropped: HashSet::new(),
            broken: HashMap::new(),
            failures: Vec::new(),
            reported: 0,
            outputs: Vec::new(),
            hashed: Vec::new(),
            bases: HashMap::new(),
            signatures: Vec::new(),
            delta_ends: Vec::new(),
            stopped: Arc::default(),
            keep_setid: false,
            durable: None,
            held_modes: HashMap::new(),
            #[cfg(test)]
            on_hash: None,
            #[cfg(test)]
            on_open: None,
            #[cfg(test)]
            on_writable: None,
        }
    }

    /// Applies setuid and setgid as the build sets them; by default they are dropped.
    #[must_use]
    pub fn keep_setid(mut self, keep: bool) -> Applier {
        self.keep_setid = keep;
        self
    }

    /// Makes applies durable when given a log, recording temporary files' directories in it;
    /// files of journal operations after `plain_after` are not synced.
    #[must_use]
    pub fn durable(
        mut self,
        log: Option<crate::templog::TempLog>,
        plain_after: Arc<AtomicU64>,
    ) -> Applier {
        self.durable = log.map(|l| Durable {
            log: std::sync::Mutex::new((l, HashSet::new())),
            plain_after,
            synced: AtomicBool::new(false),
        });
        self
    }

    /// Whether a file was synced.
    pub(crate) fn synced(&self) -> bool {
        self.durable
            .as_ref()
            .is_some_and(|d| d.synced.load(Ordering::Relaxed))
    }

    /// Syncs `f`, of journal operation `seq`, before it is renamed into place, when that
    /// result is to be durable.
    fn sync(&self, f: &File, seq: u64) -> io::Result<()> {
        match &self.durable {
            Some(d) if seq <= d.plain_after.load(Ordering::Relaxed) => {
                d.synced.store(true, Ordering::Relaxed);
                platform::sync_file(f.as_fd())
            }
            _ => Ok(()),
        }
    }

    /// The permission bits of `mode` to set on an object of `kind`: without
    /// [`Applier::keep_setid`], setuid and setgid are dropped, but setgid stays on a directory.
    fn allowed(&self, mode: u32, kind: Kind) -> u32 {
        let mode = mode & 0o7777;
        match (self.keep_setid, kind) {
            (true, _) => mode,
            (false, Kind::Dir) => mode & !S_ISUID,
            (false, _) => mode & !(S_ISUID | S_ISGID),
        }
    }

    /// [`Applier::allowed`] for an object whose content stays as it is: set-id bits it already
    /// has (`had`) stay if the build keeps them.
    fn kept(&self, mode: u32, kind: Kind, had: u32) -> u32 {
        self.allowed(mode, kind) | (mode & had & (S_ISUID | S_ISGID))
    }

    /// A flag that stops the applier when set, from any thread: journal operations and WDATA
    /// are ignored from then on, and a file being hashed stops being hashed (it counts as not
    /// the same). An operation in progress otherwise completes, so a file rewritten in place is
    /// not left partial. [`Applier::finish`] sets it too.
    pub fn stopper(&self) -> Arc<AtomicBool> {
        self.stopped.clone()
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Takes a journal operation; operations apply in sequence order.
    pub fn journal(&mut self, op: Op) {
        if self.is_stopped() || op.seq < self.next_seq {
            return;
        }
        self.queued.insert(op.seq, op);
        while !self.is_stopped()
            && let Some(op) = self.queued.remove(&self.next_seq)
        {
            self.next_seq += 1;
            let seq = op.seq;
            let times =
                matches!(op.kind, OpKind::SetAttr { object, .. } if Some(object) == self.closed);
            if !times {
                self.place_closed();
            }
            let result = self.apply(op);
            self.report_fail(seq, result);
            if times {
                self.place_closed();
            }
        }
    }

    /// Puts a file that waited for its times in place, if its content is there.
    fn place_closed(&mut self) {
        if let Some(obj) = self.closed.take() {
            self.try_place(obj);
        }
    }

    /// Takes WDATA: `bytes` at `offset` of content `content`.
    pub fn data(&mut self, content: u64, offset: u64, bytes: &[u8]) {
        if self.is_stopped() || self.dropped.contains(&content) {
            return;
        }
        let owner = self.owners.get(&content).copied();
        if !self.has_upload(content, owner) {
            return;
        }
        let up = self.uploads.get_mut(&content).unwrap();
        if let Err(f) = up
            .file
            .write_all_at(bytes, offset)
            .at(|| "writing an upload".into())
        {
            return self.drop_content(content, f);
        }
        up.received += bytes.len() as u64;
        if let Some(obj) = owner {
            self.try_place(obj);
        }
    }

    /// Makes sure `content` has its temporary file; false when it could not be made, and the
    /// content was dropped.
    fn has_upload(&mut self, content: u64, owner: Option<NodeRef>) -> bool {
        if self.uploads.contains_key(&content) {
            return true;
        }
        // In the target directory, or the root while the CLOSE_WRITE has not arrived.
        let pending = owner.map(|o| &self.pending[&o]);
        let dir = pending
            .and_then(|p| p.names.first())
            .map_or(self.tree.root(), |n| n.0);
        let up = self
            .temp(dir, content, pending.map(|p| p.seq))
            .at(|| "temporary file for an upload".into());
        match up {
            Ok(up) => {
                self.uploads.insert(content, up);
                true
            }
            Err(f) => {
                self.drop_content(content, f);
                false
            }
        }
    }

    /// Takes DELTA (delta-copy-back D3): `parts` from `offset` of content `content`, built from
    /// its base. A base that changed since its signature, or parts that do not fit it, ask for
    /// the whole file instead.
    pub fn delta(&mut self, content: u64, offset: u64, parts: &[delta::Part]) {
        if self.is_stopped() || self.dropped.contains(&content) {
            return;
        }
        let Some(owner) = self.owners.get(&content).copied() else {
            return;
        };
        // Without a base: not a delta, or given up for the whole file, whose late frames go.
        if !self.bases.contains_key(&content) || !self.has_upload(content, Some(owner)) {
            return;
        }
        let size = self.pending[&owner].content.map_or(0, |c| c.size);
        let (base, up) = (&self.bases[&content], &self.uploads[&content]);
        match write_delta(base, &up.file, offset, size, parts) {
            Ok(Some(n)) => {
                self.uploads.get_mut(&content).unwrap().received += n;
                self.try_place(owner);
            }
            Ok(None) => self.refetch(content),
            Err(e) => self.drop_content(content, fail_at(e, "writing an upload".into())),
        }
    }

    /// Gives up on a delta: the agent sends the whole file, into an emptied temporary file.
    fn refetch(&mut self, content: u64) {
        self.end_delta(content, true);
        if let Some(up) = self.uploads.get_mut(&content) {
            up.received = 0;
            if let Err(e) = up.file.set_len(0) {
                self.drop_content(content, fail_at(e, "emptying an upload".into()));
            }
        }
    }

    /// Asks for the whole file where a delta's base is open below `dir`, which would keep `dir`
    /// from being renamed.
    fn close_bases(&mut self, dir: NodeRef) {
        let Ok(mut above) = self.tree.path_bytes(dir) else {
            return;
        };
        above.push(b'/');
        let below = |b: &Base| {
            let parent = self.tree.path_bytes(b.parent);
            parent.is_ok_and(|p| [&p[..], b"/"].concat().starts_with(&above))
        };
        let open: Vec<u64> = (self.bases.iter())
            .filter(|(_, b)| below(b))
            .map(|(c, _)| *c)
            .collect();
        for content in open {
            self.refetch(content);
        }
    }

    /// The delta of `content`, if it comes as one, is over: DELTA_END tells the agent.
    fn end_delta(&mut self, content: u64, refetch: bool) {
        if self.bases.remove(&content).is_some() {
            self.delta_ends.push(DeltaEnd { content, refetch });
        }
    }

    /// Answers a hashed CLOSE_WRITE whose content the file at `obj`'s target does not hold with
    /// that file's signature, when it can be a base (delta-copy-back D2). True if so.
    fn sign(&mut self, obj: NodeRef, c: Content, hash: [u8; 32]) -> bool {
        if c.size < delta::MIN {
            return false;
        }
        let Some((parent, name)) = self.replaced_name(obj) else {
            return false;
        };
        let stopped = self.stopped.clone();
        let signed = self.tree.dir_fd(parent).and_then(|dir| {
            let file = platform::open_read_at(dir.as_fd(), &name)?;
            let st = platform::fstat(file.as_fd())?;
            let block = delta::block_size(st.size);
            if st.kind != Kind::File
                || st.size < delta::MIN
                || delta::blocks(st.size, block) > delta::MAX_BLOCKS
            {
                return Ok(None);
            }
            let sums =
                delta::signature(&file, st.size, block, &|| stopped.load(Ordering::Relaxed))?;
            Ok(sums.map(|sums| (file, st, block, sums)))
        });
        let Ok(Some((file, st, block, sums))) = signed else {
            return false;
        };
        self.bases.insert(
            c.id,
            Base {
                file,
                parent,
                seen: (st.size, st.mtime, st.ctime),
                block,
                hash,
            },
        );
        self.signatures.push(Sums {
            content: c.id,
            size: st.size,
            block,
            sums,
        });
        true
    }

    /// Gives up on a content after an error: its file fails, reported with its CLOSE_WRITE.
    fn drop_content(&mut self, content: u64, f: Fail) {
        self.discard(content);
        self.dropped.insert(content);
        match self.owners.get(&content).copied() {
            Some(obj) => self.fail_pending(obj, f),
            None => {
                self.broken.insert(content, f);
            }
        }
    }

    /// A pending file that cannot be put in place: reported, and later operations on it skipped.
    fn fail_pending(&mut self, obj: NodeRef, f: Fail) {
        let Some(p) = self.pending.get(&obj) else {
            return;
        };
        let seq = p.content.map_or(p.seq, |c| c.seq);
        self.drop_file(obj);
        self.mark_failed(obj);
        self.report_fail(seq, Err(f));
    }

    /// What APPLIED should say now; errors and outputs are reported once.
    pub fn report(&mut self) -> Report {
        let done = self.next_seq - 1;
        let waiting = self
            .pending
            .values()
            .filter_map(|p| p.content)
            .map(|c| c.seq - 1)
            .min();
        let errors = self.failures[self.reported..].to_vec();
        self.reported = self.failures.len();
        Report {
            seq: waiting.map_or(done, |w| w.min(done)),
            errors,
            outputs: std::mem::take(&mut self.outputs),
            hashed: std::mem::take(&mut self.hashed),
            signatures: std::mem::take(&mut self.signatures),
            delta_ends: std::mem::take(&mut self.delta_ends),
        }
    }

    /// Whether [`Applier::report`] has errors, outputs or hash answers not reported yet.
    pub fn has_news(&self) -> bool {
        self.failures.len() > self.reported
            || !self.outputs.is_empty()
            || !self.hashed.is_empty()
            || !self.signatures.is_empty()
            || !self.delta_ends.is_empty()
    }

    /// Every failure so far.
    pub fn failures(&self) -> &[Failure] {
        &self.failures
    }

    /// Ends the session: a file still waiting for its content is a failure; temporary files go;
    /// directories get the modes held for them. Nothing is applied after it.
    pub fn finish(&mut self) -> &[Failure] {
        self.stopped.store(true, Ordering::Relaxed);
        let waiting: Vec<NodeRef> = self.pending.keys().copied().collect();
        for obj in waiting {
            let detail = format!("{}: content never arrived", self.pending_path(obj));
            self.fail_pending(obj, Fail::Err(err(errno::EIO), detail));
        }
        // Removing a temporary file needs its directory's write permission.
        self.discard_all();
        self.release_modes();
        if self.synced()
            && let Err(e) = platform::sync_volume(self.tree.root_fd())
        {
            self.failures.push(Failure {
                seq: 0,
                errno: platform::linux_errno(&e),
                detail: format!("syncing the results to disk: {e}"),
                kept: false,
            });
        }
        &self.failures
    }

    /// Sets the modes held for directories, deepest first: a parent that loses its search
    /// permission would hide the directories below it.
    fn release_modes(&mut self) {
        let mut held: Vec<(NodeRef, (u32, u64))> =
            std::mem::take(&mut self.held_modes).into_iter().collect();
        held.sort_by_cached_key(|(node, _)| std::cmp::Reverse(self.tree.depth(*node)));
        for (node, (mode, seq)) in held {
            let set = self
                .tree
                .locate(node)
                .and_then(|l| platform::set_mode_at(l.dir.as_fd(), &l.name, mode));
            // A directory removed here meanwhile has no mode to get.
            match set {
                Err(e) if matches!(e.raw_os_error(), Some(errno::ENOENT | errno::ESTALE)) => {}
                set => self.report_fail(seq, set.at(|| self.tree.display(node))),
            }
        }
    }

    /// Directory `node` was given `mode | HOLD` for `mode`, by operation `seq`: a mode without
    /// the owner's read, write or search permission is held until [`Applier::finish`]. A later
    /// mode replaces a held one.
    fn held_dir_mode(&mut self, node: NodeRef, mode: u32, seq: u64) {
        if mode | HOLD == mode {
            self.held_modes.remove(&node);
        } else {
            self.held_modes.insert(node, (mode, seq));
        }
    }

    fn report_fail(&mut self, seq: u64, result: Step) {
        let (errno, detail, kept) = match result {
            Err(Fail::Err(e, detail)) => (platform::linux_errno(&e), detail, false),
            Err(Fail::Kept(detail)) => (platform::linux_errno(&err(errno::ESTALE)), detail, true),
            Ok(()) | Err(Fail::Skip) => return,
        };
        self.failures.push(Failure {
            seq,
            errno,
            detail,
            kept,
        });
    }

    /// Whether `st`, a file or symlink about to be replaced, removed or truncated, is not the one
    /// the build saw: changed here during the build, or put there (D13).
    fn changed_here(&self, st: &Stat) -> bool {
        match st.kind {
            Kind::File => !self.tree.unchanged(st),
            Kind::Symlink => !self.tree.known(st),
            _ => false,
        }
    }

    /// The failure for a file changed here, kept as it is; `then` says what became of the
    /// build's file, if anything.
    fn kept_here(&self, parent: NodeRef, name: &[u8], then: Option<String>) -> Fail {
        let path = self.tree.display_in(parent, name);
        Fail::Kept(match then {
            Some(t) => format!("{path}: changed here during the build; kept; {t}"),
            None => format!("{path}: changed here during the build; kept"),
        })
    }

    /// Whether `name` in `dir` holds a file changed here.
    fn changed_at(&self, dir: BorrowedFd, name: &[u8]) -> bool {
        platform::stat_at(dir, name).is_ok_and(|st| self.changed_here(&st))
    }

    /// Puts the build's version of `name` in `dir` beside the file changed here, as
    /// `<name>.acola-build-<content id>`: the upload, with `mode` and the pending times, or an
    /// empty file. Returns the failure to report.
    fn set_aside(
        &self,
        p: &Pending,
        up: Option<&Upload>,
        mode: Option<u32>,
        dir: BorrowedFd,
        parent: NodeRef,
        name: &[u8],
    ) -> Fail {
        let content = p.content.map_or(0, |c| c.id);
        let put_at = |aside: &[u8]| match up {
            Some(up) => set_attrs(&up.file, p.truncate, mode, p.atime, p.mtime).and_then(|()| {
                platform::rename_at(
                    up.dir.as_fd(),
                    &up.name,
                    dir,
                    aside,
                    rename_flags::NOREPLACE,
                )
            }),
            None => platform::create_excl_at(dir, aside, 0o600)
                .and_then(|f| set_attrs(&f, p.truncate, mode, p.atime, p.mtime)),
        };
        // Content ids start again each session: a name an earlier run set aside gets a random
        // part.
        let named = |suffix: String| [name, suffix.as_bytes()].concat();
        let mut aside = named(format!(".acola-build-{content:x}"));
        let mut put = put_at(&aside);
        while put
            .as_ref()
            .is_err_and(|e| e.raw_os_error() == Some(errno::EEXIST))
        {
            put = random_part().and_then(|r| {
                aside = named(format!(".acola-build-{content:x}-{r}"));
                put_at(&aside)
            });
        }
        let then = match put {
            Ok(()) => format!(
                "the build's version is in {}",
                self.tree.display_in(parent, &aside)
            ),
            Err(e) => format!("the build's version is lost: {e}"),
        };
        self.kept_here(parent, name, Some(then))
    }

    /// Where the upload of a file in `parent` waits: beside it, or, where an open file blocks
    /// renames of the directories above it, in the root, which is never renamed.
    fn upload_dir(&self, parent: NodeRef) -> NodeRef {
        if platform::HOLDS_DIRS {
            self.tree.root()
        } else {
            parent
        }
    }

    /// A temporary file, in [`Self::upload_dir`] of `parent`, for the pending file made by
    /// operation `seq` (`None`: not known yet). One after PLAIN's is not synced, so it needs no
    /// record either.
    fn temp(&self, parent: NodeRef, content: u64, seq: Option<u64>) -> io::Result<Upload> {
        let parent = self.upload_dir(parent);
        let dir = self.tree.dir_fd(parent)?;
        if let Some(d) = (self.durable.as_ref())
            .filter(|d| seq.is_none_or(|s| s <= d.plain_after.load(Ordering::Relaxed)))
        {
            let mut g = d.log.lock().unwrap_or_else(|e| e.into_inner());
            let (log, noted) = &mut *g;
            if !noted.contains(&parent) {
                log.note(&self.tree.path_bytes(parent)?)?;
                noted.insert(parent);
            }
        }
        loop {
            let name = temp_name(content)?;
            match platform::create_excl_at(dir.as_fd(), &name, 0o600) {
                Ok(file) => {
                    return Ok(Upload {
                        file,
                        parent,
                        dir,
                        name,
                        received: 0,
                    });
                }
                Err(e) if e.raw_os_error() == Some(errno::EEXIST) => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn discard(&mut self, content: u64) {
        self.end_delta(content, false);
        if let Some(up) = self.uploads.remove(&content) {
            let _ = platform::unlink_at(up.dir.as_fd(), &up.name, false);
        }
    }

    fn discard_all(&mut self) {
        for content in self.uploads.keys().copied().collect::<Vec<_>>() {
            self.discard(content);
        }
    }

    /// A pending file's path, for messages: it has names, or is rewritten in place.
    fn pending_path(&self, obj: NodeRef) -> String {
        let p = &self.pending[&obj];
        p.inode.map_or_else(
            || self.tree.display_in(p.names[0].0, &p.names[0].1),
            |inode| self.tree.display(inode),
        )
    }

    /// The local NodeRef of an object named in the journal: a remote id once its operation was
    /// applied, and a file on disk whose rewrite was placed as a new file, are found by the id
    /// the remote knows.
    fn local(&self, node: NodeRef) -> Result<NodeRef, Fail> {
        match self.objects.get(&node) {
            Some(Object::Local(n)) => Ok(*n),
            Some(Object::Failed | Object::Gone) => Err(Fail::Skip),
            None if !node.is_remote() => Ok(node),
            None => Err(Fail::Err(
                err(errno::ESTALE),
                format!("unknown object {:x}", node.0),
            )),
        }
    }

    fn dir(&self, node: NodeRef) -> Result<OwnedFd, Fail> {
        self.tree.dir_fd(node).at(|| self.tree.display(node))
    }

    fn locate(&self, node: NodeRef) -> Result<Located, Fail> {
        self.tree.locate(node).at(|| self.tree.display(node))
    }

    fn stat_in(&self, dir: BorrowedFd, parent: NodeRef, name: &[u8]) -> Result<Stat, Fail> {
        platform::stat_at(dir, name).at(|| self.tree.display_in(parent, name))
    }

    /// Records `name` in `parent` (open as `dir`) in the node table: an object the applier made.
    fn learn_at(&self, parent: NodeRef, dir: BorrowedFd, name: &[u8]) -> Result<NodeRef, Fail> {
        let e = self.entry_at(parent, dir, name)?;
        self.tree
            .learn(parent, &e)
            .at(|| self.tree.display_in(parent, name))
    }

    /// Records `name` in `parent` (open as `dir`), a name the applier gave an object by a rename
    /// or a link: a change made here to the object before is still seen.
    fn learn_name_at(
        &self,
        parent: NodeRef,
        dir: BorrowedFd,
        name: &[u8],
    ) -> Result<NodeRef, Fail> {
        let e = self.entry_at(parent, dir, name)?;
        self.tree
            .learn_name(parent, &e)
            .at(|| self.tree.display_in(parent, name))
    }

    fn entry_at(&self, parent: NodeRef, dir: BorrowedFd, name: &[u8]) -> Result<RawEntry, Fail> {
        Ok(RawEntry {
            name: name.to_vec(),
            stat: self.stat_in(dir, parent, name)?,
            mount_point: false,
        })
    }

    fn apply(&mut self, Op { seq, kind }: Op) -> Step {
        match kind {
            OpKind::Create {
                parent,
                name,
                object,
                mode,
            } => {
                let parent = self
                    .local(parent)
                    .inspect_err(|_| self.mark_failed(object))?;
                let key: Name = (parent, name.into());
                self.drop_name(&key);
                self.add_pending(
                    object,
                    Pending {
                        names: vec![key],
                        seq,
                        mode: Some(mode),
                        ..Pending::default()
                    },
                );
                Ok(())
            }
            OpKind::Mkdir {
                parent,
                name,
                object,
                mode,
            } => {
                let mode = self.allowed(mode, Kind::Dir);
                self.make(parent, &name, object, |d, n| {
                    platform::mkdir_at(d, n, 0o700)?;
                    platform::set_mode_at(d, n, mode | HOLD)
                })?;
                if let Some(Object::Local(node)) = self.objects.get(&object).copied() {
                    self.held_dir_mode(node, mode, seq);
                }
                Ok(())
            }
            OpKind::Symlink {
                parent,
                name,
                object,
                target,
            } => self.make(parent, &name, object, |d, n| {
                platform::symlink_at(&target, d, n)
            }),
            OpKind::Link {
                parent,
                name,
                object,
            } => self.link(parent, name, object),
            OpKind::Unlink { parent, name } => self.remove(parent, &name, false),
            OpKind::Rmdir { parent, name } => self.remove(parent, &name, true),
            OpKind::Rename {
                parent,
                name,
                new_parent,
                new_name,
                flags,
            } => self.rename(parent, &name, new_parent, &new_name, flags),
            OpKind::SetAttr {
                object,
                mode,
                size,
                atime,
                mtime,
            } => self.set_attr(seq, object, mode, size, atime, mtime),
            OpKind::CloseWrite {
                object,
                content,
                size,
                hash,
                delta,
            } => self.close_write(
                object,
                Content {
                    id: content,
                    size,
                    seq,
                },
                hash,
                delta,
            ),
        }
    }

    fn mark_failed(&mut self, object: NodeRef) {
        if object.is_remote() {
            self.objects.insert(object, Object::Failed);
        }
    }

    fn add_pending(&mut self, object: NodeRef, p: Pending) {
        for n in &p.names {
            self.by_name.insert(n.clone(), object);
        }
        if let Some(inode) = p.inode {
            self.in_place.insert(inode, object);
        }
        self.pending.insert(object, p);
    }

    /// Takes a pending file out of the indexes.
    fn take_pending(&mut self, obj: NodeRef) -> Option<Pending> {
        let p = self.pending.remove(&obj)?;
        for n in &p.names {
            self.by_name.remove(n);
        }
        if let Some(inode) = p.inode {
            self.in_place.remove(&inode);
        }
        if let Some(c) = p.content {
            self.owners.remove(&c.id);
        }
        Some(p)
    }

    /// MKDIR and SYMLINK: made at once, nothing to wait for.
    fn make(
        &mut self,
        parent: NodeRef,
        name: &[u8],
        object: NodeRef,
        f: impl FnOnce(BorrowedFd, &[u8]) -> io::Result<()>,
    ) -> Step {
        let node = self
            .made(parent, name, f)
            .inspect_err(|_| self.mark_failed(object))?;
        self.objects.insert(object, Object::Local(node));
        Ok(())
    }

    fn made(
        &self,
        parent: NodeRef,
        name: &[u8],
        f: impl FnOnce(BorrowedFd, &[u8]) -> io::Result<()>,
    ) -> Result<NodeRef, Fail> {
        let parent = self.local(parent)?;
        let dir = self.dir(parent)?;
        f(dir.as_fd(), name).map_err(|e| self.exists_error(e, parent, dir.as_fd(), name))?;
        self.learn_at(parent, dir.as_fd(), name)
    }

    /// The failure for an error of creating `name`: on a volume that ignores case, an EEXIST may
    /// be a case collision, which names both paths (D13).
    fn exists_error(&self, e: io::Error, parent: NodeRef, dir: BorrowedFd, name: &[u8]) -> Fail {
        let path = self.tree.display_in(parent, name);
        if e.raw_os_error() == Some(errno::EEXIST)
            && let Some(other) = self.case_twin(dir, name)
        {
            return collision(path, self.tree.display_in(parent, &other));
        }
        fail_at(e, path)
    }

    /// The name of another entry of `dir` that is the object `name` finds: on a case-insensitive
    /// directory, `Out.txt` for `out.txt`. None if `name` itself is listed, or nothing is there.
    fn case_twin(&self, dir: BorrowedFd, name: &[u8]) -> Option<Vec<u8>> {
        if platform::case_sensitive(dir) {
            return None;
        }
        let st = platform::stat_at(dir, name).ok()?;
        let entries = platform::list(dir, st.mount).ok()?;
        if entries.iter().any(|e| e.name == name) {
            return None;
        }
        entries
            .into_iter()
            .find(|e| e.stat.ino == st.ino)
            .map(|e| e.name)
    }

    fn link(&mut self, parent: NodeRef, name: Vec<u8>, object: NodeRef) -> Step {
        let parent = self.local(parent)?;
        let key: Name = (parent, name.into());
        // A file rewritten in place is on disk: it is linked there.
        if let Some(p) = self.pending.get_mut(&object).filter(|p| p.inode.is_none()) {
            p.names.push(key.clone());
            self.by_name.insert(key, object);
            return Ok(());
        }
        if let Some(Object::Gone) = self.objects.get(&object) {
            return Err(Fail::Err(
                err(errno::ENOENT),
                format!(
                    "{}: a link to a file removed before its content arrived",
                    self.tree.display_in(parent, &key.1)
                ),
            ));
        }
        let l = self.locate(self.local(object)?)?;
        let dir = self.dir(parent)?;
        platform::link_at(l.dir.as_fd(), &l.name, dir.as_fd(), &key.1)
            .map_err(|e| self.exists_error(e, parent, dir.as_fd(), &key.1))?;
        self.learn_name_at(parent, dir.as_fd(), &key.1).map(drop)
    }

    /// Removes one name from a pending file; without names it is gone, content and all. Returns
    /// whether the name held something on disk, if it was a pending file's.
    fn drop_name(&mut self, key: &Name) -> Option<bool> {
        let obj = self.by_name.remove(key)?;
        let p = self.pending.get_mut(&obj)?;
        let first = p.names.first() == Some(key);
        let on_disk = p.replaced.remove(key);
        p.names.retain(|n| n != key);
        if p.names.is_empty() {
            self.drop_file(obj);
        } else if first {
            self.follow(obj);
        }
        Some(on_disk)
    }

    fn drop_file(&mut self, obj: NodeRef) {
        if let Some(p) = self.take_pending(obj) {
            if let Some(c) = p.content {
                self.discard(c.id);
                self.dropped.insert(c.id);
            }
            // Journal ids name the remote's objects: a local id stays this file's after its inode
            // is reused.
            self.objects.insert(obj, Object::Gone);
        }
    }

    fn remove(&mut self, parent: NodeRef, name: &[u8], is_dir: bool) -> Step {
        let parent = self.local(parent)?;
        if self.drop_name(&(parent, name.into())) == Some(false) {
            return Ok(());
        }
        let dir = self.dir(parent)?;
        let stat = self.stat_in(dir.as_fd(), parent, name)?;
        if !is_dir && self.changed_here(&stat) {
            return Err(self.kept_here(parent, name, None));
        }
        platform::unlink_at(dir.as_fd(), name, is_dir).at(|| self.tree.display_in(parent, name))?;
        self.unlearn(stat.ino, parent, name);
        self.unlinked(&stat);
        Ok(())
    }

    /// Forgets the link `parent`/`name` of the file with inode `ino`, if it can be a local id.
    fn unlearn(&self, ino: u64, parent: NodeRef, name: &[u8]) {
        if let Some(node) = NodeRef::local(ino) {
            self.tree.unlearn(node, parent, name);
        }
    }

    /// A name of `stat`'s object went from disk: with its last name, a rewrite in place goes too,
    /// and so does a directory's held mode.
    fn unlinked(&mut self, stat: &Stat) {
        if stat.kind == Kind::Dir {
            self.held_modes.remove(&NodeRef(stat.ino));
        }
        if stat.nlink <= 1
            && let Some(obj) = self.in_place.get(&NodeRef(stat.ino)).copied()
        {
            self.drop_file(obj);
        }
    }

    fn rename(
        &mut self,
        parent: NodeRef,
        name: &[u8],
        new_parent: NodeRef,
        new_name: &[u8],
        flags: u32,
    ) -> Step {
        let (parent, new_parent) = (self.local(parent)?, self.local(new_parent)?);
        let (from, to): (Name, Name) = ((parent, name.into()), (new_parent, new_name.into()));
        let tree = self.tree.clone();
        let to_path = || tree.display_in(new_parent, new_name);
        // Linux would take some of them (RENAME_WHITEOUT, which needs privilege), macOS none.
        let unknown = rename_flags::unknown(flags);
        if unknown != 0 {
            return Err(Fail::Err(
                err(errno::EINVAL),
                format!("{}: unknown rename flags {unknown:#x}", to_path()),
            ));
        }
        let exchange = flags & rename_flags::EXCHANGE != 0;
        let source = self.by_name.get(&from).copied();
        if exchange && (source.is_some() || self.by_name.contains_key(&to)) {
            return Err(Fail::Err(
                err(errno::EOPNOTSUPP),
                format!("{}: exchange with a file still uploading", to_path()),
            ));
        }
        let (from_dir, to_dir) = (self.dir(parent)?, self.dir(new_parent)?);
        // What is on disk at the target.
        let target = match platform::stat_at(to_dir.as_fd(), new_name) {
            Ok(st) => Some(st),
            Err(e) if e.raw_os_error() == Some(errno::ENOENT) => None,
            Err(e) => return Err(fail_at(e, to_path())),
        };
        let source_on_disk = source.is_none_or(|o| self.pending[&o].replaced.contains(&from));
        if !source_on_disk && target.is_some() && flags & rename_flags::NOREPLACE != 0 {
            return Err(Fail::Err(
                err(errno::EEXIST),
                format!("{}: exists", to_path()),
            ));
        }
        let source_ino = if source_on_disk {
            let st = self.stat_in(from_dir.as_fd(), parent, name)?;
            if platform::HOLDS_DIRS {
                // An exchange renames the target too.
                let moved = [Some(&st), target.as_ref().filter(|_| exchange)];
                for dir in moved.into_iter().flatten() {
                    if dir.kind == Kind::Dir {
                        self.close_bases(NodeRef(dir.ino));
                    }
                }
            }
            Some(st.ino)
        } else {
            None
        };
        if let Some(t) = &target
            && Some(t.ino) != source_ino
            && let Some(other) = self.case_twin(to_dir.as_fd(), new_name)
        {
            return Err(collision(
                to_path(),
                self.tree.display_in(new_parent, &other),
            ));
        }
        // A pending source is checked against the target when it is put in place.
        if !exchange
            && source_ino.is_some()
            && let Some(t) = &target
            && Some(t.ino) != source_ino
            && self.changed_here(t)
        {
            let from = self.tree.display_in(parent, name);
            let then = format!("the build's file stays at {from}");
            return Err(self.kept_here(new_parent, new_name, Some(then)));
        }
        if let Some(ino) = source_ino {
            platform::rename_at(from_dir.as_fd(), name, to_dir.as_fd(), new_name, flags)
                .at(to_path)?;
            self.unlearn(ino, parent, name);
            let _ = self.learn_name_at(new_parent, to_dir.as_fd(), new_name);
            if exchange && let Some(t) = &target {
                self.unlearn(t.ino, new_parent, new_name);
                let _ = self.learn_name_at(parent, from_dir.as_fd(), name);
            }
        }
        // The target's name goes: now, or when the pending source is put in place.
        if !exchange
            && let Some(t) = &target
            && Some(t.ino) != source_ino
        {
            self.unlinked(t);
        }
        // Only now: a failed rename leaves a pending file at the target as it was.
        if !exchange && from != to {
            self.drop_name(&to);
        }
        if let Some(obj) = source {
            self.by_name.remove(&from);
            let p = self.pending.get_mut(&obj).unwrap();
            // The name now holds the source's old object, or the target the content replaces.
            p.replaced.remove(&from);
            if source_on_disk || target.is_some() {
                p.replaced.insert(to.clone());
            } else {
                p.replaced.remove(&to);
            }
            for n in p.names.iter_mut().filter(|n| **n == from) {
                *n = to.clone();
            }
            self.by_name.insert(to, obj);
            self.follow(obj);
        }
        Ok(())
    }

    /// Moves a pending file's upload into the directory of its first name, so it never holds
    /// up an RMDIR of the directory the file left. A failure leaves it for the final rename.
    fn follow(&mut self, obj: NodeRef) {
        let Some(p) = self.pending.get(&obj) else {
            return;
        };
        let (Some(c), Some((parent, _))) = (p.content, p.names.first()) else {
            return;
        };
        let parent = self.upload_dir(*parent);
        let Some(up) = self.uploads.get(&c.id) else {
            return;
        };
        if up.parent == parent {
            return;
        }
        let Ok(dir) = self.tree.dir_fd(parent) else {
            return;
        };
        let moved = platform::rename_at(
            up.dir.as_fd(),
            &up.name,
            dir.as_fd(),
            &up.name,
            rename_flags::NOREPLACE,
        );
        if moved.is_ok() {
            let up = self.uploads.get_mut(&c.id).unwrap();
            (up.parent, up.dir) = (parent, dir);
        }
    }

    fn set_attr(
        &mut self,
        seq: u64,
        object: NodeRef,
        mode: Option<u32>,
        size: Option<u64>,
        atime: Option<i64>,
        mtime: Option<i64>,
    ) -> Step {
        if let Some(p) = self.pending.get_mut(&object) {
            p.mode = mode.or(p.mode);
            p.truncate = size.or(p.truncate);
            p.atime = atime.or(p.atime);
            p.mtime = mtime.or(p.mtime);
            return Ok(());
        }
        let obj = self.local(object)?;
        let l = self.locate(obj)?;
        let tree = self.tree.clone();
        let path = || tree.display(obj);
        // A size or a time would land on the user's content; a mode alone does not.
        let touches = size.is_some() || atime.is_some() || mtime.is_some();
        if touches && self.changed_here(&l.stat) {
            self.objects.insert(object, Object::Failed);
            return Err(self.kept_here(l.parent, &l.name, None));
        }
        if let Some(size) = size {
            platform::open_write_at(l.dir.as_fd(), &l.name)
                .and_then(|f| f.set_len(size))
                .at(path)?;
            // The kernel keeps set-id bits on root's truncation and drops them on others': the
            // file gets what the applier allows either way (a mode, below, does the same).
            if mode.is_none() && l.stat.mode & (S_ISUID | S_ISGID) != 0 {
                let mode = self.allowed(l.stat.mode, l.stat.kind);
                platform::set_mode_at(l.dir.as_fd(), &l.name, mode).at(path)?;
            }
        }
        if let Some(mode) = mode {
            // A size changes the content: set-id bits it had go then.
            let had = if size.is_none() { l.stat.mode } else { 0 };
            let mode = self.kept(mode, l.stat.kind, had);
            let is_dir = l.stat.kind == Kind::Dir;
            let now = if is_dir { mode | HOLD } else { mode };
            platform::set_mode_at(l.dir.as_fd(), &l.name, now).at(path)?;
            if is_dir {
                self.held_dir_mode(obj, mode, seq);
            }
        }
        if atime.is_some() || mtime.is_some() {
            platform::set_times_at(l.dir.as_fd(), &l.name, atime, mtime).at(path)?;
        }
        if touches {
            // macOS moves the birth time back to an earlier mtime: the same object still (D3).
            let st = self.stat_in(l.dir.as_fd(), l.parent, &l.name)?;
            if st.ino == obj.0 {
                self.tree.set_birth(obj, st.birth);
                self.tree.saw(obj, &st);
            }
        }
        Ok(())
    }

    fn close_write(
        &mut self,
        object: NodeRef,
        content: Content,
        hash: Option<[u8; 32]>,
        delta: bool,
    ) -> Step {
        self.closed = Some(object);
        let r = self.take_content(object, content, hash, delta);
        if r.is_err() {
            // Nothing will place its data: what came is removed, and what comes is ignored
            // rather than held open in a temporary file until the session ends.
            self.discard(content.id);
            self.dropped.insert(content.id);
            // A hashed upload waits for its answer: one that cannot be applied is not wanted.
            if hash.is_some() {
                self.hashed.push(HashAnswer {
                    content: content.id,
                    have: true,
                });
            }
        }
        r
    }

    fn take_content(
        &mut self,
        object: NodeRef,
        content: Content,
        hash: Option<[u8; 32]>,
        delta: bool,
    ) -> Step {
        if let Some(f) = self.broken.remove(&content.id) {
            self.drop_file(object);
            self.mark_failed(object);
            return Err(f);
        }
        if !self.pending.contains_key(&object) {
            // A file already on disk: its content replaces what is there. With other hard links,
            // which may be names the journal never saw, it is written into the object (D13).
            let local = self.local(object)?;
            let l = self.locate(local)?;
            let mut p = Pending {
                seq: content.seq,
                ..Pending::default()
            };
            if l.stat.nlink > 1 {
                p.inode = Some(local);
            } else {
                let name: Name = (l.parent, l.name);
                p.replaced.insert(name.clone());
                (p.names, p.mode) = (vec![name], Some(l.stat.mode));
            }
            self.add_pending(object, p);
        }
        let p = self.pending.get_mut(&object).unwrap();
        let old = p.content.replace(content);
        (p.truncate, p.atime, p.mtime) = (None, None, None);
        self.owners.insert(content.id, object);
        if let Some(old) = old
            && old.id != content.id
        {
            self.owners.remove(&old.id);
            self.discard(old.id);
            self.dropped.insert(old.id);
        }
        if let Some(hash) = hash {
            let have = self.keep_same(object, content, &hash);
            // A signature answers in place of `have = false`.
            if have || !(delta && self.sign(object, content, hash)) {
                self.hashed.push(HashAnswer {
                    content: content.id,
                    have,
                });
            }
            if have {
                return Ok(());
            }
        }
        self.follow(object);
        self.try_place(object);
        Ok(())
    }

    /// The name of the file on disk pending file `obj`'s content replaces: the object it is
    /// written into, or its one name when that holds a file.
    fn replaced_name(&self, obj: NodeRef) -> Option<Name> {
        let p = &self.pending[&obj];
        match (p.inode, p.names.as_slice()) {
            (Some(inode), _) => self.tree.locate(inode).ok().map(|l| (l.parent, l.name)),
            (None, [n]) if p.replaced.contains(n) => Some(n.clone()),
            _ => None,
        }
    }

    /// A file the build rewrote with the content it already has on disk (D13): kept as it is,
    /// with the mode the build gave it. True if so; the content is then never uploaded.
    fn keep_same(&mut self, obj: NodeRef, c: Content, hash: &[u8; 32]) -> bool {
        if self.uploads.contains_key(&c.id) {
            return false;
        }
        let Some((parent, name)) = self.replaced_name(obj) else {
            return false;
        };
        let p = &self.pending[&obj];
        // The object on disk the build's file is, if any.
        let own = p.inode.or_else(|| self.local(obj).ok());
        let same = self.tree.dir_fd(parent).and_then(|dir| {
            let file = platform::open_read_at(dir.as_fd(), &name)?;
            let st = platform::fstat(file.as_fd())?;
            if st.kind != Kind::File || st.size != c.size {
                return Ok(None);
            }
            // A file the build renamed over the name, with other hard links here: kept, it would
            // become the build's file, and a later rewrite in place would reach those links.
            if st.nlink > 1 && own != Some(NodeRef(st.ino)) {
                return Ok(None);
            }
            Ok(self
                .hash_unless_stopped(&file)?
                .is_some_and(|h| h.as_bytes() == hash)
                .then_some((dir, st)))
        });
        let Ok(Some((dir, st))) = same else {
            return false;
        };
        // An inode that reads as a remote or mount id cannot be reported: place it the long way,
        // which fails with EOVERFLOW.
        let Some(node) = NodeRef::local(st.ino) else {
            return false;
        };
        let p = self.take_pending(obj).unwrap();
        // Set-id bits the file already has may stay: its content is the same.
        if let Some(mode) = p.mode.map(|m| self.kept(m, Kind::File, st.mode))
            && mode != st.mode & 0o7777
            && let Err(e) = platform::set_mode_at(dir.as_fd(), &name, mode)
        {
            let path = self.tree.display_in(parent, &name);
            self.report_fail(c.seq, Err(fail_at(e, path)));
        }
        self.dropped.insert(c.id);
        let st = platform::stat_at(dir.as_fd(), &name)
            .ok()
            .filter(|s| s.ino == st.ino)
            .unwrap_or(st);
        self.outputs.push(AppliedOutput {
            content: c.id,
            node,
            version: st.version(),
        });
        let node = self.tree.learn(
            parent,
            &RawEntry {
                name: name.to_vec(),
                stat: st,
                mount_point: false,
            },
        );
        if obj.is_remote() {
            self.objects
                .insert(obj, node.map_or(Object::Failed, Object::Local));
        }
        true
    }

    /// The BLAKE3 of `file`, read 64 KiB at a time; `None` once the applier is stopped, so a
    /// second Ctrl-C does not wait for a large file.
    fn hash_unless_stopped(&mut self, mut file: &File) -> io::Result<Option<blake3::Hash>> {
        let mut h = blake3::Hasher::new();
        let mut buf = [0; 64 << 10];
        loop {
            #[cfg(test)]
            if let Some(f) = &mut self.on_hash {
                f();
            }
            if self.is_stopped() {
                return Ok(None);
            }
            match platform::retry(|| file.read(&mut buf))? {
                0 => return Ok(Some(h.finalize())),
                n => {
                    h.update(&buf[..n]);
                }
            }
        }
    }

    /// Puts a pending file in place once all its content is there.
    fn try_place(&mut self, obj: NodeRef) {
        if self.closed == Some(obj) {
            return;
        }
        let Some(c) = self.pending.get(&obj).and_then(|p| p.content) else {
            return;
        };
        if self.uploads.get(&c.id).map_or(0, |u| u.received) < c.size {
            return;
        }
        if let Some(b) = self.bases.get(&c.id) {
            let want = b.hash;
            let got = self.uploads[&c.id].file.try_clone().and_then(|mut f| {
                f.seek(io::SeekFrom::Start(0))?;
                self.hash_unless_stopped(&f)
            });
            match got {
                // Stopped: the end fails it.
                Ok(None) => return,
                Ok(Some(h)) if *h.as_bytes() == want => self.end_delta(c.id, false),
                _ => return self.refetch(c.id),
            }
        }
        let p = self.take_pending(obj).unwrap();
        match self.place(&p, c) {
            // Also when the new inode reuses obj's number: obj may map to an earlier one.
            Ok(node) => {
                self.objects.insert(obj, Object::Local(node));
            }
            Err(f) => {
                if let Fail::Kept(_) = f {
                    // Also a file on disk: a later SETATTR must not touch the file kept here.
                    self.objects.insert(obj, Object::Failed);
                } else {
                    self.mark_failed(obj);
                }
                self.report_fail(c.seq, Err(f));
            }
        }
    }

    fn place(&mut self, p: &Pending, c: Content) -> Result<NodeRef, Fail> {
        if let Some(inode) = p.inode {
            return self.place_in(p, c, inode);
        }
        let (parent, name) = p.names[0].clone();
        let up = match self.uploads.remove(&c.id) {
            Some(up) => up,
            None => self
                .temp(parent, c.id, Some(p.seq))
                .at(|| self.tree.display_in(parent, &name))?,
        };
        let (dir, stat) = self
            .place_upload(p, &up, parent, &name)
            .inspect_err(|_| drop(platform::unlink_at(up.dir.as_fd(), &up.name, false)))?;
        let placed = NodeRef::local(stat.ino)
            .ok_or_else(|| err(errno::EOVERFLOW))
            .at(|| self.tree.display_in(parent, &name))?;
        self.outputs.push(AppliedOutput {
            content: c.id,
            node: placed,
            version: stat.version(),
        });
        let node = self.tree.learn(
            parent,
            &RawEntry {
                name: name.to_vec(),
                stat,
                mount_point: false,
            },
        );
        let node = node.at(|| self.tree.display_in(parent, &name))?;
        for n @ (lp, ln) in &p.names[1..] {
            let linked = self.dir(*lp).and_then(|ldir| {
                if p.replaced.contains(n) {
                    if self.changed_at(ldir.as_fd(), ln) {
                        let first = self.tree.display_in(parent, &name);
                        let then = format!("the build's file stays at {first}");
                        return Err(self.kept_here(*lp, ln, Some(then)));
                    }
                    link_over(dir.as_fd(), &name, ldir.as_fd(), ln, c.id)
                        .at(|| self.tree.display_in(*lp, ln))?;
                } else {
                    platform::link_at(dir.as_fd(), &name, ldir.as_fd(), ln)
                        .map_err(|e| self.exists_error(e, *lp, ldir.as_fd(), ln))?;
                }
                self.learn_name_at(*lp, ldir.as_fd(), ln)
            });
            self.report_fail(c.seq, linked.map(drop));
        }
        Ok(node)
    }

    /// Writes the content into object `inode` on disk, for all its names. Not whole or absent:
    /// a failure part way leaves what was written.
    fn place_in(&mut self, p: &Pending, c: Content, inode: NodeRef) -> Result<NodeRef, Fail> {
        let written = self.write_in(p, self.uploads.get(&c.id), inode);
        self.discard(c.id);
        let stat = written?;
        // macOS moves the birth time back to an earlier mtime: the same object still (D3).
        self.tree.set_birth(inode, stat.birth);
        self.tree.saw(inode, &stat);
        self.outputs.push(AppliedOutput {
            content: c.id,
            node: inode,
            version: stat.version(),
        });
        Ok(inode)
    }

    fn write_in(&self, p: &Pending, up: Option<&Upload>, inode: NodeRef) -> Result<Stat, Fail> {
        let l = self.locate(inode)?;
        let path = || self.tree.display_in(l.parent, &l.name);
        let (d, n) = (l.dir.as_fd(), &l.name);
        let open = || platform::open_write_at(d, n);
        // The name may hold another file by the time it is opened, the user's: its mode is left
        // alone. Only this object is made writable, and it gets its mode back on any failure.
        let mut made_writable = None;
        let restore = |w: &Option<Writable>| match w {
            Some(Writable::Fd(ro, mode)) => drop(platform::set_file_mode(ro, *mode)),
            Some(Writable::Name(mode)) => {
                if let Ok(ours) = self.tree.locate(inode)
                    && platform::stat_at(ours.dir.as_fd(), &ours.name)
                        .is_ok_and(|st| st.ino == inode.0)
                {
                    drop(platform::set_mode_at(ours.dir.as_fd(), &ours.name, *mode));
                }
            }
            None => {}
        };
        #[cfg(test)]
        if let Some(f) = &self.on_open {
            f();
        }
        let opened = match open() {
            // Read-only: writable for the moment, its mode set again below.
            Err(e) if e.raw_os_error() == Some(errno::EACCES) => {
                self.make_writable(d, n, inode).and_then(|w| {
                    made_writable = Some(w);
                    #[cfg(test)]
                    if let Some(f) = &self.on_writable {
                        f();
                    }
                    open()
                })
            }
            r => r,
        };
        let opened = opened.and_then(|f| {
            let st = platform::fstat(f.as_fd())?;
            if st.ino != inode.0 {
                return Err(err(errno::ESTALE));
            }
            Ok((f, st))
        });
        let (mut f, st) = opened.map_err(|e| {
            restore(&made_writable);
            fail_at(e, path())
        })?;
        // Writing may clear set-id bits: the mode is set whether or not it changed, and also
        // after a failure, as the file may have been made writable. Set-id bits the file had go
        // too, unless kept: its content is the build's now. A failure before the content changed
        // puts the file's own mode back.
        let mode = self.allowed(p.mode.unwrap_or(l.stat.mode), Kind::File);
        if self.changed_here(&st) {
            restore(&made_writable);
            return Err(self.set_aside(p, up, Some(mode), d, l.parent, &l.name));
        }
        let mut truncated = false;
        let written = (|| {
            // Root's writes keep set-id bits: they go before the build's content comes in.
            if !self.keep_setid && l.stat.mode & (S_ISUID | S_ISGID) != 0 {
                let mode = self.allowed(l.stat.mode, Kind::File);
                platform::set_file_mode(&f, mode)?;
            }
            f.set_len(0)?;
            truncated = true;
            if let Some(up) = up {
                let mut src = &up.file;
                // Through a large buffer: io::copy's own is 8 KiB where the kernel cannot copy.
                let mut dst = io::BufWriter::with_capacity(1 << 20, &mut f);
                src.rewind()?;
                io::copy(&mut src, &mut dst)?;
                dst.flush()?;
            }
            Ok(())
        })();
        written.at(path).inspect_err(|_| {
            let back = if truncated { mode } else { l.stat.mode };
            drop(platform::set_file_mode(&f, back));
        })?;
        set_attrs(&f, p.truncate, Some(mode), p.atime, p.mtime)
            .and_then(|()| self.sync(&f, p.seq))
            .inspect_err(|_| drop(platform::set_file_mode(&f, mode)))
            .at(path)?;
        platform::fstat(f.as_fd()).at(path)
    }

    /// Makes object `inode`, read-only at `name` in `dir`, writable for the owner, after checking
    /// that the name holds it: through a descriptor, so a file saved over the name meanwhile is
    /// not changed. One the owner cannot read either is changed by name, and that window stays.
    fn make_writable(&self, dir: BorrowedFd, name: &[u8], inode: NodeRef) -> io::Result<Writable> {
        let ours = |st: &Stat| {
            if st.ino == inode.0 {
                Ok(st.mode)
            } else {
                Err(err(errno::ESTALE))
            }
        };
        match platform::open_read_at(dir, name) {
            Ok(ro) => {
                let mode = ours(&platform::fstat(ro.as_fd())?)?;
                platform::set_file_mode(&ro, mode | 0o200)?;
                Ok(Writable::Fd(ro, mode))
            }
            Err(e) if e.raw_os_error() == Some(errno::EACCES) => {
                let mode = ours(&platform::stat_at(dir, name)?)?;
                platform::set_mode_at(dir, name, mode | 0o200)?;
                Ok(Writable::Name(mode))
            }
            Err(e) => Err(e),
        }
    }

    /// Sets the temporary file's size, mode and times, then renames it into place. Returns the
    /// target directory and the file's attributes.
    fn place_upload(
        &self,
        p: &Pending,
        up: &Upload,
        parent: NodeRef,
        name: &[u8],
    ) -> Result<(OwnedFd, Stat), Fail> {
        let path = || self.tree.display_in(parent, name);
        let f = &up.file;
        let mode = p.mode.map(|m| self.allowed(m, Kind::File));
        set_attrs(f, p.truncate, mode, p.atime, p.mtime).at(path)?;
        self.sync(f, p.seq).at(path)?;
        let dir = self.dir(parent)?;
        let replaces = p.replaced.contains(&(parent, name.into()));
        if replaces && self.changed_at(dir.as_fd(), name) {
            return Err(self.set_aside(p, Some(up), mode, dir.as_fd(), parent, name));
        }
        let flags = if replaces { 0 } else { rename_flags::NOREPLACE };
        platform::rename_at(up.dir.as_fd(), &up.name, dir.as_fd(), name, flags)
            .map_err(|e| self.exists_error(e, parent, dir.as_fd(), name))?;
        let stat = platform::fstat(f.as_fd()).at(path)?;
        Ok((dir, stat))
    }
}

/// How a read-only file was made writable for a rewrite in place, with the mode to give back.
enum Writable {
    /// Through a descriptor of the object.
    Fd(File, u32),
    /// By name: the owner could not read it either.
    Name(u32),
}

/// 12 random hex digits, to make a name unique.
fn random_part() -> io::Result<String> {
    let mut r = [0u8; 6];
    platform::random_bytes(&mut r)?;
    Ok(acola_proto::hex(&r))
}

/// A name for a temporary file of content `content`, `.acola-<content id>-<12 hex>.tmp`.
pub(crate) fn temp_name(content: u64) -> io::Result<Box<[u8]>> {
    Ok(format!(".acola-{content:x}-{}.tmp", random_part()?)
        .into_bytes()
        .into())
}

/// Links `name` in `dir` as `new_name` in `new_dir` over what is there: linked to a temporary
/// name first, then renamed over it, so the name always holds one file or the other.
fn link_over(
    dir: BorrowedFd,
    name: &[u8],
    new_dir: BorrowedFd,
    new_name: &[u8],
    content: u64,
) -> io::Result<()> {
    let tmp = loop {
        let tmp = temp_name(content)?;
        match platform::link_at(dir, name, new_dir, &tmp) {
            Ok(()) => break tmp,
            Err(e) if e.raw_os_error() == Some(errno::EEXIST) => continue,
            Err(e) => return Err(e),
        }
    };
    platform::rename_at(new_dir, &tmp, new_dir, new_name, 0)
        .inspect_err(|_| drop(platform::unlink_at(new_dir, &tmp, false)))
}

/// Sets an open file's size, mode and times.
fn set_attrs(
    f: &File,
    size: Option<u64>,
    mode: Option<u32>,
    atime: Option<i64>,
    mtime: Option<i64>,
) -> io::Result<()> {
    if let Some(size) = size {
        f.set_len(size)?;
    }
    if let Some(mode) = mode {
        platform::set_file_mode(f, mode & 0o7777)?;
    }
    if atime.is_some() || mtime.is_some() {
        f.set_times(platform::file_times(atime, mtime))?;
    }
    Ok(())
}

impl Drop for Applier {
    /// Without [`Applier::finish`], after a panic: temporary files go and held directory modes
    /// are set, unless the node table's lock was poisoned (a second panic here would abort).
    fn drop(&mut self) {
        self.discard_all();
        if !self.tree.poisoned() {
            self.release_modes();
        }
    }
}

/// Whether `name` is an upload's temporary file, `.acola-<content id>-<12 hex>.tmp`: never
/// listed to the remote.
pub(crate) fn is_temp(name: &[u8]) -> bool {
    let hex = |b: &[u8]| !b.is_empty() && b.iter().all(u8::is_ascii_hexdigit);
    name.strip_prefix(b".acola-")
        .and_then(|n| n.strip_suffix(b".tmp"))
        .and_then(|n| n.split_last_chunk::<13>())
        .is_some_and(|(id, r)| r[0] == b'-' && hex(id) && hex(&r[1..]))
}

/// Writes DELTA's `parts` at `offset` of `to`, a content of `size` bytes, from `base`: the bytes
/// written, or `None` when the base changed or the parts do not fit it or the content.
fn write_delta(
    base: &Base,
    to: &File,
    offset: u64,
    size: u64,
    parts: &[delta::Part],
) -> io::Result<Option<u64>> {
    let st = platform::fstat(base.file.as_fd())?;
    if (st.size, st.mtime, st.ctime) != base.seen {
        return Ok(None);
    }
    // The frame's bytes, written a MiB at a time: `buf` holds those from `at` on.
    const WRITE: usize = 1 << 20;
    let (mut at, mut buf) = (offset, Vec::with_capacity(WRITE));
    let fits = |at: u64, buf: &Vec<u8>, n: u64| {
        (at + buf.len() as u64)
            .checked_add(n)
            .is_some_and(|end| end <= size)
    };
    for p in parts {
        if !fits(at, &buf, p.literal.len() as u64) {
            return Ok(None);
        }
        buf.extend_from_slice(&p.literal);
        if p.blocks > 0 {
            let Some((mut src, mut left)) = delta::span(st.size, base.block, p.block, p.blocks)
            else {
                return Ok(None);
            };
            if !fits(at, &buf, left) {
                return Ok(None);
            }
            while left > 0 {
                let n = left.min(WRITE as u64) as usize;
                let old = buf.len();
                buf.resize(old + n, 0);
                base.file.read_exact_at(&mut buf[old..], src)?;
                (src, left) = (src + n as u64, left - n as u64);
                if buf.len() >= WRITE {
                    to.write_all_at(&buf, at)?;
                    at += buf.len() as u64;
                    buf.clear();
                }
            }
        }
        if buf.len() >= WRITE {
            to.write_all_at(&buf, at)?;
            at += buf.len() as u64;
            buf.clear();
        }
    }
    to.write_all_at(&buf, at)?;
    Ok(Some(at + buf.len() as u64 - offset))
}
