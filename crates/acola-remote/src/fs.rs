//! The remote file system's state (design.md D9, D10, D13), without FUSE: nodes and listings
//! fetched whole and coalesced, content in the RAM store, the build's writes staged on the host's
//! disk and journaled upstream, uploads delayed and cancellable.
//!
//! Operations answer through a callback, at once or when the data they wait for arrives, so no
//! thread blocks on the network. The FUSE adapter (`fuse.rs`) and the tests drive the same code.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use acola_proto::{
    Class, CloseWrite, GetAttr, GetDir, ItemKind, Kind, LocalMsg, NAME_MAX, NewLink, NewNode,
    NewSymlink, NodeRef, Read, RemoteMsg, Remove, Rename, SetAttr,
};

use crate::git_index::{Index, Owner, Shown};
use crate::staging::{Blob, Staging};
use crate::store::{CHUNK, Refused, Store};
use crate::stream::Stamp;

pub type Ino = u64;
/// The root's inode.
pub const ROOT: Ino = 1;
/// An errno, in the build host's numbering.
pub type Errno = i32;
/// How an operation answers: at once, or once what it waits for has arrived.
pub type Done<T> = Box<dyn FnOnce(Result<T, Errno>) + Send>;

/// An answer that runs with the state locked.
type Then<T> = Box<dyn FnOnce(&mut State, Result<T, Errno>) + Send>;

/// An upload starts this long after the last close of a file (D13).
pub const UPLOAD_DELAY: Duration = Duration::from_millis(100);
/// Outputs of at least this size are announced by their BLAKE3 hash (D13).
pub const HASH_MIN: u64 = acola_local::delta::MIN;
/// Outputs come back as a delta only below this link rate, in bytes per second
/// (delta-copy-back D2): half of the slowest scan's rate on a build host.
pub const DELTA_MAX_RATE: f64 = 185e6;
/// The sequential readahead window grows up to this many chunks (D1).
const MAX_WINDOW: u64 = 32;
/// A git index up to this size is matched with the mount (change git-index).
const INDEX_MAX: u64 = 64 << 20;
/// Waits logged for push hints at most (push-hints H1); later ones are only counted.
pub const WAIT_LOG_MAX: usize = 262_144;

/// A path's directory, empty at the top, and its name.
pub(crate) fn split_path(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (b"", path),
    }
}

/// ENAMETOOLONG for a name longer than [`NAME_MAX`]: the client could not make it.
fn check_name(name: &[u8]) -> Result<(), Errno> {
    if name.len() > NAME_MAX {
        return Err(libc::ENAMETOOLONG);
    }
    Ok(())
}

/// WDATA is read and queued in pieces of this size.
pub const UPLOAD_PIECE: usize = 1 << 20;

/// Where the remote's messages go: the lane, or a fake in tests.
pub trait Upstream: Send + Sync {
    fn send(&self, msg: &RemoteMsg<'_>);
    fn wdata(&self, content: u64, offset: u64, bytes: Vec<u8>);
    /// A message of the upload class (DELTA), on the lanes WDATA takes.
    fn bulk(&self, msg: &RemoteMsg<'_>);
    /// Jobs of `class` not written yet.
    fn queued(&self, class: Class) -> usize;
    /// Waits up to `timeout` for `class` to hold less than `limit`; true if it does.
    fn wait_below(&self, class: Class, limit: usize, timeout: Duration) -> bool;
    /// The link's rate estimate in bytes per second (D6).
    fn link_rate(&self) -> f64;
}

/// A job that runs outside the file system's lock.
pub type Job = Box<dyn FnOnce() + Send>;

/// Where the copies a staged write waits for run: a thread of their own in the agent, inline
/// after the lock is released in tests.
pub trait Spawn: Send + Sync {
    fn spawn(&self, job: Job);
}

/// Runs jobs in order on one thread of its own, which ends when this is dropped.
pub struct CopyThread(mpsc::Sender<Job>);

impl CopyThread {
    pub fn new(name: &str) -> io::Result<CopyThread> {
        let (tx, rx) = mpsc::channel::<Job>();
        thread::Builder::new().name(name.into()).spawn(move || {
            for job in rx {
                // Already reported by the panic hook; the next copies still run.
                let _ = panic::catch_unwind(AssertUnwindSafe(job));
            }
        })?;
        Ok(CopyThread(tx))
    }
}

impl Spawn for CopyThread {
    fn spawn(&self, job: Job) {
        // The thread is gone: run it here rather than leave its waiters.
        if let Err(mpsc::SendError(job)) = self.0.send(job) {
            job();
        }
    }
}

/// An object's attributes as the build sees them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    pub ino: Ino,
    pub kind: Kind,
    /// Permission bits.
    pub mode: u32,
    pub size: u64,
    pub atime: i64,
    pub mtime: i64,
    pub ctime: i64,
    pub nlink: u32,
}

/// An entry of a directory snapshot, for readdir.
#[derive(Debug, Clone)]
pub struct DirItem {
    pub name: Box<[u8]>,
    pub attr: Attr,
}

/// Counters for `--stats` (D15), sent in EXIT.
#[derive(Debug, Default, Clone)]
pub struct Counters {
    pub dir_requests: u64,
    /// Pages answering requests, and pages pushed (D12).
    pub dir_pages: u64,
    pub dir_pushed: u64,
    /// Listings a push completed while no request for them was in flight.
    pub dir_ahead: u64,
    pub read_requests: u64,
    pub copy_requests: u64,
    pub data_bytes: u64,
    /// Operations that had to wait for the network, by kind.
    pub dir_misses: u64,
    pub data_misses: u64,
    /// Waits that joined a request already in flight.
    pub coalesced: u64,
    pub store_hits: u64,
    /// The content store's cap in bytes.
    pub store_size: u64,
    /// Pushed contents (D12, source 6): files kept in the store and their bytes, files dropped,
    /// files the build then read from the store, and files evicted before that.
    pub push_files: u64,
    pub push_bytes: u64,
    pub push_read: u64,
    pub push_evicted: u64,
    /// Pushes dropped, by [`Dropped`] reason.
    pub push_dropped_by: [u64; Dropped::ALL.len()],
    /// Time operations waited on the network, metadata and data (C1, C2).
    pub stall_meta_ns: u64,
    pub stall_data_ns: u64,
    /// Waits on the link not logged: the log was full.
    pub waits_dropped: u64,
    pub journal_ops: u64,
    pub uploads: u64,
    pub upload_bytes: u64,
    pub upload_skipped: u64,
    pub upload_cancelled: u64,
    /// Outputs sent as a delta (delta-copy-back), their literal bytes, the bytes the delta
    /// saved, and deltas the client refetched whole.
    pub delta_files: u64,
    pub delta_bytes: u64,
    pub delta_saved: u64,
    pub delta_refetched: u64,
    /// Files sent whole because the link is too fast for deltas.
    pub delta_fast_link: u64,
    /// Entries of git indexes matched with the mount, and those left as they were; indexes
    /// served as they are, for a form the agent does not know or for their size.
    pub git_index_matched: u64,
    pub git_index_left: u64,
    pub git_index_returned: u64,
    pub git_index_unknown: u64,
    pub git_index_large: u64,
    pub errors: u64,
}

/// Why a pushed file was not kept: [`Counters`]' `push_dropped_*`, in the order they are checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// No listing gave the node.
    Unlisted,
    /// The node is not a regular file.
    NotFile,
    /// The build wrote or copied it up.
    Written,
    /// Another version, or not the whole file: it changed since its listing.
    Stale,
    /// The store held it already: the build read it on demand first.
    Held,
    /// No room in the store without evicting.
    Full,
}

impl Dropped {
    pub const ALL: [Dropped; 6] = [
        Dropped::Unlisted,
        Dropped::NotFile,
        Dropped::Written,
        Dropped::Stale,
        Dropped::Held,
        Dropped::Full,
    ];

    /// The counter's name in the stats list.
    pub fn name(self) -> &'static str {
        match self {
            Dropped::Unlisted => "push_dropped_unlisted",
            Dropped::NotFile => "push_dropped_not_file",
            Dropped::Written => "push_dropped_written",
            Dropped::Stale => "push_dropped_stale",
            Dropped::Held => "push_dropped_held",
            Dropped::Full => "push_dropped_full",
        }
    }
}

impl Counters {
    pub fn list(&self) -> Vec<(&'static str, u64)> {
        let mut list = vec![
            ("dir_requests", self.dir_requests),
            ("dir_pages", self.dir_pages),
            ("dir_pushed", self.dir_pushed),
            ("dir_ahead", self.dir_ahead),
            ("read_requests", self.read_requests),
            ("copy_requests", self.copy_requests),
            ("data_bytes", self.data_bytes),
            ("dir_misses", self.dir_misses),
            ("data_misses", self.data_misses),
            ("coalesced", self.coalesced),
            ("store_hits", self.store_hits),
            ("store_size", self.store_size),
            ("push_files", self.push_files),
            ("push_bytes", self.push_bytes),
            ("push_dropped", self.push_dropped()),
            ("push_read", self.push_read),
            ("push_evicted", self.push_evicted),
            ("stall_meta_ns", self.stall_meta_ns),
            ("stall_data_ns", self.stall_data_ns),
            ("waits_dropped", self.waits_dropped),
            ("journal_ops", self.journal_ops),
            ("uploads", self.uploads),
            ("upload_bytes", self.upload_bytes),
            ("upload_skipped", self.upload_skipped),
            ("upload_cancelled", self.upload_cancelled),
            ("delta_files", self.delta_files),
            ("delta_bytes", self.delta_bytes),
            ("delta_saved", self.delta_saved),
            ("delta_refetched", self.delta_refetched),
            ("delta_fast_link", self.delta_fast_link),
            ("git_index_matched", self.git_index_matched),
            ("git_index_left", self.git_index_left),
            ("git_index_returned", self.git_index_returned),
            ("git_index_unknown", self.git_index_unknown),
            ("git_index_large", self.git_index_large),
            ("errors", self.errors),
        ];
        list.extend(Dropped::ALL.map(|d| (d.name(), self.dropped(d))));
        list
    }

    /// Pushes dropped for any reason.
    pub fn push_dropped(&self) -> u64 {
        self.push_dropped_by.iter().sum()
    }

    pub fn dropped(&self, why: Dropped) -> u64 {
        self.push_dropped_by[why as usize]
    }
}

/// A listing as far as it has arrived (D1): entries by name, the pages seen.
#[derive(Default)]
struct Listing {
    entries: BTreeMap<Box<[u8]>, Ino>,
    pages: BTreeSet<u32>,
    last: Option<u32>,
    /// The directory's version the pages are of.
    version: u64,
}

impl Listing {
    fn complete() -> Listing {
        Listing {
            pages: BTreeSet::from([0]),
            last: Some(0),
            ..Listing::default()
        }
    }

    fn is_complete(&self) -> bool {
        self.last
            .is_some_and(|l| self.pages.len() as u64 == u64::from(l) + 1)
    }
}

/// Content the build wrote, in a staged file.
struct Staged {
    blob: Arc<Blob>,
    /// Open handles that may write.
    writers: u32,
    /// Changed since its last CLOSE_WRITE (or never sent).
    dirty: bool,
    /// The last writer's close.
    closed: Option<Instant>,
    /// The file is an upload's content: the next write copies it first.
    frozen: bool,
}

impl Staged {
    /// No handle writes it: its upload is due [`UPLOAD_DELAY`] after `now` (N3).
    fn idle(&mut self, now: Instant) {
        if self.writers == 0 {
            self.closed = Some(now);
        }
    }
}

struct Node {
    r: NodeRef,
    kind: Kind,
    mode: u32,
    size: u64,
    /// `size` moved (a copy-up, a newer listing or a read at the end of a newer version) since
    /// the kernel last surely took it: the kernel may hold another size. Cleared only by a
    /// reply the kernel always applies; it may drop an attribute reply that races a write.
    diverged: bool,
    /// Set by the build; else the mtime.
    atime: Option<i64>,
    mtime: i64,
    ctime: i64,
    /// The client's count, then changed by the build's links, unlinks and subdirectories.
    nlink: u32,
    /// The local version (D3) of the content in the store.
    version: u64,
    /// The first request sent after `version` was learned: a reply to it may bring a lower
    /// version (the local clock went back); one to an earlier request is stale.
    version_req: u64,
    target: Box<[u8]>,
    /// (parent, name) for each name; the first is the one journal operations use.
    names: Vec<(Ino, Box<[u8]>)>,
    listing: Option<Listing>,
    /// A GETDIR is in flight.
    fetching: bool,
    /// The last GETDIR failed: waiters answer this, then it clears.
    dir_error: Option<Errno>,
    staged: Option<Staged>,
    /// Open handles: an object without names keeps its staged content while any is open.
    opens: u32,
    /// The kernel's lookups not forgotten yet: it holds one while a descriptor is open, also
    /// one it opened without asking (fuse-no-open N6).
    lookups: u64,
    /// The next chunk a sequential reader asks for, and the readahead window in chunks.
    ra_next: u64,
    ra_window: u64,
    /// The client's version as first learned, before any later change: the base of a
    /// copy-back (overlay-mode V4). None for an object the build made.
    first: Option<crate::overlay::Seen>,
    /// The kernel opened it as a directory in this session (freebsd-overlay G5).
    opened: bool,
    /// Asked for again by [`Fs::relist`]: a push may be older than the answer.
    relisting: bool,
    /// The mode and mtime the client last gave; `mode` and `mtime` may be the build's.
    client: (u32, i64),
    /// The mode and mtime after each of the build's SETATTRs the client may not have applied yet.
    own: Vec<(u32, i64)>,
    /// The kernel may hold pages of the client's content.
    served: bool,
    /// A process of the build may be reading the client's content: streaming leaves the file.
    shown: bool,
    torn: Option<Torn>,
    /// Set once the build reads it as a git index.
    index: Option<Box<GitIndex>>,
    /// Made by a streamed result: the kernel is not told of it (overlay-mode V3).
    veiled: bool,
}

/// A file edited on the client in a way its readers cannot see: they may have taken the old size
/// or pages, so reads fail with EIO.
#[derive(Clone, Copy)]
enum Torn {
    /// Until the kernel has dropped its attributes and pages.
    Cached,
    /// The kernel has, but a reader may have looked before it did.
    Until(Instant),
}

/// How long reads of a torn file go on failing once the kernel dropped what it held: longer than
/// a program takes from its `fstat` to its last read.
const TORN: Duration = Duration::from_secs(1);

/// A file whose attributes and pages the kernel is to drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inval {
    pub ino: Ino,
    /// Its reads fail meanwhile.
    pub torn: bool,
}

impl Node {
    fn base(&self) -> crate::overlay::Base {
        use crate::overlay::Base;
        self.first.map_or(Base::Absent, Base::Present)
    }

    /// Drops the content kept here once nothing can reach it: no names, handles or lookups.
    fn drop_if_unused(&mut self) {
        if self.names.is_empty() && self.opens == 0 && self.lookups == 0 {
            self.staged = None;
            self.index = None;
        }
    }

    fn attr(&self, ino: Ino) -> Attr {
        Attr {
            ino,
            kind: self.kind,
            mode: self.mode,
            size: self.size,
            atime: self.atime.unwrap_or(self.mtime),
            mtime: self.mtime,
            ctime: self.ctime,
            nlink: self.nlink,
        }
    }
}

/// What a request in flight is for.
enum Pending {
    Dir(Ino),
    Chunks(Chunks),
    /// The whole file, into a staging file.
    Copy(Ino),
    /// The attributes of a file whose content came at another version.
    Attr(Ino),
    /// The listing of `dir` once more, for the match of a git index; `pages` holds no entries.
    Recheck {
        index: Ino,
        dir: Ino,
        pages: Listing,
    },
}

/// Listings asked for again before a git index is matched (change git-index GI3).
struct Recheck {
    /// Replies to come.
    left: usize,
    /// The files that are on the client as the mount shows them.
    same: HashSet<Ino>,
    then: WithFiles,
}

/// Chunks `[first, first + count)` of a file being read, or all of it with `whole`.
struct Chunks {
    ino: Ino,
    first: u64,
    count: u64,
    whole: bool,
    /// Pieces stored so far, one per chunk.
    arrived: u64,
    /// The file's chunks, once the piece with eof has said where it ends.
    end: Option<u64>,
    /// Chunks arriving in parts (PACED_READS): each one's version and bytes so far.
    parts: HashMap<u64, (u64, Vec<u8>)>,
    /// Chunks whose parts were dropped: their later parts are ignored.
    dropped: HashSet<u64>,
}

/// What a piece did to its chunk.
enum Piece {
    /// The chunk is whole: its number and bytes.
    Whole(u64, Arc<[u8]>),
    /// Its parts were dropped: it counts as arrived, and its readers ask again.
    Dropped(u64),
    /// More parts are to come, or the piece is ignored.
    Pending,
}

impl Chunks {
    /// Takes a piece of chunk `offset / CHUNK`: the chunk is whole when the piece is all of
    /// it, or ends the parts before it. The parts of one reply come in order; a part that does
    /// not follow the ones before, or is of another version, drops the chunk.
    fn piece(&mut self, d: &acola_proto::Data<'_>) -> Piece {
        let c = d.offset / CHUNK;
        let start = c * CHUNK;
        let end = d.offset + d.bytes.len() as u64;
        let whole = end == start + CHUNK || d.eof;
        // A range past the end gets one empty piece, not at a chunk's start.
        if self.dropped.contains(&c) || (d.bytes.is_empty() && d.offset != start) {
            return Piece::Pending;
        }
        if d.offset == start && whole {
            self.parts.remove(&c);
            return Piece::Whole(c, d.bytes.into());
        }
        if d.offset == start {
            self.parts
                .insert(c, (d.version, Vec::with_capacity(CHUNK as usize)));
        }
        let follows = self
            .parts
            .get(&c)
            .is_some_and(|(v, b)| *v == d.version && start + b.len() as u64 == d.offset);
        if !follows {
            self.parts.remove(&c);
            self.dropped.insert(c);
            return Piece::Dropped(c);
        }
        let (_, bytes) = self.parts.get_mut(&c).expect("follows");
        bytes.extend_from_slice(d.bytes);
        match whole {
            true => Piece::Whole(c, self.parts.remove(&c).expect("follows").1.into()),
            false => Piece::Pending,
        }
    }

    /// Every piece the reply carries has arrived. A reply has one piece per chunk from `first`
    /// (from 0 when whole) to its range's end or the file's, whichever is first, in any order.
    fn complete(&self) -> bool {
        let expected = match (self.whole, self.end) {
            (true, None) => return false,
            (true, Some(end)) => end,
            // A range past the end gets one empty piece, not at a chunk's start.
            (false, end) => {
                let last = (self.first + self.count).min(end.unwrap_or(u64::MAX));
                last.saturating_sub(self.first)
            }
        };
        self.arrived >= expected
    }
}

/// A content copied up for writing, or a frozen staged file copied for a rewrite: the staging
/// file being filled.
struct Copy {
    blob: Arc<Blob>,
    failed: Option<Errno>,
    /// The version the pieces so far were read at.
    version: Option<u64>,
    /// Bytes written so far, and the file's size once the piece with eof has arrived.
    received: u64,
    size: Option<u64>,
}

impl Copy {
    fn new(blob: Arc<Blob>) -> Copy {
        Copy {
            blob,
            failed: None,
            version: None,
            received: 0,
            size: None,
        }
    }
}

/// An upload in progress or waiting for its hash answer.
struct Upload {
    content: u64,
    object: Ino,
    blob: Arc<Blob>,
    size: u64,
    sent: u64,
    phase: Phase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Waiting for the answer to its hash (D13).
    Asked,
    /// Sent whole, as WDATA.
    Whole,
    /// Scanned and sent as DELTA (delta-copy-back D3).
    Scanning,
    /// Sent as DELTA, waiting for DELTA_END.
    Verify,
}

/// A file ready to be journaled: frozen in [`State::take_due`], hashed outside the lock.
pub struct Due {
    ino: Ino,
    content: u64,
    pub blob: Arc<Blob>,
    pub size: u64,
    mtime: i64,
}

/// A copy into a new staged file `to`, made outside the lock; the copy entry of `ino` waits for
/// it.
enum Work {
    /// A file whose every chunk is in the store, at the version of `chunks`.
    Store {
        ino: Ino,
        to: Arc<Blob>,
        chunks: Vec<Arc<[u8]>>,
        size: u64,
    },
    /// A frozen staged file an upload reads, for the build to write again (D13).
    Thaw {
        ino: Ino,
        from: Arc<Blob>,
        to: Arc<Blob>,
        size: u64,
    },
}

/// Where a test makes a copy panic.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) enum Fault {
    None,
    /// While it copies.
    Run,
    /// While it ends, under the lock.
    Done,
}

impl Work {
    fn ino(&self) -> Ino {
        match self {
            Work::Store { ino, .. } | Work::Thaw { ino, .. } => *ino,
        }
    }

    /// Makes the copy; the store's chunks are let go here, not when the copy ends.
    fn run(&mut self) -> io::Result<()> {
        match self {
            Work::Store { to, chunks, .. } => {
                let file = to.file()?;
                for (c, bytes) in std::mem::take(chunks).iter().enumerate() {
                    file.write_all_at(bytes, c as u64 * CHUNK)?;
                }
                Ok(())
            }
            Work::Thaw { from, to, size, .. } => copy_file(&*from.file()?, &*to.file()?, *size),
        }
    }
}

type Retry = Box<dyn FnOnce(&mut State, &dyn Upstream) + Send>;
/// Runs with a set of files, once it is known.
type WithFiles = Box<dyn FnOnce(&mut State, &dyn Upstream, HashSet<Ino>) + Send>;
/// Runs once a git index is matched or could not be read.
type IndexWait = Box<dyn FnOnce(&mut State, &dyn Upstream, Result<(), Errno>) + Send>;

pub struct State {
    nodes: HashMap<Ino, Node>,
    by_ref: HashMap<NodeRef, Ino>,
    next_ino: Ino,
    next_req: u64,
    next_remote: u64,
    next_content: u64,
    next_fh: u64,
    seq: u64,
    pending: HashMap<u64, Pending>,
    dir_wait: HashMap<Ino, Vec<Retry>>,
    chunk_wait: HashMap<(Ino, u64), Vec<Retry>>,
    /// Files whose content came at another version than their attributes: a GETATTR is in
    /// flight, and reads wait for it (native-protocol D10).
    attr_wait: HashMap<Ino, Vec<Retry>>,
    /// Chunks requested and not arrived; a failed one holds its errno until its waiters ran.
    inflight: HashMap<(Ino, u64), Option<Errno>>,
    copies: HashMap<Ino, Copy>,
    copy_wait: HashMap<Ino, Vec<Retry>>,
    /// Copies to start once the lock is released.
    work: Vec<Work>,
    store: Store,
    staging: Arc<Staging>,
    /// Open handles: inode and whether it may write.
    handles: HashMap<u64, (Ino, bool)>,
    /// Handles opened with direct I/O for an append: only their appends go to the end of the
    /// staged file. The kernel's offset is right on every other handle.
    appends: HashSet<u64>,
    dir_snapshots: HashMap<u64, Arc<Vec<DirItem>>>,
    /// Files whose attributes and pages the kernel is to drop, outside the request (N5).
    inval: Option<std::sync::mpsc::Sender<Inval>>,
    /// The kernel opens files itself and releases no handle (fuse-no-open N1).
    no_open: bool,
    uploads: VecDeque<Upload>,
    /// Deltas to scan, started once the lock is released.
    deltas: Vec<crate::delta::Job>,
    /// The client takes deltas (HELLO's DELTA).
    delta: bool,
    /// Every inode with dirty staged content, and some whose content no longer is:
    /// [`State::take_due`] drops those, so neither it nor [`Fs::results_done`] scans every node.
    dirty: BTreeSet<Ino>,
    /// Files [`State::take_due`] took that [`State::close_write`] has not journaled yet: they are
    /// hashed outside the lock.
    journaling: usize,
    read_only: bool,
    pub stats: Counters,
    /// A message from the local side is being handled: an answer now waited on the link
    /// (push-hints H1).
    answering: bool,
    /// When the file system started, for the wait log's times.
    born: Instant,
    /// The build's waits on the link, as they ended, at most `wait_cap`: 0 until the client asks
    /// for them.
    waits: Vec<acola_proto::Wait>,
    wait_cap: usize,
    /// Git indexes are matched with the mount (change git-index GI6).
    git_index: bool,
    /// The client's owner in the matched index of each working tree, for the way back (GI5).
    git_owner: HashMap<Ino, Owner>,
    /// Reads waiting for the match of a git index.
    index_wait: HashMap<Ino, Vec<IndexWait>>,
    /// By index.
    rechecks: HashMap<Ino, Recheck>,
    streaming: Streaming,
}

/// What the build reads of a git index at one version, the same for as long as the kernel may
/// hold a part (change git-index).
struct GitIndex {
    version: u64,
    /// None: the client's bytes.
    matched: Option<Vec<u8>>,
}

/// The remote file system: [`State`] behind a lock, and where its messages go.
///
/// Lock order: the tree's session lock (`workdir::TreeLock`, taken before the file system exists
/// and held for the session), the state's lock, then the staging's cache of open files. Copies of
/// staged files (`Work`) run with neither of the last two held, on `spawn`, and take the state's
/// lock to finish.
pub struct Fs {
    state: Mutex<State>,
    up: Arc<dyn Upstream>,
    staging: Arc<Staging>,
    spawn: Arc<dyn Spawn>,
    /// Where deltas are scanned.
    delta_spawn: Arc<dyn Spawn>,
    /// Itself, for the copies to report back.
    me: Weak<Fs>,
    /// Where the tests make a copy panic: [`Fault`].
    #[cfg(test)]
    fault: std::sync::atomic::AtomicU8,
}

/// Whether the client may have applied the build's `mode` as `got`: it may drop the set-id bits.
fn applied_as(mode: u32, got: u32) -> bool {
    got & !mode == 0 && mode & !got & !0o6000 == 0
}

/// Whether a file system may show the mtime `set` as `got`: some keep only 100 ns, 1 us, 10 ms,
/// 1 s or 2 s.
fn stored_as(set: i64, got: i64) -> bool {
    [1, 100, 1_000, 10_000_000, 1_000_000_000, 2_000_000_000]
        .iter()
        .any(|unit| set - set.rem_euclid(*unit) == got)
}

pub(crate) fn now_ns() -> i64 {
    acola_proto::wire_time(SystemTime::now())
}

pub(crate) fn io_errno(e: io::Error) -> Errno {
    e.raw_os_error().unwrap_or(libc::EIO)
}

/// Counts the kernel's lookup of the entry an answer gives it (N6).
fn counted<T: 'static>(done: Then<T>, ino: fn(&T) -> Option<Ino>) -> Then<T> {
    Box::new(move |s: &mut State, r| {
        if let Some(i) = r.as_ref().ok().and_then(ino) {
            s.looked_up(i);
        }
        done(s, r)
    })
}

/// Answers with the time it waited counted as a stall of metadata (a listing) or data; an
/// answer to a message from the local side waited on the link, and is logged for `log`.
fn timed<T: 'static>(kind: ItemKind, log: Option<Ino>, done: Done<T>) -> Then<T> {
    let start = Instant::now();
    Box::new(move |s: &mut State, r| {
        let ns = start.elapsed().as_nanos() as u64;
        match kind {
            ItemKind::Data => s.stats.stall_data_ns += ns,
            ItemKind::Listing => s.stats.stall_meta_ns += ns,
        }
        if let Some(ino) = log.filter(|_| s.answering) {
            s.log_wait(ino, kind, start, ns);
        }
        done(r)
    })
}

/// An open file's handle, and whether the kernel must not cache its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opened {
    pub fh: u64,
    pub direct_io: bool,
}

/// What a staged write needs first.
enum Writable {
    Ready(Arc<File>),
    Wait,
}

impl Fs {
    /// A file system of the tree whose root is `root` with `attr`, staging writes in `staging`;
    /// copies of staged files run on `spawn`, scans for deltas on `delta_spawn`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the parts of a session, each its own"
    )]
    pub fn new(
        root: NodeRef,
        attr: &acola_proto::Attr<'_>,
        staging: Arc<Staging>,
        store_cap: u64,
        read_only: bool,
        up: Arc<dyn Upstream>,
        spawn: Arc<dyn Spawn>,
        delta_spawn: Arc<dyn Spawn>,
    ) -> Arc<Fs> {
        let mut s = State {
            nodes: HashMap::new(),
            by_ref: HashMap::new(),
            next_ino: ROOT,
            next_req: 1,
            next_remote: 1,
            next_content: 1,
            next_fh: 1,
            seq: 0,
            pending: HashMap::new(),
            dir_wait: HashMap::new(),
            chunk_wait: HashMap::new(),
            attr_wait: HashMap::new(),
            inflight: HashMap::new(),
            copies: HashMap::new(),
            copy_wait: HashMap::new(),
            work: Vec::new(),
            store: Store::new(store_cap),
            staging: staging.clone(),
            handles: HashMap::new(),
            inval: None,
            no_open: false,
            appends: HashSet::new(),
            dir_snapshots: HashMap::new(),
            uploads: VecDeque::new(),
            deltas: Vec::new(),
            delta: false,
            dirty: BTreeSet::new(),
            journaling: 0,
            read_only,
            stats: Counters::default(),
            answering: false,
            born: Instant::now(),
            waits: Vec::new(),
            wait_cap: 0,
            git_index: false,
            git_owner: HashMap::new(),
            index_wait: HashMap::new(),
            rechecks: HashMap::new(),
            streaming: Streaming::default(),
        };
        let ino = s.learn(root, attr);
        debug_assert_eq!(ino, ROOT);
        Arc::new_cyclic(|me| Fs {
            state: Mutex::new(s),
            up,
            staging,
            spawn,
            delta_spawn,
            me: me.clone(),
            #[cfg(test)]
            fault: std::sync::atomic::AtomicU8::new(Fault::None as u8),
        })
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` on the state, then starts the copies it left, with the lock released.
    fn with<R>(&self, f: impl FnOnce(&mut State, &dyn Upstream) -> R) -> R {
        let (r, work, deltas) = {
            let mut s = self.lock();
            // Set only while a message is handled; a panic there leaves it set.
            s.answering = false;
            let r = f(&mut s, &*self.up);
            (
                r,
                std::mem::take(&mut s.work),
                std::mem::take(&mut s.deltas),
            )
        };
        self.start(work);
        for job in deltas {
            self.start_delta(job);
        }
        r
    }

    /// The client takes deltas (HELLO's DELTA, delta-copy-back D3).
    pub fn take_deltas(&self, on: bool) {
        self.lock().delta = on;
    }

    /// Whether git indexes are matched with the mount (RUN's `git_index`).
    pub fn match_git_indexes(&self, on: bool) {
        self.lock().git_index = on;
    }

    /// Scans `job` on the delta thread and sends its frames, while it is still wanted.
    fn start_delta(&self, job: crate::delta::Job) {
        let (me, up) = (self.me.clone(), self.up.clone());
        self.delta_spawn.spawn(Box::new(move || {
            let go = || {
                me.upgrade()
                    .is_some_and(|fs| fs.lock().scanning(job.content))
            };
            let r = panic::catch_unwind(AssertUnwindSafe(|| crate::delta::send(&job, &*up, &go)))
                .unwrap_or_else(|_| Err(io::Error::other("the delta scan panicked")));
            if let Some(fs) = me.upgrade() {
                fs.lock().delta_done(&job, r);
            }
        }));
    }

    fn start(&self, work: Vec<Work>) {
        for mut w in work {
            let me = self.me.clone();
            #[cfg(test)]
            let fault = self.fault.load(std::sync::atomic::Ordering::SeqCst);
            self.spawn.spawn(Box::new(move || {
                // A panic fails the copy instead of leaving its waiters.
                let r = panic::catch_unwind(AssertUnwindSafe(|| {
                    #[cfg(test)]
                    if fault == Fault::Run as u8 {
                        panic!("a copy panics (test)");
                    }
                    w.run()
                }))
                .unwrap_or_else(|_| Err(io::Error::other("the copy panicked")));
                if let Some(fs) = me.upgrade() {
                    fs.copy_done(w, r);
                }
            }));
        }
    }

    /// A copy ended: its waiters run, and may leave copies to start.
    fn copy_done(&self, w: Work, r: io::Result<()>) {
        let ino = w.ino();
        let (Work::Store { to, .. } | Work::Thaw { to, .. }) = &w;
        let to = to.clone();
        let (work, dropped) = {
            let mut s = self.lock();
            let ended = panic::catch_unwind(AssertUnwindSafe(|| {
                #[cfg(test)]
                if self.fault.load(std::sync::atomic::Ordering::SeqCst) == Fault::Done as u8 {
                    panic!("a copy's end panics (test)");
                }
                s.copy_done(&*self.up, w, r);
            }));
            // A panic part way: the copy is forgotten, so a later open copies again, and the
            // waiters not run yet are dropped, which answers their FUSE requests with EIO. A
            // copy a retry started meanwhile, and its waiters, stay.
            let ours = s
                .copies
                .get(&ino)
                .is_some_and(|c| Arc::ptr_eq(&c.blob, &to));
            let dropped = match ended {
                Err(_) if ours => {
                    s.copies.remove(&ino);
                    s.copy_wait.remove(&ino)
                }
                _ => None,
            };
            (std::mem::take(&mut s.work), dropped)
        };
        drop(dropped);
        self.start(work);
    }

    /// Makes the copies started from now on panic at `fault`.
    #[cfg(test)]
    pub(crate) fn set_fault(&self, fault: Fault) {
        self.fault
            .store(fault as u8, std::sync::atomic::Ordering::SeqCst);
    }

    /// The state's lock is held, by this thread or another.
    #[cfg(test)]
    pub(crate) fn is_locked(&self) -> bool {
        matches!(
            self.state.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    /// Drops `ino`'s chunks from the store, as eviction would.
    #[cfg(test)]
    pub(crate) fn forget_chunks_for_tests(&self, ino: Ino) {
        self.with(|s, _| {
            let size = s.nodes[&ino].size;
            for c in 0..size.div_ceil(CHUNK).max(1) {
                s.store.remove((ino, c));
            }
        });
    }

    /// A message from the local side for the file system: listings, data, errors, APPLIED.
    pub fn on_msg(&self, msg: &LocalMsg<'_>) {
        self.with(|s, up| {
            s.answering = true;
            s.on_msg(up, msg);
            s.answering = false;
        });
    }

    pub fn lookup(&self, parent: Ino, name: &[u8], done: Done<Option<Attr>>) {
        let name: Box<[u8]> = name.into();
        let done = counted(timed(ItemKind::Listing, Some(parent), done), |a| {
            a.as_ref().map(|a| a.ino)
        });
        self.with(|s, up| s.lookup(up, parent, name, false, done));
    }

    /// [`Fs::lookup`] for the agent itself, which also sees what streaming hides from the kernel.
    pub fn lookup_all(&self, parent: Ino, name: &[u8], done: Done<Option<Attr>>) {
        let done = timed(ItemKind::Listing, None, done);
        self.with(|s, up| s.lookup(up, parent, name.into(), true, done));
    }

    /// The kernel dropped `n` lookups of `ino` (FORGET).
    pub fn forget(&self, ino: Ino, n: u64) {
        self.lock().forgotten(ino, n);
    }

    /// The kernel opens files itself from now on: CREATE gives handle 0 (N1).
    pub fn set_no_open(&self, on: bool) {
        self.lock().no_open = on;
    }

    pub fn no_open(&self) -> bool {
        self.lock().no_open
    }

    /// The last journal operation sent so far.
    pub fn journal_seq(&self) -> u64 {
        self.lock().seq
    }

    /// Where to send the files whose attributes and pages the kernel is to drop (N5).
    pub fn set_inval(&self, tx: std::sync::mpsc::Sender<Inval>) {
        self.lock().inval = Some(tx);
    }

    /// The kernel dropped the attributes and pages of `ino`, as asked through
    /// [`Fs::set_inval`]'s channel.
    pub fn invalidated(&self, ino: Ino) {
        self.invalidated_at(ino, Instant::now());
    }

    pub(crate) fn invalidated_at(&self, ino: Ino, now: Instant) {
        self.lock().invalidated(ino, now);
    }

    /// Forgets the attributes learned so far and asks for the listings again: they may be older
    /// than the client's tree after a wait. Only before the kernel sees the file system.
    pub fn relist(&self) {
        self.with(|s, up| s.relist(up));
    }

    pub fn getattr(&self, ino: Ino) -> Result<Attr, Errno> {
        self.lock().attr(ino)
    }

    pub fn readlink(&self, ino: Ino) -> Result<Vec<u8>, Errno> {
        let s = self.lock();
        let n = s.node(ino)?;
        if n.kind != Kind::Symlink {
            return Err(libc::EINVAL);
        }
        Ok(n.target.to_vec())
    }

    /// Opens a directory once its listing is whole; the handle reads a snapshot of it.
    pub fn opendir(&self, ino: Ino, done: Done<u64>) {
        self.with(|s, up| s.opendir(up, ino, false, timed(ItemKind::Listing, Some(ino), done)));
    }

    /// [`Fs::opendir`] as [`Fs::lookup_all`].
    pub fn opendir_all(&self, ino: Ino, done: Done<u64>) {
        self.with(|s, up| s.opendir(up, ino, true, timed(ItemKind::Listing, None, done)));
    }

    /// Results are sent from now on while the build runs (overlay-mode V3). With `veil`, the
    /// kernel is not told of what they make: the build's overlay reads this file system below,
    /// and would show a file there again once the build removed it.
    pub fn stream(&self, veil: bool) {
        self.lock().streaming.veil = veil;
    }

    /// Gives `name` in `parent` the whole content `blob`, which `stamp` describes, made where it is missing, and has it
    /// uploaded at once. Fails where something other than a file is there.
    pub fn put_whole(
        &self,
        parent: Ino,
        name: &[u8],
        blob: Arc<Blob>,
        stamp: Stamp,
        done: Done<()>,
    ) {
        let done = timed(ItemKind::Listing, None, done);
        self.with(|s, up| s.put_whole(up, parent, name.into(), blob, stamp, done));
    }

    /// Whether the client took the last streamed result of `ino`; none while it has not said.
    /// True for a file that was not streamed.
    pub fn taken(&self, ino: Ino) -> Option<bool> {
        match self.lock().streaming.results.get(&ino) {
            None => Some(true),
            Some(Answer::Waiting(_)) => None,
            Some(Answer::Refused(_)) => Some(false),
        }
    }

    /// Whether a process of the build may be reading the client's file `ino`: it would meet what
    /// replaces the content.
    pub fn is_shown(&self, ino: Ino) -> bool {
        self.lock().nodes.get(&ino).is_some_and(|n| n.shown)
    }

    /// The session's staging, for content to hand to [`Fs::put_whole`].
    pub fn staging(&self) -> &Arc<Staging> {
        &self.staging
    }

    pub fn readdir(&self, fh: u64) -> Option<Arc<Vec<DirItem>>> {
        self.lock().dir_snapshots.get(&fh).cloned()
    }

    /// What `name` in `dir` is now, for READDIRPLUS: a snapshot's entries are from its
    /// opendir, and the kernel would take an older size over the build's later writes. None
    /// for a name gone since; `.` and `..` are `item`'s object.
    /// The kernel takes a lookup of each entry but `.` and `..`: counted here, and taken
    /// back with [`Fs::forget`] for one the reply had no room for (N6).
    pub fn entry_now(&self, dir: Ino, item: &DirItem) -> Option<Attr> {
        let mut s = self.lock();
        let ino = match &*item.name {
            b"." | b".." => return s.attr(item.attr.ino).ok(),
            name => s.child(dir, name)?,
        };
        let a = s.attr(ino).ok()?;
        s.looked_up(ino);
        Some(a)
    }

    pub fn releasedir(&self, fh: u64) {
        self.lock().dir_snapshots.remove(&fh);
    }

    /// Opens a file; `write` asks for write access, copying local content up first unless
    /// `truncate`; `append` is `O_APPEND`.
    pub fn open(&self, ino: Ino, write: bool, truncate: bool, append: bool, done: Done<Opened>) {
        self.with(|s, up| {
            s.open(
                up,
                ino,
                write,
                truncate,
                append,
                timed(ItemKind::Data, Some(ino), done),
            )
        });
    }

    pub fn release(&self, fh: u64) {
        self.lock().release(fh, Instant::now());
    }

    pub fn read(&self, ino: Ino, offset: u64, size: u32, done: Done<Vec<u8>>) {
        self.with(|s, up| {
            s.show(ino);
            s.read(
                up,
                ino,
                offset,
                size as u64,
                true,
                timed(ItemKind::Data, Some(ino), done),
            )
        });
    }

    /// [`Fs::read`] that does not count as the build's: the union's, which tells with
    /// [`Fs::show`] what the build reads, as it also reads to copy a file up.
    pub fn read_copy(&self, ino: Ino, offset: u64, size: u32, done: Done<Vec<u8>>) {
        let done = timed(ItemKind::Data, Some(ino), done);
        self.with(|s, up| s.read(up, ino, offset, size as u64, true, done));
    }

    /// The build may read the client's content of `ino` from now on, through a handle that holds
    /// a lookup until [`Fs::forget`].
    pub fn show(&self, ino: Ino) {
        let mut s = self.lock();
        s.show(ino);
        s.looked_up(ino);
    }

    /// A write without a handle of the agent's: the kernel opened the file itself
    /// (fuse-no-open N2). The first copies local content up, as an open for writing does;
    /// `append` is `O_APPEND` (N5).
    pub fn write_ino(&self, ino: Ino, offset: u64, append: bool, data: &[u8], done: Done<u32>) {
        self.with(|s, up| {
            s.write_ino(
                up,
                ino,
                offset,
                append,
                data,
                timed(ItemKind::Data, Some(ino), done),
            )
        });
    }

    pub fn write(&self, fh: u64, offset: u64, data: &[u8]) -> Result<u32, Errno> {
        self.lock().write(fh, offset, false, data)
    }

    /// A write through a handle with `O_APPEND`. The kernel appends at the size it has, which
    /// a copy-up may have left smaller: on a handle opened with direct I/O for that
    /// ([`State::open`]) the bytes go to the end of the staged file. Every other handle
    /// writes at `offset`, which is right there, also for a `pwritev2` with `RWF_NOAPPEND`.
    pub fn append(&self, fh: u64, offset: u64, data: &[u8]) -> Result<u32, Errno> {
        self.lock().write(fh, offset, true, data)
    }

    pub fn create(&self, parent: Ino, name: &[u8], mode: u32, done: Done<(Attr, u64)>) {
        let name: Box<[u8]> = name.into();
        let done = counted(timed(ItemKind::Listing, None, done), |(a, _)| Some(a.ino));
        self.with(|s, up| s.create(up, parent, name, mode, done));
    }

    pub fn mkdir(&self, parent: Ino, name: &[u8], mode: u32, done: Done<Attr>) {
        let name: Box<[u8]> = name.into();
        let done = counted(timed(ItemKind::Listing, None, done), |a| Some(a.ino));
        self.with(|s, up| s.mkdir(up, parent, name, mode, done));
    }

    pub fn symlink(&self, parent: Ino, name: &[u8], target: &[u8], done: Done<Attr>) {
        let (name, target): (Box<[u8]>, Box<[u8]>) = (name.into(), target.into());
        let done = counted(timed(ItemKind::Listing, None, done), |a| Some(a.ino));
        self.with(|s, up| s.symlink(up, parent, name, target, done));
    }

    pub fn link(&self, ino: Ino, parent: Ino, name: &[u8], done: Done<Attr>) {
        let name: Box<[u8]> = name.into();
        let done = counted(timed(ItemKind::Listing, None, done), |a| Some(a.ino));
        self.with(|s, up| s.link(up, ino, parent, name, done));
    }

    pub fn unlink(&self, parent: Ino, name: &[u8], dir: bool, done: Done<()>) {
        let name: Box<[u8]> = name.into();
        self.with(|s, up| s.unlink(up, parent, name, dir, timed(ItemKind::Listing, None, done)));
    }

    pub fn rename(
        &self,
        parent: Ino,
        name: &[u8],
        new_parent: Ino,
        new_name: &[u8],
        flags: u32,
        done: Done<()>,
    ) {
        let (name, new_name): (Box<[u8]>, Box<[u8]>) = (name.into(), new_name.into());
        self.with(|s, up| {
            s.rename(
                up,
                parent,
                name,
                new_parent,
                new_name,
                flags,
                timed(ItemKind::Listing, None, done),
            )
        });
    }

    pub fn setattr(&self, ino: Ino, set: SetAttrs, done: Done<Attr>) {
        self.with(|s, up| s.setattr(up, ino, set, timed(ItemKind::Data, None, done)));
    }

    /// The resolved path of `node` below the root, once the listings on its way are known.
    pub fn path_of(&self, node: NodeRef) -> Option<Vec<Box<[u8]>>> {
        self.lock().path_of(node)
    }

    /// The tree path of a directory the kernel knows, `/`-separated; empty for the root.
    pub fn rel_path(&self, ino: Ino) -> Option<Vec<u8>> {
        Some(self.lock().names_of(ino)?.join(&b'/'))
    }

    /// What the client had at `rel` (`/`-separated, below the root) when this session first
    /// learned of it, from the listings it holds: absent where a complete listing lacks the
    /// name, unknown where no listing tells (overlay-mode V4).
    pub fn base_of(&self, rel: &[u8]) -> crate::overlay::Base {
        use crate::overlay::Base;
        let s = self.lock();
        match s.ino_at(rel) {
            Ok(ino) => s.nodes.get(&ino).map_or(Base::Absent, Node::base),
            Err(base) => base,
        }
    }

    /// The entries below the directory `rel` that the listings held name, each with its base as
    /// [`Fs::base_of`] has it.
    pub fn known_below(&self, rel: &[u8]) -> Vec<(Vec<u8>, crate::overlay::Base)> {
        let s = self.lock();
        let Ok(top) = s.ino_at(rel) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut dirs = vec![(rel.to_vec(), top)];
        while let Some((dir, ino)) = dirs.pop() {
            let listing = s.nodes.get(&ino).and_then(|n| n.listing.as_ref());
            for (name, child) in listing.iter().flat_map(|l| &l.entries) {
                let path = crate::overlay::join(&dir, name);
                let node = &s.nodes[child];
                if node.kind == Kind::Dir {
                    dirs.push((path.clone(), *child));
                }
                out.push((path, node.base()));
            }
        }
        out
    }

    /// Whether the kernel opened the client's directory at `rel` in this session, as every
    /// listing does, and every `rmdir` through unionfs (change freebsd-overlay G5).
    pub fn opened_dir(&self, rel: &[u8]) -> bool {
        let s = self.lock();
        s.ino_at(rel)
            .is_ok_and(|ino| s.nodes.get(&ino).is_some_and(|n| n.opened))
    }

    /// Files whose last close is `UPLOAD_DELAY` old, or all written files with `all`, frozen
    /// for their CLOSE_WRITE.
    pub fn take_due(&self, all: bool) -> Vec<Due> {
        self.lock().take_due(Instant::now(), all)
    }

    /// [`Fs::take_due`] at a given instant, for tests that must not depend on sleeps.
    #[cfg(test)]
    pub(crate) fn take_due_at(&self, now: Instant, all: bool) -> Vec<Due> {
        self.lock().take_due(now, all)
    }

    /// Journals CLOSE_WRITE for `due` (with its hash, if it has one), then its mtime, and queues
    /// its upload.
    pub fn close_write(&self, due: Due, hash: Option<[u8; 32]>) {
        self.with(|s, up| s.close_write(up, due, hash));
    }

    /// The next upload piece to send: content id, file, offset and length.
    pub fn next_piece(&self) -> Option<(u64, Arc<Blob>, u64, usize)> {
        self.lock().next_piece()
    }

    pub fn piece_sent(&self, content: u64, len: usize) {
        self.lock().piece_sent(content, len);
    }

    /// Journals the files that are due (all written files with `all`), hashing those of
    /// [`HASH_MIN`] or more, then queues upload pieces while the upload class holds less than
    /// `room` bytes. True when it stopped at a full class with pieces left to queue. Called from
    /// one thread only.
    pub fn upload_step(&self, all: bool, room: usize) -> bool {
        for mut due in self.take_due(all) {
            self.return_index(&mut due);
            let hash = if due.size >= HASH_MIN {
                due.blob.file().and_then(|f| hash_file(&f, due.size)).ok()
            } else {
                None
            };
            self.close_write(due, hash);
        }
        loop {
            let Some((content, blob, offset, len)) = self.next_piece() else {
                return false;
            };
            if self.up.queued(Class::U4) >= room {
                return true;
            }
            let mut buf = vec![0; len];
            // A staged file that can't be read back (a bug or a failing disk): the piece goes
            // empty, so the client reports the content missing.
            if blob
                .file()
                .and_then(|f| f.read_exact_at(&mut buf, offset))
                .is_err()
            {
                buf.clear();
                self.lock().stats.errors += 1;
            }
            self.up.wdata(content, offset, buf);
            self.piece_sent(content, len);
        }
    }

    /// A git index the build wrote goes back with the client's inodes and owner (GI5), in a file
    /// of its own: the build keeps reading the mount's. One this can't do goes as written.
    fn return_index(&self, due: &mut Due) {
        if due.size > INDEX_MAX {
            return;
        }
        let Some((top, client)) = self.lock().index_owner(due.ino) else {
            return;
        };
        let read = || {
            let mut bytes = vec![0; due.size as usize];
            due.blob.file()?.read_exact_at(&mut bytes, 0)?;
            io::Result::Ok(bytes)
        };
        let Some(index) = read().ok().and_then(Index::parse) else {
            return;
        };
        let (bytes, n) = self.lock().returned_index(top, client, index);
        // Staged work depends on it: only one that parses, checksum and all, goes back.
        let Some(index) = Index::parse(bytes).filter(|_| n > 0) else {
            return;
        };
        let write = || {
            let (blob, file) = self.staging.create()?;
            file.write_all_at(index.bytes(), 0)?;
            io::Result::Ok(blob)
        };
        if let Ok(blob) = write() {
            due.blob = Arc::new(blob);
            self.lock().stats.git_index_returned += n as u64;
        }
    }

    /// Removes the session's staged files (D13), at its end.
    pub fn remove_staging(&self) {
        self.staging.remove_all();
    }

    pub fn staging_dir(&self) -> &Path {
        self.staging.dir()
    }

    /// Result bytes not yet queued for upload: written files not yet journaled, and what
    /// uploads have left. Copy-back keeps it small, so a signal finds little to finish.
    /// Files without names never upload, so they are not counted (as in `results_done`).
    pub fn upload_backlog(&self) -> u64 {
        let s = self.lock();
        let left: u64 = s
            .uploads
            .iter()
            .filter(|u| u.phase != Phase::Verify)
            .map(|u| u.size.saturating_sub(u.sent))
            .sum();
        let unsent: u64 = (s.dirty.iter())
            .filter_map(|ino| s.nodes.get(ino))
            .filter(|n| !n.names.is_empty() && n.staged.as_ref().is_some_and(|st| st.dirty))
            .map(|n| n.size)
            .sum();
        left + unsent
    }

    /// Every written file is journaled and uploaded (or its upload skipped): no upload is queued
    /// or waits for its hash answer, and no file waits to be journaled.
    pub fn results_done(&self) -> bool {
        let s = self.lock();
        #[cfg(test)]
        s.check_dirty();
        s.uploads.is_empty()
            && s.journaling == 0
            && !s.dirty.iter().any(|ino| {
                s.nodes.get(ino).is_some_and(|n| {
                    !n.names.is_empty() && n.staged.as_ref().is_some_and(|st| st.dirty)
                })
            })
    }

    /// Logs the build's waits on the link from now on, at most `cap` (push-hints H1).
    pub fn log_waits(&self, cap: usize) {
        self.lock().wait_cap = cap;
    }

    /// The build's waits on the link, in start order.
    pub fn take_waits(&self) -> Vec<acola_proto::Wait> {
        let mut w = std::mem::take(&mut self.lock().waits);
        w.sort_unstable_by_key(|w| w.start_us);
        w
    }

    pub fn stats(&self) -> Counters {
        let s = self.lock();
        Counters {
            store_size: s.store.cap(),
            push_read: s.store.pushed_read,
            push_evicted: s.store.pushed_evicted,
            ..s.stats.clone()
        }
    }

    /// Counts an error of the agent's own, shown as "agent errors" (D15).
    pub fn note_error(&self) {
        self.lock().stats.errors += 1;
    }

    /// Inodes in the dirty set, stale ones included.
    #[cfg(test)]
    pub(crate) fn dirty_len(&self) -> usize {
        self.lock().dirty.len()
    }
}

/// Results sent while the build runs (overlay-mode V3).
#[derive(Default)]
struct Streaming {
    /// What they make is hidden from the kernel: an overlay reads this file system below.
    veil: bool,
    /// What the client said of each file's last result; nothing for one it took.
    results: HashMap<Ino, Answer>,
}

enum Answer {
    /// Nothing yet.
    Waiting(Carrier),
    Refused(Carrier),
}

/// The journal operations of a streamed file's result, once they are sent.
#[derive(Default, Clone, Copy)]
struct Carrier {
    create: Option<u64>,
    /// CLOSE_WRITE's sequence number and content.
    close: Option<(u64, u64)>,
}

/// SETATTR's changes.
#[derive(Debug, Default, Clone, Copy)]
pub struct SetAttrs {
    pub mode: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<i64>,
    pub mtime: Option<i64>,
}

impl State {
    /// The node at `rel` (`/`-separated, below the root) through the listings held; else
    /// absent where a complete listing lacks a name, unknown where no listing tells.
    fn ino_at(&self, rel: &[u8]) -> Result<Ino, crate::overlay::Base> {
        self.walk(ROOT, rel).map_err(|(_, base)| base)
    }

    /// [`State::ino_at`] below `ino`; an error comes with the node it stopped at.
    fn walk(&self, mut ino: Ino, rel: &[u8]) -> Result<Ino, (Ino, crate::overlay::Base)> {
        use crate::overlay::Base;
        for name in rel.split(|&b| b == b'/') {
            let Some(l) = self.nodes.get(&ino).and_then(|n| n.listing.as_ref()) else {
                return Err((ino, Base::Unknown));
            };
            match l.entries.get(name) {
                Some(&child) => ino = child,
                None if l.is_complete() => return Err((ino, Base::Absent)),
                None => return Err((ino, Base::Unknown)),
            }
        }
        Ok(ino)
    }

    /// Logs a wait of `ns` on the link for `ino`'s listing or content, which began at `start`.
    fn log_wait(&mut self, ino: Ino, kind: ItemKind, start: Instant, ns: u64) {
        let Some(n) = self.nodes.get(&ino).filter(|_| self.wait_cap > 0) else {
            return;
        };
        if self.waits.len() >= self.wait_cap {
            self.stats.waits_dropped += 1;
            return;
        }
        self.waits.push(acola_proto::Wait {
            node: n.r,
            kind,
            start_us: start.saturating_duration_since(self.born).as_micros() as u64,
            wait_us: ns / 1_000,
        });
    }

    fn node(&self, ino: Ino) -> Result<&Node, Errno> {
        self.nodes.get(&ino).ok_or(libc::ENOENT)
    }

    fn attr(&self, ino: Ino) -> Result<Attr, Errno> {
        Ok(self.node(ino)?.attr(ino))
    }

    fn new_ino(&mut self) -> Ino {
        let ino = self.next_ino;
        self.next_ino += 1;
        ino
    }

    fn new_req(&mut self) -> u64 {
        let r = self.next_req;
        self.next_req += 1;
        r
    }

    fn new_node(r: NodeRef, kind: Kind, mode: u32) -> Node {
        let t = now_ns();
        Node {
            r,
            kind,
            mode,
            size: 0,
            diverged: false,
            atime: None,
            mtime: t,
            ctime: t,
            // A new object's first name, or a directory's `.`, adds one.
            nlink: (kind == Kind::Dir).into(),
            version: 0,
            version_req: 0,
            target: Box::default(),
            names: Vec::new(),
            listing: None,
            fetching: false,
            dir_error: None,
            staged: None,
            opens: 0,
            lookups: 0,
            ra_next: 0,
            ra_window: 1,
            first: None,
            opened: false,
            relisting: false,
            client: (mode, t),
            own: Vec::new(),
            served: false,
            shown: false,
            torn: None,
            index: None,
            veiled: false,
        }
    }

    /// The inode of local object `r`, made or updated from `a`. Objects the build changed keep
    /// what the build gave them.
    fn learn(&mut self, r: NodeRef, a: &acola_proto::Attr<'_>) -> Ino {
        let seen = crate::overlay::Seen {
            kind: a.kind,
            mode: a.mode,
            size: a.size,
            mtime: a.mtime,
        };
        if let Some(&ino) = self.by_ref.get(&r) {
            let n = self.nodes.get_mut(&ino).unwrap();
            let again = n.first.is_none() && !n.r.is_remote();
            if again {
                (n.first, n.nlink) = (Some(seen), a.nlink);
            }
            if State::follows_local(&self.copies, ino, n)
                && (again || n.listing.as_ref().is_none_or(|l| !l.is_complete()))
            {
                self.refresh(ino, a);
            }
            return ino;
        }
        let ino = self.new_ino();
        let mut n = State::new_node(r, a.kind, a.mode);
        (n.size, n.mtime, n.ctime, n.version) = (a.size, a.mtime, a.ctime, a.ctime as u64);
        n.nlink = a.nlink;
        n.target = a.target.into();
        n.client = (a.mode, a.mtime);
        n.first = Some(seen);
        self.nodes.insert(ino, n);
        self.by_ref.insert(r, ino);
        ino
    }

    /// Takes the client's current attributes of `ino`, which follows the local side. If its
    /// content changed, the kernel drops what it holds of it; a reader that may have taken
    /// another size, or a part of the old content, fails.
    fn refresh(&mut self, ino: Ino, a: &acola_proto::Attr<'_>) {
        let n = self.nodes.get_mut(&ino).unwrap();
        let (version, size) = (a.ctime as u64, n.size.max(a.size));
        let other_version = n.version != version;
        // The version also moves when the client applies the build's own `chmod`s and `touch`es,
        // one by one; the build's last stay.
        let (mode, mtime) = std::mem::replace(&mut n.client, (a.mode, a.mtime));
        let own_mode = a.mode == mode || n.own.iter().any(|o| applied_as(o.0, a.mode));
        let own_mtime = a.mtime == mtime || n.own.iter().any(|o| stored_as(o.1, a.mtime));
        if (a.mode, a.mtime) != (mode, mtime)
            && let Some(applied) =
                (n.own.iter()).position(|o| applied_as(o.0, a.mode) && stored_as(o.1, a.mtime))
        {
            n.own.drain(..=applied);
        }
        let mode = if own_mode { n.mode } else { a.mode };
        let mtime = if own_mtime { n.mtime } else { a.mtime };
        let edited = n.kind == Kind::File && (n.size, n.mtime) != (a.size, mtime);
        let torn = a.size != n.size || n.served;
        n.diverged |= n.size != a.size;
        (n.kind, n.mode, n.size, n.mtime, n.ctime) = (a.kind, mode, a.size, mtime, a.ctime);
        n.version = version;
        n.version_req = self.next_req;
        n.target = a.target.into();
        if other_version {
            n.index = None;
            self.store.drop_other_versions(ino, size, version);
        }
        if edited {
            self.invalidate(ino, torn);
        }
    }

    /// Has the kernel drop the attributes and pages of `ino`, if it knows it; with `torn`, reads
    /// fail until it has.
    fn invalidate(&mut self, ino: Ino, torn: bool) {
        let n = self.nodes.get_mut(&ino).unwrap();
        if n.lookups == 0 {
            return;
        }
        n.served = false;
        if torn {
            n.torn = Some(Torn::Cached);
        }
        let sent = (self.inval.as_ref()).is_some_and(|tx| tx.send(Inval { ino, torn }).is_ok());
        if !sent {
            self.invalidated(ino, Instant::now());
        }
    }

    fn invalidated(&mut self, ino: Ino, now: Instant) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.torn = n.torn.map(|_| Torn::Until(now + TORN));
        }
    }

    /// Asks for the attributes of `ino`, whose content came at another version than those known.
    fn check(&mut self, up: &dyn Upstream, ino: Ino) {
        if self.attr_wait.contains_key(&ino) {
            return;
        }
        self.attr_wait.insert(ino, Vec::new());
        let req = self.new_req();
        self.pending.insert(req, Pending::Attr(ino));
        let node = self.nodes[&ino].r;
        up.send(&RemoteMsg::GetAttr(GetAttr { req, node }));
    }

    /// The answer to [`State::check`], or none if it failed.
    fn checked(&mut self, up: &dyn Upstream, ino: Ino, a: Option<&acola_proto::Attr<'_>>) {
        let waiting = self.attr_wait.remove(&ino).unwrap_or_default();
        if let Some(n) = self.nodes.get(&ino)
            && State::follows_local(&self.copies, ino, n)
        {
            match a {
                Some(a) => self.refresh(ino, a),
                // The size of the content that came is not known.
                None => self.invalidate(ino, true),
            }
        }
        for retry in waiting {
            retry(self, up);
        }
    }

    fn relist(&mut self, up: &dyn Upstream) {
        self.pending.clear();
        self.inflight.clear();
        self.attr_wait.clear();
        let mut dirs = Vec::new();
        for (&ino, n) in &mut self.nodes {
            // What a listing gives, the base of a copy-back included, comes with the new ones.
            n.names.clear();
            n.first = n.first.filter(|_| ino == ROOT);
            n.relisting = n.fetching || n.listing.is_some();
            (n.listing, n.fetching) = (None, false);
            if n.relisting {
                dirs.push(ino);
            }
        }
        self.check(up, ROOT);
        // As they were learned: from the root down.
        dirs.sort_unstable();
        for ino in dirs {
            self.fetch_dir(up, ino, None);
        }
    }

    fn on_msg(&mut self, up: &dyn Upstream, msg: &LocalMsg<'_>) {
        match msg {
            LocalMsg::Attr(a) => {
                if let Some(&Pending::Attr(ino)) = self.pending.get(&a.req) {
                    self.pending.remove(&a.req);
                    self.checked(up, ino, Some(&a.attr));
                }
            }
            LocalMsg::Dir(d) => {
                let ino = match d.req {
                    Some(req) => match self.pending.get(&req) {
                        Some(Pending::Dir(ino)) => *ino,
                        Some(Pending::Recheck { .. }) => return self.recheck_page(up, req, d),
                        _ => return,
                    },
                    None => match self.by_ref.get(&d.dir) {
                        Some(&ino) => ino,
                        None => return,
                    },
                };
                self.dir_page(up, ino, d);
                if let Some(req) = d.req
                    && self.nodes[&ino]
                        .listing
                        .as_ref()
                        .is_some_and(Listing::is_complete)
                {
                    self.pending.remove(&req);
                }
            }
            LocalMsg::Data(d) => match d.req {
                Some(req) => self.data(up, req, d),
                None => self.pushed_data(up, d),
            },
            LocalMsg::Err(e) => {
                if let Some(p) = self.pending.remove(&e.req) {
                    self.stats.errors += 1;
                    self.failed(up, p, acola_proto::errno::from_wire(e.errno));
                }
            }
            LocalMsg::Applied(a) => {
                self.streamed_applied(a);
                for h in &a.hashed {
                    let Some(i) = self.uploads.iter().position(|u| u.content == h.content) else {
                        continue;
                    };
                    if h.have {
                        self.uploads.remove(i);
                        self.stats.upload_skipped += 1;
                    } else if self.uploads[i].phase == Phase::Asked {
                        self.uploads[i].phase = Phase::Whole;
                    }
                }
            }
            LocalMsg::Signature(sig) => {
                let Some(u) = (self.uploads.iter_mut())
                    .find(|u| u.content == sig.content && u.phase == Phase::Asked)
                else {
                    return;
                };
                u.phase = Phase::Scanning;
                self.deltas.push(crate::delta::Job {
                    content: u.content,
                    blob: u.blob.clone(),
                    size: u.size,
                    base: sig.size,
                    block: sig.block,
                    sums: sig.sums.to_vec(),
                });
            }
            LocalMsg::DeltaEnd(e) => {
                // Also while Asked: on another lane, DELTA_END may overtake its SIGNATURE.
                let Some(i) = self
                    .uploads
                    .iter()
                    .position(|u| u.content == e.content && u.phase != Phase::Whole)
                else {
                    return;
                };
                if e.refetch {
                    let u = &mut self.uploads[i];
                    (u.phase, u.sent) = (Phase::Whole, 0);
                    self.stats.delta_refetched += 1;
                } else {
                    self.uploads.remove(i);
                }
            }
            _ => {}
        }
    }

    fn dir_page(&mut self, up: &dyn Upstream, ino: Ino, d: &acola_proto::Dir<'_>) {
        let pushed = d.req.is_none();
        if pushed && self.nodes[&ino].relisting {
            return;
        }
        // Pages of one listing are of one version: a push and an answer of the same directory
        // may cross a local change. The answer's version wins.
        if let Some(l) = &mut self.nodes.get_mut(&ino).unwrap().listing
            && !l.pages.is_empty()
            && !l.is_complete()
            && l.version != d.version
        {
            if pushed {
                return;
            }
            let dropped = std::mem::take(l).entries;
            for (name, child) in dropped {
                if let Some(c) = self.nodes.get_mut(&child) {
                    c.names.retain(|(p, n)| (*p, &**n) != (ino, &*name));
                }
            }
        }
        let complete = match &self.nodes[&ino].listing {
            Some(l) => l.is_complete() || l.pages.contains(&d.page),
            None => false,
        };
        // A whole listing is never replaced in a session: the build may have changed it.
        if complete || self.nodes[&ino].kind != Kind::Dir {
            return;
        }
        if pushed {
            self.stats.dir_pushed += 1;
        } else {
            self.stats.dir_pages += 1;
        }
        let mut learned = Vec::with_capacity(d.entries.len());
        for e in &d.entries {
            let child = self.learn(e.node, &e.attr);
            let n = self.nodes.get_mut(&child).unwrap();
            if !n.names.iter().any(|(p, nm)| *p == ino && **nm == *e.name) {
                n.names.push((ino, e.name.into()));
            }
            learned.push((Box::<[u8]>::from(e.name), child));
        }
        let n = self.nodes.get_mut(&ino).unwrap();
        let l = n.listing.get_or_insert_with(Listing::default);
        l.version = d.version;
        l.entries.extend(learned);
        l.pages.insert(d.page);
        if d.last {
            l.last = Some(d.page);
        }
        if l.is_complete() {
            self.stats.dir_ahead += u64::from(pushed && !n.fetching);
            (n.fetching, n.relisting) = (false, false);
        }
        self.wake_dir(up, ino);
    }

    fn wake_dir(&mut self, up: &dyn Upstream, ino: Ino) {
        for retry in self.dir_wait.remove(&ino).unwrap_or_default() {
            retry(self, up);
        }
    }

    fn wake_chunk(&mut self, up: &dyn Upstream, key: (Ino, u64)) {
        for retry in self.chunk_wait.remove(&key).unwrap_or_default() {
            retry(self, up);
        }
    }

    /// Pushed contents: kept when they are a whole file at the version the build sees and the
    /// store takes them ([`Store::insert_pushed`]); otherwise dropped, counted by reason.
    fn pushed_data(&mut self, up: &dyn Upstream, d: &acola_proto::Data<'_>) {
        let ino = match self.push_target(d) {
            Ok(ino) => ino,
            Err(why) => {
                self.stats.push_dropped_by[why as usize] += 1;
                return;
            }
        };
        self.stats.push_files += 1;
        self.stats.push_bytes += d.bytes.len() as u64;
        // A reader waiting on a READ in flight is answered now.
        self.wake_chunk(up, (ino, 0));
    }

    /// The node a push is kept for, or why it is dropped; keeps it in the store when it may.
    fn push_target(&mut self, d: &acola_proto::Data<'_>) -> Result<Ino, Dropped> {
        let ino = *self.by_ref.get(&d.node).ok_or(Dropped::Unlisted)?;
        let n = &self.nodes[&ino];
        if n.kind != Kind::File {
            return Err(Dropped::NotFile);
        }
        if n.staged.is_some() || self.copies.contains_key(&ino) {
            return Err(Dropped::Written);
        }
        if n.version != d.version || d.offset != 0 || !d.eof || d.bytes.len() as u64 != n.size {
            return Err(Dropped::Stale);
        }
        self.store
            .insert_pushed((ino, 0), d.version, d.bytes)
            .map_err(|r| match r {
                Refused::Held => Dropped::Held,
                Refused::Full => Dropped::Full,
            })?;
        Ok(ino)
    }

    fn data(&mut self, up: &dyn Upstream, req: u64, d: &acola_proto::Data<'_>) {
        self.stats.data_bytes += d.bytes.len() as u64;
        match self.pending.get_mut(&req) {
            Some(Pending::Chunks(p)) => {
                let ino = p.ino;
                let Some(n) = self.nodes.get(&ino) else {
                    self.pending.remove(&req);
                    return;
                };
                let keep = !State::follows_local(&self.copies, ino, n);
                // Replies come in any order, on lane 0 and a bulk lane: this one may be older
                // than the copy-up that staged the file, or than one in flight, which gives the
                // size when it ends. The size and version of a staged file are the build's.
                // A reply older than the version known gives neither, unless it answers a
                // request sent after that version was learned (separate-flows F5).
                let older = d.version < n.version;
                let stale = !keep && older && req < n.version_req;
                let size = d.eof.then(|| d.offset + d.bytes.len() as u64);
                let newer = n.version != d.version || size.is_some_and(|s| s != n.size);
                // The file changed locally: these bytes are its new version, whose size and
                // times come with its attributes.
                let changed = !keep && !stale && newer;
                if changed && older {
                    // The local clock went back: the store keeps no chunk of the old one.
                    self.store.drop_other_versions(ino, n.size, d.version);
                }
                if let Some(size) = size {
                    p.end = Some(size.div_ceil(CHUNK));
                }
                let piece = p.piece(d);
                if !matches!(piece, Piece::Pending) {
                    p.arrived += 1;
                }
                // The pieces may come in any order: the reply ends when all of them are here,
                // not at the one with eof.
                let (first, count, complete) = (p.first, p.count, p.complete());
                let c = match piece {
                    // The store keeps a newer chunk: the waiters of a stale one ask again.
                    Piece::Whole(c, bytes) => {
                        self.store.insert((ino, c), d.version, bytes);
                        Some(c)
                    }
                    Piece::Dropped(c) => Some(c),
                    Piece::Pending => None,
                };
                if changed {
                    self.check(up, ino);
                }
                if let Some(c) = c {
                    self.inflight.remove(&(ino, c));
                    self.wake_chunk(up, (ino, c));
                }
                if complete {
                    self.pending.remove(&req);
                    // Chunks past the end, or not sent: their waiters retry and ask again.
                    for c in first..first + count {
                        if self.inflight.remove(&(ino, c)).is_some() {
                            self.wake_chunk(up, (ino, c));
                        }
                    }
                }
            }
            Some(&mut Pending::Copy(ino)) => {
                let Some(c) = self.copies.get_mut(&ino) else {
                    self.pending.remove(&req);
                    return;
                };
                if c.version.is_some_and(|v| v != d.version) {
                    if d.offset != 0 {
                        // Pieces of two versions mixed: the copy would hold neither. Waiters
                        // get EIO and a later open copies again.
                        c.failed = Some(libc::EIO);
                        self.pending.remove(&req);
                        self.copied(up, ino, None);
                        return;
                    }
                    // The client starts a whole READ again from offset 0 at the new version
                    // when the file changes while it reads (D13).
                    (c.received, c.size) = (0, None);
                }
                c.version = Some(d.version);
                if c.failed.is_none()
                    && let Err(e) = c
                        .blob
                        .file()
                        .and_then(|f| f.write_all_at(d.bytes, d.offset))
                {
                    c.failed = Some(io_errno(e));
                }
                c.received += d.bytes.len() as u64;
                if d.eof {
                    c.size = Some(d.offset + d.bytes.len() as u64);
                }
                // The pieces may come in any order: complete when every byte is here.
                if let Some(size) = c.size
                    && size == c.received
                {
                    self.pending.remove(&req);
                    // A restart may have left a longer file's bytes past the end.
                    if c.failed.is_none()
                        && let Err(e) = c.blob.file().and_then(|f| f.set_len(size))
                    {
                        c.failed = Some(io_errno(e));
                    }
                    self.copied(up, ino, Some(size));
                }
            }
            _ => {}
        }
    }

    fn failed(&mut self, up: &dyn Upstream, p: Pending, errno: Errno) {
        match p {
            // Its entries stay as they are: git reads the files.
            Pending::Recheck { index, .. } => self.rechecked(up, index),
            Pending::Dir(ino) => {
                if let Some(n) = self.nodes.get_mut(&ino) {
                    // Asked for later, it is not `afresh`: the build may have seen its files
                    // under other names by then.
                    (n.fetching, n.relisting) = (false, false);
                    n.dir_error = Some(errno);
                }
                self.wake_dir(up, ino);
                if let Some(n) = self.nodes.get_mut(&ino) {
                    n.dir_error = None;
                }
            }
            Pending::Chunks(Chunks {
                ino, first, count, ..
            }) => {
                for c in first..first + count {
                    if let Some(e) = self.inflight.get_mut(&(ino, c)) {
                        *e = Some(errno);
                        self.wake_chunk(up, (ino, c));
                        self.inflight.remove(&(ino, c));
                    }
                }
            }
            Pending::Copy(ino) => {
                if let Some(c) = self.copies.get_mut(&ino) {
                    c.failed = Some(errno);
                }
                self.copied(up, ino, None);
            }
            Pending::Attr(ino) => self.checked(up, ino, None),
        }
    }

    /// A directory's listing as far as it is known; asks for it if it is not complete.
    fn fetch_dir(&mut self, up: &dyn Upstream, ino: Ino, wanted: Option<&[u8]>) {
        let n = &self.nodes[&ino];
        if n.fetching {
            self.stats.coalesced += 1;
            return;
        }
        let (r, afresh) = (n.r, n.relisting);
        let req = self.new_req();
        self.nodes.get_mut(&ino).unwrap().fetching = true;
        self.pending.insert(req, Pending::Dir(ino));
        self.stats.dir_requests += 1;
        up.send(&RemoteMsg::GetDir(GetDir {
            req,
            dir: r,
            cached: None,
            wanted,
            afresh: afresh.then_some(true),
        }));
    }

    /// Runs `f` once the directory `ino`'s listing is whole: now, or after it arrives.
    fn with_listing<T: 'static>(
        &mut self,
        up: &dyn Upstream,
        ino: Ino,
        wanted: Option<&[u8]>,
        done: Then<T>,
        f: impl FnOnce(&mut State, &dyn Upstream) -> Result<T, Errno> + Send + 'static,
    ) {
        if let Err(e) = self.listable(ino) {
            return done(self, Err(e));
        }
        if self.complete(ino) {
            let r = f(self, up);
            return done(self, r);
        }
        let again: Option<Box<[u8]>> = wanted.map(Into::into);
        self.wait_listing(up, ino, wanted, move |s, up| {
            s.with_listing(up, ino, again.as_deref(), done, f)
        });
    }

    fn lookup(
        &mut self,
        up: &dyn Upstream,
        parent: Ino,
        name: Box<[u8]>,
        all: bool,
        done: Then<Option<Attr>>,
    ) {
        if let Err(e) = check_name(&name) {
            return done(self, Err(e));
        }
        // A name in a page that has arrived needs no more of the listing (D1).
        if let Ok(n) = self.node(parent)
            && let Some(l) = &n.listing
            && let Some(&child) = l.entries.get(&name)
        {
            let a = self.shown_attr(child, all);
            return done(self, a);
        }
        let wanted = name.clone();
        self.with_listing(up, parent, Some(&wanted), done, move |s, _| {
            match s.child(parent, &name) {
                Some(c) => s.shown_attr(c, all),
                None => Ok(None),
            }
        });
    }

    /// The attributes of `ino`; none for one hidden from the kernel, unless `all`.
    fn shown_attr(&self, ino: Ino, all: bool) -> Result<Option<Attr>, Errno> {
        let n = self.node(ino)?;
        Ok((all || !n.veiled).then(|| n.attr(ino)))
    }

    fn child(&self, parent: Ino, name: &[u8]) -> Option<Ino> {
        self.nodes[&parent]
            .listing
            .as_ref()?
            .entries
            .get(name)
            .copied()
    }

    fn opendir(&mut self, up: &dyn Upstream, ino: Ino, all: bool, done: Then<u64>) {
        self.with_listing(up, ino, None, done, move |s, _| {
            s.nodes.get_mut(&ino).unwrap().opened = true;
            let l = s.nodes[&ino].listing.as_ref().unwrap();
            let parent = s.nodes[&ino].names.first().map_or(ROOT, |p| p.0);
            let mut items = vec![
                DirItem {
                    name: (*b".").into(),
                    attr: s.attr(ino)?,
                },
                DirItem {
                    name: (*b"..").into(),
                    attr: s.attr(parent)?,
                },
            ];
            for (name, &child) in &l.entries {
                let n = &s.nodes[&child];
                if all || !n.veiled {
                    items.push(DirItem {
                        name: name.clone(),
                        attr: n.attr(child),
                    });
                }
            }
            let fh = s.next_fh;
            s.next_fh += 1;
            s.dir_snapshots.insert(fh, Arc::new(items));
            Ok(fh)
        });
    }

    fn handle(&mut self, ino: Ino, write: bool) -> u64 {
        self.nodes.get_mut(&ino).unwrap().opens += 1;
        let fh = self.next_fh;
        self.next_fh += 1;
        self.handles.insert(fh, (ino, write));
        fh
    }

    fn open(
        &mut self,
        up: &dyn Upstream,
        ino: Ino,
        write: bool,
        truncate: bool,
        append: bool,
        done: Then<Opened>,
    ) {
        let kind = match self.node(ino) {
            Ok(n) => n.kind,
            Err(e) => return done(self, Err(e)),
        };
        if !write {
            let fh = self.handle(ino, false);
            let direct_io = false;
            return done(self, Ok(Opened { fh, direct_io }));
        }
        if self.read_only {
            return done(self, Err(libc::EROFS));
        }
        if kind != Kind::File {
            return done(self, Err(libc::EISDIR));
        }
        match self.writable(up, ino, truncate.then_some(0)) {
            Err(e) => done(self, Err(e)),
            Ok(Writable::Ready(file)) => {
                let n = self.nodes.get_mut(&ino).unwrap();
                // O_TRUNC: the kernel sends no SETATTR after it (FUSE_ATOMIC_O_TRUNC).
                if truncate {
                    if n.size > 0
                        && let Err(e) = file.set_len(0)
                    {
                        return done(self, Err(io_errno(e)));
                    }
                    let t = now_ns();
                    (n.size, n.mtime, n.ctime) = (0, t, t);
                    // The kernel sets its own size to 0 after the open.
                    n.diverged = false;
                }
                n.staged.as_mut().unwrap().writers += 1;
                // An append goes without the page cache when the kernel's size may not be the
                // file's: the kernel appends at the size it has and would cache the bytes
                // there, while `write` puts them at the end of the staged file.
                let direct_io = append && n.diverged;
                if truncate {
                    self.mark_dirty(ino);
                }
                let fh = self.handle(ino, true);
                if direct_io {
                    self.appends.insert(fh);
                }
                done(self, Ok(Opened { fh, direct_io }))
            }
            Ok(Writable::Wait) => self.after_copy(
                ino,
                Box::new(move |s, up| s.open(up, ino, write, truncate, append, done)),
            ),
        }
    }

    /// Runs `retry` once `ino`'s copy (up, or of a frozen file) ends.
    fn after_copy(&mut self, ino: Ino, retry: Retry) {
        self.copy_wait.entry(ino).or_default().push(retry);
    }

    /// The staging file the build writes `ino`'s content to: made empty with `size` 0, or
    /// copied up from the local content first (then `Wait`); a frozen file is copied first.
    fn writable(
        &mut self,
        up: &dyn Upstream,
        ino: Ino,
        size: Option<u64>,
    ) -> Result<Writable, Errno> {
        if let Some(c) = self.copies.get(&ino) {
            return match c.failed {
                Some(e) => Err(e),
                None => Ok(Writable::Wait),
            };
        }
        let n = &self.nodes[&ino];
        // A local file believed empty is copied up all the same: its size is the one listed,
        // and it may have content since. Only the build's own files are known to be empty.
        let empty = size == Some(0) || (n.staged.is_none() && n.size == 0 && n.r.is_remote());
        if let Some(st) = &n.staged {
            if !st.frozen || empty || n.size == 0 {
                return self.thaw(ino, empty).map(Writable::Ready);
            }
            // The copy for a rewrite, off the lock.
            let (from, size) = (st.blob.clone(), n.size);
            let (to, _) = self.staging_file()?;
            self.copies.insert(ino, Copy::new(to.clone()));
            self.work.push(Work::Thaw {
                ino,
                from,
                to,
                size,
            });
            return Ok(Writable::Wait);
        }
        let (blob, file) = self.staging_file()?;
        if empty {
            self.stage(ino, blob);
            self.mark_dirty(ino);
            return Ok(Writable::Ready(file));
        }
        // Copy up: every chunk from the store, off the lock, or the whole file from the local
        // side.
        let (r, version, size) = (n.r, n.version, n.size);
        let chunks = size.div_ceil(CHUNK);
        // Not for a file listed empty: every one of no chunks is in the store, and the copy
        // would be empty whatever the file holds now.
        let stored = (chunks > 0)
            .then(|| {
                (0..chunks)
                    .map(|c| self.store.get((ino, c), version))
                    .collect::<Option<Vec<_>>>()
            })
            .flatten();
        if let Some(chunks) = stored {
            self.copies.insert(ino, Copy::new(blob.clone()));
            self.work.push(Work::Store {
                ino,
                to: blob,
                chunks,
                size,
            });
            return Ok(Writable::Wait);
        }
        let req = self.new_req();
        self.pending.insert(req, Pending::Copy(ino));
        self.copies.insert(ino, Copy::new(blob));
        self.stats.copy_requests += 1;
        self.stats.data_misses += 1;
        up.send(&RemoteMsg::Read(Read {
            req,
            node: r,
            version,
            offset: 0,
            length: size,
            whole: true,
        }));
        Ok(Writable::Wait)
    }

    /// The staged file to write to. An upload reads a frozen one, so a rewrite goes to a copy
    /// (D13), or to a new empty file with `empty`. Copies here under the lock: [`State::writable`]
    /// leaves a non-empty one to [`Work::Thaw`]; a write reaches here only while the build ends.
    fn thaw(&mut self, ino: Ino, empty: bool) -> Result<Arc<File>, Errno> {
        let n = &self.nodes[&ino];
        let st = n.staged.as_ref().ok_or(libc::EIO)?;
        if !st.frozen {
            return st.blob.file().map_err(io_errno);
        }
        let (blob, file) = self.staging_file()?;
        if !empty {
            st.blob
                .file()
                .and_then(|from| copy_file(&from, &file, n.size))
                .map_err(io_errno)?;
        }
        let st = self.nodes.get_mut(&ino).unwrap().staged.as_mut().unwrap();
        (st.blob, st.frozen) = (blob, false);
        Ok(file)
    }

    /// A new staged file, and the file open.
    fn staging_file(&self) -> Result<(Arc<Blob>, Arc<File>), Errno> {
        let (blob, file) = self.staging.create().map_err(io_errno)?;
        Ok((Arc::new(blob), file))
    }

    /// Stages `blob` as `ino`'s content, not changed yet.
    fn stage(&mut self, ino: Ino, blob: Arc<Blob>) {
        let n = self.nodes.get_mut(&ino).unwrap();
        n.staged = Some(Staged {
            blob,
            writers: 0,
            dirty: false,
            closed: None,
            frozen: false,
        });
    }

    /// Stages a copy of `size` bytes as `ino`'s content.
    fn stage_copy(&mut self, ino: Ino, blob: Arc<Blob>, size: u64) {
        let n = self.nodes.get_mut(&ino).unwrap();
        let moved = n.size != size;
        n.diverged |= moved;
        n.size = size;
        self.stage(ino, blob);
        if moved {
            self.invalidate(ino, false);
        }
    }

    /// The size and version of `ino` follow the local side: it is neither staged nor being
    /// copied up, which gives the size when it ends.
    fn follows_local(copies: &HashMap<Ino, Copy>, ino: Ino, n: &Node) -> bool {
        n.staged.is_none() && !copies.contains_key(&ino)
    }

    /// `ino`'s staged content changed since its last CLOSE_WRITE.
    fn mark_dirty(&mut self, ino: Ino) {
        if let Some(st) = self.nodes.get_mut(&ino).and_then(|n| n.staged.as_mut()) {
            st.dirty = true;
            self.dirty.insert(ino);
        }
    }

    /// A copy made off the lock ended.
    fn copy_done(&mut self, up: &dyn Upstream, w: Work, r: io::Result<()>) {
        let (Work::Store { ino, to, .. } | Work::Thaw { ino, to, .. }) = &w;
        let ino = *ino;
        // Always the copy entry's own: `writable` starts no other copy of `ino` while it is
        // there.
        let Some(c) = self
            .copies
            .get_mut(&ino)
            .filter(|c| Arc::ptr_eq(&c.blob, to))
        else {
            return;
        };
        match (w, r) {
            (_, Err(e)) => {
                c.failed = Some(io_errno(e));
                self.copied(up, ino, None);
            }
            (Work::Store { size, .. }, Ok(())) => self.copied(up, ino, Some(size)),
            (Work::Thaw { from, size, .. }, Ok(())) => self.thawed(up, ino, &from, size),
        }
    }

    /// A frozen file's copy is made: the build writes to it from now on.
    fn thawed(&mut self, up: &dyn Upstream, ino: Ino, from: &Arc<Blob>, size: u64) {
        let to = self.copies.remove(&ino).unwrap().blob;
        match self.nodes.get_mut(&ino).map(|n| &mut n.staged) {
            Some(Some(st)) if Arc::ptr_eq(&st.blob, from) => (st.blob, st.frozen) = (to, false),
            // Its last name went while no handle was open, and the frozen content with it: the
            // opens waiting get the copy, as those of a copy-up do, and it goes at their last
            // close.
            Some(None) => self.stage_copy(ino, to, size),
            // Thawed meanwhile by a write while the build ended: this copy goes.
            _ => {}
        }
        for retry in self.copy_wait.remove(&ino).unwrap_or_default() {
            retry(self, up);
        }
    }

    /// A copy-up ended: with the size the local side sent, or failed.
    fn copied(&mut self, up: &dyn Upstream, ino: Ino, size: Option<u64>) {
        let Some(c) = self.copies.remove(&ino) else {
            return;
        };
        match (c.failed, size) {
            (None, Some(size)) if self.nodes.contains_key(&ino) => {
                let n = &self.nodes[&ino];
                // Edited at the same size: the kernel's pages may be of the old version.
                if c.version.is_some_and(|v| v != n.version) && n.size == size {
                    self.invalidate(ino, false);
                }
                self.stage_copy(ino, c.blob, size)
            }
            (failed, _) => {
                // Waiters see the error once, then a later open tries again.
                self.copies.insert(
                    ino,
                    Copy {
                        failed: Some(failed.unwrap_or(libc::EIO)),
                        ..Copy::new(c.blob)
                    },
                );
                for retry in self.copy_wait.remove(&ino).unwrap_or_default() {
                    retry(self, up);
                }
                self.copies.remove(&ino);
                return;
            }
        }
        for retry in self.copy_wait.remove(&ino).unwrap_or_default() {
            retry(self, up);
        }
    }

    fn release(&mut self, fh: u64, now: Instant) {
        let Some((ino, write)) = self.handles.remove(&fh) else {
            return;
        };
        self.appends.remove(&fh);
        let Some(n) = self.nodes.get_mut(&ino) else {
            return;
        };
        n.opens = n.opens.saturating_sub(1);
        if let Some(st) = n.staged.as_mut().filter(|_| write) {
            st.writers = st.writers.saturating_sub(1);
            st.idle(now);
        }
        n.drop_if_unused();
    }

    fn looked_up(&mut self, ino: Ino) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.lookups += 1;
        }
    }

    fn show(&mut self, ino: Ino) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.shown = true;
        }
    }

    /// The kernel dropped `by` lookups: an object without names loses its staged content at
    /// the last, as at its last handle's release.
    fn forgotten(&mut self, ino: Ino, by: u64) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.lookups = n.lookups.saturating_sub(by);
            // Its pages went with the last.
            n.served &= n.lookups > 0;
            n.shown &= n.lookups > 0;
            n.drop_if_unused();
        }
    }

    /// A read; `first` is false when it runs again after a wait, so readahead sees it once.
    fn read(
        &mut self,
        up: &dyn Upstream,
        ino: Ino,
        offset: u64,
        size: u64,
        first: bool,
        done: Then<Vec<u8>>,
    ) {
        let n = match self.node(ino) {
            Ok(n) => n,
            Err(e) => return done(self, Err(e)),
        };
        match n.kind {
            Kind::File => {}
            Kind::Dir => return done(self, Err(libc::EISDIR)),
            _ => return done(self, Err(libc::EINVAL)),
        }
        if let Some(st) = &n.staged {
            let end = offset.saturating_add(size).min(n.size);
            let mut buf = vec![0; end.saturating_sub(offset) as usize];
            let r = st
                .blob
                .file()
                .and_then(|f| read_at(&f, &mut buf, offset))
                .map(|k| {
                    buf.truncate(k);
                    buf
                });
            return done(self, r.map_err(io_errno));
        }
        if self.copies.get(&ino).is_some_and(|c| c.failed.is_none()) {
            // Content being copied up: read it once it is staged. A failed copy's waiters read
            // the local content instead of waiting for the next copy.
            return self.after_copy(
                ino,
                Box::new(move |s, up| s.read(up, ino, offset, size, first, done)),
            );
        }
        match n.torn {
            Some(Torn::Until(t)) if Instant::now() >= t => {
                self.nodes.get_mut(&ino).unwrap().torn = None;
            }
            Some(_) => return done(self, Err(libc::EIO)),
            None => {}
        }
        if let Some(waiting) = self.attr_wait.get_mut(&ino) {
            return waiting.push(Box::new(move |s: &mut State, up| {
                s.read(up, ino, offset, size, first, done)
            }));
        }
        let n = &self.nodes[&ino];
        let (version, file_size) = (n.version, n.size);
        let end = offset.saturating_add(size).min(file_size);
        if offset >= end {
            return done(self, Ok(Vec::new()));
        }
        match &n.index {
            Some(i) if i.version == version => {
                // The size can change without the version, within one tick of the clock.
                if let Some(b) = &i.matched
                    && let Some(part) = b.get(offset as usize..end as usize)
                {
                    let part = part.to_vec();
                    self.stats.store_hits += 1;
                    self.nodes.get_mut(&ino).unwrap().served = true;
                    return done(self, Ok(part));
                }
            }
            _ => {
                if let Some(top) = self.git_worktree(ino) {
                    let retry: IndexWait = Box::new(move |s, up, r| match r {
                        Ok(()) => s.read(up, ino, offset, size, false, done),
                        Err(e) => done(s, Err(e)),
                    });
                    return self.match_index(up, ino, top, retry);
                }
            }
        }
        let (c0, c1) = (offset / CHUNK, (end - 1) / CHUNK);
        // A failed chunk answers its waiters with its errno.
        if let Some(e) = (c0..=c1).find_map(|c| self.inflight.get(&(ino, c)).copied().flatten()) {
            return done(self, Err(e));
        }
        let missing: Vec<u64> = (c0..=c1)
            .filter(|&c| !self.store.contains((ino, c), version))
            .collect();
        if let Some(&wait) = missing.first()
            && self.inflight.contains_key(&(ino, wait))
        {
            self.stats.coalesced += 1;
        }
        // What the reader waits for goes before what it may read next.
        self.request_chunks(up, ino, &missing);
        if first {
            self.readahead(up, ino, c0, c1);
        }
        if let Some(&wait) = missing.first() {
            self.stats.data_misses += 1;
            return self
                .chunk_wait
                .entry((ino, wait))
                .or_default()
                .push(Box::new(move |s: &mut State, up| {
                    s.read(up, ino, offset, size, false, done)
                }));
        }
        self.stats.store_hits += 1;
        self.nodes.get_mut(&ino).unwrap().served = true;
        let mut out = Vec::with_capacity((end - offset) as usize);
        for c in c0..=c1 {
            let bytes = self.store.get((ino, c), version).unwrap();
            let from = offset.max(c * CHUNK) - c * CHUNK;
            let to = (end.min((c + 1) * CHUNK) - c * CHUNK).min(bytes.len() as u64);
            if from < to {
                out.extend_from_slice(&bytes[from as usize..to as usize]);
            }
        }
        done(self, Ok(out))
    }

    /// The directory whose `.git/index` `ino` is, when it is to be matched with the mount (GI1).
    fn git_worktree(&self, ino: Ino) -> Option<Ino> {
        // A failed copy-up is read as it is, like any file.
        (self.git_index && State::follows_local(&self.copies, ino, &self.nodes[&ino]))
            .then(|| self.in_git_dir(ino, &[b"index"]))?
    }

    /// The directory in whose `.git` `ino` has one of `names`.
    fn in_git_dir(&self, ino: Ino, names: &[&[u8]]) -> Option<Ino> {
        self.nodes.get(&ino)?.names.iter().find_map(|(dir, name)| {
            if !names.contains(&&**name) {
                return None;
            }
            let (top, git) = self.nodes.get(dir)?.names.first()?;
            (**git == *b".git").then_some(*top)
        })
    }

    /// The working tree of the index `ino` and the client's owner in it, once one was matched.
    /// git writes the index as `index.lock`, and may run hooks before it renames it.
    fn index_owner(&self, ino: Ino) -> Option<(Ino, Owner)> {
        if self.git_owner.is_empty() {
            return None;
        }
        let top = self.in_git_dir(ino, &[b"index", b"index.lock"])?;
        Some((top, *self.git_owner.get(&top)?))
    }

    /// `index`, of the working tree `top`, as the client's git would have it.
    fn returned_index(&self, top: Ino, client: Owner, index: Index) -> (Vec<u8>, usize) {
        index.returned(crate::platform::owner(), client, self.shown_below(top))
    }

    /// Matches the index `ino` with the files below `top`, once for all its readers (GI2, GI3),
    /// then runs `wait`.
    fn match_index(&mut self, up: &dyn Upstream, ino: Ino, top: Ino, wait: IndexWait) {
        if let Some(w) = self.index_wait.get_mut(&ino) {
            self.stats.coalesced += 1;
            return w.push(wait);
        }
        self.index_wait.insert(ino, vec![wait]);
        self.index_content(up, ino, top);
    }

    /// Reads the whole index, then goes on with the listings.
    fn index_content(&mut self, up: &dyn Upstream, ino: Ino, top: Ino) {
        if let Some(waiting) = self.attr_wait.get_mut(&ino) {
            return waiting.push(Box::new(move |s, up| s.index_content(up, ino, top)));
        }
        let n = &self.nodes[&ino];
        let (version, size) = (n.version, n.size);
        if size == 0 || !State::follows_local(&self.copies, ino, n) {
            return self.index_done(up, ino, Ok(()));
        }
        // The whole file has to stay in the store until it is here.
        if size > INDEX_MAX.min(self.store.cap() / 2) {
            self.stats.git_index_large += 1;
            return self.index_matched(up, ino, version, None);
        }
        let chunks = 0..size.div_ceil(CHUNK);
        let failed = |c| self.inflight.get(&(ino, c)).copied().flatten();
        if let Some(e) = chunks.clone().find_map(failed) {
            return self.index_done(up, ino, Err(e));
        }
        let missing: Vec<u64> = (chunks.clone())
            .filter(|&c| !self.store.contains((ino, c), version))
            .collect();
        if let Some(&wait) = missing.first() {
            self.stats.data_misses += 1;
            self.request_chunks(up, ino, &missing);
            let retry: Retry = Box::new(move |s, up| s.index_content(up, ino, top));
            return self.chunk_wait.entry((ino, wait)).or_default().push(retry);
        }
        let mut bytes = Vec::with_capacity(size as usize);
        for c in chunks {
            bytes.extend_from_slice(&self.store.get((ino, c), version).expect("in the store"));
        }
        match Index::parse(bytes) {
            Some(index) => self.index_listings(up, ino, top, version, index, HashSet::new()),
            None => {
                self.stats.git_index_unknown += 1;
                self.index_matched(up, ino, version, None);
            }
        }
    }

    /// Matches `index` once the listings of its directories are here, but for the `failed` ones.
    fn index_listings(
        &mut self,
        up: &dyn Upstream,
        ino: Ino,
        top: Ino,
        version: u64,
        index: Index,
        mut failed: HashSet<Ino>,
    ) {
        // Entries are sorted: those of one directory mostly follow each other.
        let mut last = None;
        let (mut listed, mut missing) = (BTreeSet::new(), BTreeSet::new());
        index.each(|path| {
            let (dir, _) = split_path(path);
            if last.as_deref() != Some(dir) {
                last = Some(dir.to_vec());
                match self.listed_dir(top, dir) {
                    Ok(dir) => _ = listed.insert(dir),
                    Err(needed) => missing.extend(needed),
                }
            }
        });
        missing.retain(|d| !failed.contains(d));
        if !missing.is_empty() {
            return self.wait_listings(up, missing, move |s, up, more| {
                failed.extend(more);
                s.index_listings(up, ino, top, version, index, failed);
            });
        }
        // A session keeps a whole listing as it first came: an edit since is only seen here. The
        // client has no listing of a directory the build made.
        listed.retain(|d| NodeRef::local(self.nodes[d].r.0).is_some());
        self.recheck(up, ino, listed, move |s, up, same| {
            s.index_entries(up, ino, top, version, index, &same);
        });
    }

    /// Matches the entries of `index` whose files are the `same` on the client.
    fn index_entries(
        &mut self,
        up: &dyn Upstream,
        ino: Ino,
        top: Ino,
        version: u64,
        index: Index,
        same: &HashSet<Ino>,
    ) {
        let entries = index.len();
        let mut shown = self.shown_below(top);
        let m = index.matched(crate::platform::owner(), |path| {
            shown(path).filter(|s| same.contains(&s.ino))
        });
        drop(shown);
        self.stats.git_index_matched += m.n as u64;
        self.stats.git_index_left += (entries - m.n) as u64;
        match m.owner {
            Some(o) => _ = self.git_owner.insert(top, o),
            None => _ = self.git_owner.remove(&top),
        }
        self.index_matched(up, ino, version, Some(m.bytes));
    }

    /// The client's file at a path below `top`, for paths in the order of an index.
    fn shown_below(&self, top: Ino) -> impl FnMut(&[u8]) -> Option<Shown> {
        let mut last: Option<(Vec<u8>, Option<Ino>)> = None;
        move |path| {
            let (dir, name) = split_path(path);
            let at = match &last {
                Some((d, at)) if d == dir => *at,
                _ => {
                    let at = self.listed_dir(top, dir).ok();
                    last = Some((dir.to_vec(), at));
                    at
                }
            };
            self.shown(self.child(at?, name)?)
        }
    }

    /// Asks for the listings of `dirs` once more, all at once, for the match of `index`, and runs
    /// `then` with the files that are on the client as the mount shows them.
    fn recheck(
        &mut self,
        up: &dyn Upstream,
        index: Ino,
        dirs: BTreeSet<Ino>,
        then: impl FnOnce(&mut State, &dyn Upstream, HashSet<Ino>) + Send + 'static,
    ) {
        if dirs.is_empty() {
            return then(self, up, HashSet::new());
        }
        let r = Recheck {
            left: dirs.len(),
            same: HashSet::new(),
            then: Box::new(then),
        };
        self.rechecks.insert(index, r);
        for dir in dirs {
            let req = self.new_req();
            let pages = Listing::default();
            self.pending
                .insert(req, Pending::Recheck { index, dir, pages });
            self.stats.dir_requests += 1;
            up.send(&RemoteMsg::GetDir(GetDir {
                req,
                dir: self.nodes[&dir].r,
                cached: None,
                wanted: None,
                afresh: None,
            }));
        }
    }

    fn recheck_page(&mut self, up: &dyn Upstream, req: u64, d: &acola_proto::Dir<'_>) {
        self.stats.dir_pages += 1;
        let Some(Pending::Recheck { index, dir, pages }) = self.pending.get_mut(&req) else {
            return;
        };
        let (index, dir) = (*index, *dir);
        pages.pages.insert(d.page);
        if d.last {
            pages.last = Some(d.page);
        }
        let complete = pages.is_complete();
        for e in &d.entries {
            let Some(file) = self.child(dir, e.name) else {
                continue;
            };
            let (n, a) = (&self.nodes[&file], &e.attr);
            if (n.r, n.kind, n.size, n.mtime, n.ctime) == (e.node, a.kind, a.size, a.mtime, a.ctime)
                && let Some(r) = self.rechecks.get_mut(&index)
            {
                r.same.insert(file);
            }
        }
        if complete {
            self.pending.remove(&req);
            self.rechecked(up, index);
        }
    }

    /// One of `index`'s listings has arrived again, or failed.
    fn rechecked(&mut self, up: &dyn Upstream, index: Ino) {
        let Some(r) = self.rechecks.get_mut(&index) else {
            return;
        };
        r.left -= 1;
        if r.left == 0
            && let Some(r) = self.rechecks.remove(&index)
        {
            (r.then)(self, up, r.same);
        }
    }

    /// The build reads `matched` for the index `ino` at `version`, or the client's bytes.
    fn index_matched(
        &mut self,
        up: &dyn Upstream,
        ino: Ino,
        version: u64,
        matched: Option<Vec<u8>>,
    ) {
        self.nodes.get_mut(&ino).unwrap().index = Some(Box::new(GitIndex { version, matched }));
        self.index_done(up, ino, Ok(()));
    }

    fn index_done(&mut self, up: &dyn Upstream, ino: Ino, r: Result<(), Errno>) {
        for wait in self.index_wait.remove(&ino).unwrap_or_default() {
            wait(self, up, r);
        }
    }

    /// `ino` for a git index's entry, unless the build wrote it or it is no file of the client's.
    fn shown(&self, ino: Ino) -> Option<Shown> {
        let n = &self.nodes[&ino];
        let theirs = matches!(n.kind, Kind::File | Kind::Symlink)
            && State::follows_local(&self.copies, ino, n)
            && NodeRef::local(n.r.0).is_some();
        theirs.then_some(Shown {
            client_ino: n.r.0,
            ino,
            size: n.size,
            mtime: n.mtime,
            ctime: n.ctime,
        })
    }

    /// The directory `rel` below `top`, its listing whole; else the directory whose listing is
    /// needed first, if there is one.
    fn listed_dir(&self, top: Ino, rel: &[u8]) -> Result<Ino, Option<Ino>> {
        use crate::overlay::Base;
        let found = match rel {
            b"" => Ok(top),
            _ => self.walk(top, rel),
        };
        let needed = match found {
            Ok(dir) if self.complete(dir) => return Ok(dir),
            Ok(dir) | Err((dir, Base::Unknown)) => dir,
            Err(_) => return Err(None),
        };
        Err((self.nodes[&needed].kind == Kind::Dir).then_some(needed))
    }

    /// Sequential reads grow the window ahead of the reader (D1); others reset it.
    fn readahead(&mut self, up: &dyn Upstream, ino: Ino, c0: u64, c1: u64) {
        let n = self.nodes.get_mut(&ino).unwrap();
        let chunks = n.size.div_ceil(CHUNK);
        if chunks <= 1 {
            return;
        }
        if c0 == n.ra_next || c0 + 1 == n.ra_next {
            if c1 >= n.ra_next {
                n.ra_window = (n.ra_window * 2).min(MAX_WINDOW);
            }
        } else {
            n.ra_window = 1;
        }
        n.ra_next = c1 + 1;
        let (version, window) = (n.version, n.ra_window);
        let ahead: Vec<u64> = (c1 + 1..(c1 + 1 + window).min(chunks))
            .filter(|&c| {
                !self.store.contains((ino, c), version) && !self.inflight.contains_key(&(ino, c))
            })
            .collect();
        if !ahead.is_empty() {
            self.request_chunks(up, ino, &ahead);
        }
    }

    /// One READ per run of consecutive chunks not in flight.
    fn request_chunks(&mut self, up: &dyn Upstream, ino: Ino, chunks: &[u64]) {
        let n = &self.nodes[&ino];
        let (r, version, size) = (n.r, n.version, n.size);
        let mut want: Vec<u64> = chunks
            .iter()
            .copied()
            .filter(|c| !self.inflight.contains_key(&(ino, *c)))
            .collect();
        want.sort_unstable();
        let mut i = 0;
        while i < want.len() {
            let mut j = i + 1;
            while j < want.len() && want[j] == want[j - 1] + 1 {
                j += 1;
            }
            let (first, count) = (want[i], (j - i) as u64);
            let req = self.new_req();
            for c in first..first + count {
                self.inflight.insert((ino, c), None);
            }
            let whole = size <= CHUNK;
            self.pending.insert(
                req,
                Pending::Chunks(Chunks {
                    ino,
                    first,
                    count,
                    whole,
                    arrived: 0,
                    end: None,
                    parts: HashMap::new(),
                    dropped: HashSet::new(),
                }),
            );
            self.stats.read_requests += 1;
            up.send(&RemoteMsg::Read(Read {
                req,
                node: r,
                version,
                offset: first * CHUNK,
                length: count * CHUNK,
                whole,
            }));
            i = j;
        }
    }

    /// A write the kernel sends with handle 0, having opened the file itself (N2): the file is
    /// made writable first, and journaled [`UPLOAD_DELAY`] after its last write without a
    /// handle (N3). An append at another offset than the staged file's end found the kernel's
    /// size stale: its bytes go to the end, and the kernel drops the file's attributes and
    /// pages once the reply is out (N5).
    fn write_ino(
        &mut self,
        up: &dyn Upstream,
        ino: Ino,
        offset: u64,
        append: bool,
        data: &[u8],
        done: Then<u32>,
    ) {
        if self.read_only {
            return done(self, Err(libc::EROFS));
        }
        match self.node(ino) {
            Ok(n) if n.kind == Kind::File => {}
            Ok(_) => return done(self, Err(libc::EBADF)),
            Err(e) => return done(self, Err(e)),
        }
        let file = match self.writable(up, ino, None) {
            Ok(Writable::Ready(file)) => file,
            Ok(Writable::Wait) => {
                let data = data.to_vec();
                return self.after_copy(
                    ino,
                    Box::new(move |s, up| s.write_ino(up, ino, offset, append, &data, done)),
                );
            }
            Err(e) => return done(self, Err(e)),
        };
        let end = self.nodes[&ino].size;
        let stale = append && offset != end;
        let at = if stale { end } else { offset };
        if let Err(e) = file.write_all_at(data, at) {
            return done(self, Err(io_errno(e)));
        }
        self.wrote(ino, at, data.len());
        let st = self.nodes.get_mut(&ino).unwrap().staged.as_mut().unwrap();
        st.idle(Instant::now());
        done(self, Ok(data.len() as u32));
        if stale {
            self.invalidate(ino, false);
        }
    }

    /// `data_len` bytes went into `ino`'s staged file at `at`.
    fn wrote(&mut self, ino: Ino, at: u64, data_len: usize) {
        self.mark_dirty(ino);
        let n = self.nodes.get_mut(&ino).unwrap();
        let t = now_ns();
        n.size = n.size.max(at + data_len as u64);
        (n.mtime, n.ctime) = (t, t);
    }

    /// Writes `data` at `offset`, or at the end of the staged file for an `append` through a
    /// handle in [`State::appends`].
    fn write(&mut self, fh: u64, offset: u64, append: bool, data: &[u8]) -> Result<u32, Errno> {
        let &(ino, write) = self.handles.get(&fh).ok_or(libc::EBADF)?;
        if !write {
            return Err(libc::EBADF);
        }
        // Frozen by a CLOSE_WRITE while this handle stayed open: written to a copy.
        let file = self.thaw(ino, false)?;
        let at = if append && self.appends.contains(&fh) {
            self.nodes[&ino].size
        } else {
            offset
        };
        file.write_all_at(data, at).map_err(io_errno)?;
        self.wrote(ino, at, data.len());
        Ok(data.len() as u32)
    }

    /// Checks that the build may change `parent`, and that `name` is a valid new name there.
    fn changeable(&self, parent: Ino, name: &[u8]) -> Result<(), Errno> {
        check_name(name)?;
        if self.read_only {
            return Err(libc::EROFS);
        }
        if self.node(parent)?.r.is_mount_point() {
            return Err(libc::EROFS);
        }
        Ok(())
    }

    fn remote_id(&mut self) -> NodeRef {
        let r = NodeRef::remote(self.next_remote);
        self.next_remote += 1;
        r
    }

    fn journal<'a>(&mut self, up: &dyn Upstream, msg: impl FnOnce(u64) -> RemoteMsg<'a>) {
        self.seq += 1;
        self.stats.journal_ops += 1;
        up.send(&msg(self.seq));
    }

    fn put_whole(
        &mut self,
        up: &dyn Upstream,
        parent: Ino,
        name: Box<[u8]>,
        blob: Arc<Blob>,
        stamp: Stamp,
        done: Then<()>,
    ) {
        if let Err(e) = self.changeable(parent, &name) {
            return done(self, Err(e));
        }
        let wanted = name.clone();
        self.with_listing(up, parent, Some(&wanted), done, move |s, up| {
            let mut carrier = Carrier::default();
            let ino = match s.child(parent, &name) {
                Some(ino) if s.node(ino)?.kind != Kind::File => return Err(libc::EISDIR),
                Some(ino) if s.copies.contains_key(&ino) => return Err(libc::EBUSY),
                Some(ino) => {
                    s.stage(ino, blob);
                    s.mark_dirty(ino);
                    ino
                }
                None => {
                    let ino = s.new_file(up, parent, name, stamp.mode, blob);
                    carrier.create = Some(s.seq);
                    ino
                }
            };
            let n = s.nodes.get_mut(&ino).unwrap();
            n.size = stamp.size;
            // Its delay is over: streaming waited.
            n.staged.as_mut().unwrap().closed = Instant::now().checked_sub(UPLOAD_DELAY);
            let set = SetAttrs {
                mode: (n.mode != stamp.mode).then_some(stamp.mode),
                mtime: Some(stamp.mtime),
                ..SetAttrs::default()
            };
            s.setattr(up, ino, set, Box::new(|_, _| {}));
            (s.streaming.results).insert(ino, Answer::Waiting(carrier));
            Ok(())
        });
    }

    /// What APPLIED says of streamed results: a file placed reports its content, a failure the
    /// operation; one passed without either was skipped, as an object it needs had failed. Older
    /// clients may send the report of a file placed after one that passes it.
    fn streamed_applied(&mut self, a: &acola_proto::Applied<'_>) {
        let results = &mut self.streaming.results;
        if results.is_empty() {
            return;
        }
        let failed: HashSet<u64> = a.errors.iter().map(|e| e.seq).collect();
        let placed: HashSet<u64> = a.outputs.iter().map(|o| o.content).collect();
        results.retain(|_, r| {
            let (Answer::Waiting(c) | Answer::Refused(c)) = *r;
            if c.close
                .is_some_and(|(_, content)| placed.contains(&content))
            {
                return false;
            }
            if c.create.is_some_and(|seq| failed.contains(&seq))
                || (c.close).is_some_and(|(seq, _)| failed.contains(&seq) || a.seq >= seq)
            {
                *r = Answer::Refused(c);
            }
            true
        });
    }

    /// Adds a new object named `name` in `parent`.
    fn add_child(&mut self, parent: Ino, name: Box<[u8]>, node: Node) -> Ino {
        let ino = self.new_ino();
        let r = node.r;
        let veiled = self.streaming.veil;
        self.nodes.insert(ino, Node { veiled, ..node });
        self.by_ref.insert(r, ino);
        self.link_name(ino, parent, name);
        ino
    }

    fn link_name(&mut self, ino: Ino, parent: Ino, name: Box<[u8]>) {
        let n = self.nodes.get_mut(&ino).unwrap();
        n.names.push((parent, name.clone()));
        n.nlink += 1;
        n.ctime = now_ns();
        if n.kind == Kind::Dir {
            self.add_links(parent, 1);
        }
        let l = self
            .nodes
            .get_mut(&parent)
            .unwrap()
            .listing
            .as_mut()
            .unwrap();
        l.entries.insert(name, ino);
        self.touch(parent);
    }

    /// Takes `name` out of `parent`; the object goes when its last name does.
    fn unlink_name(&mut self, parent: Ino, name: &[u8]) -> Option<Ino> {
        let l = self.nodes.get_mut(&parent)?.listing.as_mut()?;
        let ino = l.entries.remove(name)?;
        self.touch(parent);
        let n = self.nodes.get_mut(&ino).unwrap();
        n.names.retain(|(p, nm)| !(*p == parent && **nm == *name));
        n.ctime = now_ns();
        let gone = n.names.is_empty();
        if n.kind == Kind::Dir {
            n.nlink = 0;
            self.add_links(parent, -1);
        } else {
            self.add_links(ino, -1);
        }
        if gone {
            self.forget(ino);
        }
        Some(ino)
    }

    fn add_links(&mut self, ino: Ino, by: i32) {
        let n = &mut self.nodes.get_mut(&ino).unwrap().nlink;
        *n = n.saturating_add_signed(by);
    }

    /// An object without names: its uploads go, and its staged content unless the kernel still
    /// holds it open.
    fn forget(&mut self, ino: Ino) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.drop_if_unused();
        }
        let before = self.uploads.len();
        self.uploads.retain(|u| u.object != ino);
        self.stats.upload_cancelled += (before - self.uploads.len()) as u64;
    }

    fn touch(&mut self, dir: Ino) {
        let t = now_ns();
        if let Some(n) = self.nodes.get_mut(&dir) {
            (n.mtime, n.ctime) = (t, t);
        }
    }

    fn create(
        &mut self,
        up: &dyn Upstream,
        parent: Ino,
        name: Box<[u8]>,
        mode: u32,
        done: Then<(Attr, u64)>,
    ) {
        if let Err(e) = self.changeable(parent, &name) {
            return done(self, Err(e));
        }
        let wanted = name.clone();
        self.with_listing(up, parent, Some(&wanted), done, move |s, up| {
            if s.child(parent, &name).is_some() {
                return Err(libc::EEXIST);
            }
            let (blob, _) = s.staging_file()?;
            let ino = s.new_file(up, parent, name, mode, blob);
            let no_open = s.no_open;
            let st = s.nodes.get_mut(&ino).unwrap().staged.as_mut().unwrap();
            // Where the kernel opens files itself it sends no RELEASE for CREATE's handle
            // either: the file is written with handle 0, as one it opened (N2).
            if no_open {
                st.idle(Instant::now());
            } else {
                st.writers = 1;
            }
            let fh = if no_open { 0 } else { s.handle(ino, true) };
            Ok((s.attr(ino)?, fh))
        });
    }

    /// Makes the file `name` in `parent` with the staged content `blob`.
    fn new_file(
        &mut self,
        up: &dyn Upstream,
        parent: Ino,
        name: Box<[u8]>,
        mode: u32,
        blob: Arc<Blob>,
    ) -> Ino {
        let r = self.remote_id();
        let mode = mode & 0o7777;
        let node = State::new_node(r, Kind::File, mode);
        let ino = self.add_child(parent, name.clone(), node);
        self.stage(ino, blob);
        // Journaled even if never written: the kernel sends no WRITE for an empty file.
        self.mark_dirty(ino);
        let parent = self.nodes[&parent].r;
        self.journal(up, |seq| {
            RemoteMsg::Create(NewNode {
                seq,
                parent,
                name: &name,
                object: r,
                mode,
            })
        });
        ino
    }

    fn mkdir(
        &mut self,
        up: &dyn Upstream,
        parent: Ino,
        name: Box<[u8]>,
        mode: u32,
        done: Then<Attr>,
    ) {
        if let Err(e) = self.changeable(parent, &name) {
            return done(self, Err(e));
        }
        let wanted = name.clone();
        self.with_listing(up, parent, Some(&wanted), done, move |s, up| {
            if s.child(parent, &name).is_some() {
                return Err(libc::EEXIST);
            }
            let r = s.remote_id();
            let mut node = State::new_node(r, Kind::Dir, mode & 0o7777);
            node.listing = Some(Listing::complete());
            let ino = s.add_child(parent, name.clone(), node);
            let pr = s.nodes[&parent].r;
            s.journal(up, |seq| {
                RemoteMsg::Mkdir(NewNode {
                    seq,
                    parent: pr,
                    name: &name,
                    object: r,
                    mode: mode & 0o7777,
                })
            });
            s.attr(ino)
        });
    }

    fn symlink(
        &mut self,
        up: &dyn Upstream,
        parent: Ino,
        name: Box<[u8]>,
        target: Box<[u8]>,
        done: Then<Attr>,
    ) {
        if let Err(e) = self.changeable(parent, &name) {
            return done(self, Err(e));
        }
        let wanted = name.clone();
        self.with_listing(up, parent, Some(&wanted), done, move |s, up| {
            if s.child(parent, &name).is_some() {
                return Err(libc::EEXIST);
            }
            let r = s.remote_id();
            let mut node = State::new_node(r, Kind::Symlink, 0o777);
            node.size = target.len() as u64;
            node.target = target.clone();
            let ino = s.add_child(parent, name.clone(), node);
            let pr = s.nodes[&parent].r;
            s.journal(up, |seq| {
                RemoteMsg::Symlink(NewSymlink {
                    seq,
                    parent: pr,
                    name: &name,
                    object: r,
                    target: &target,
                })
            });
            s.attr(ino)
        });
    }

    fn link(
        &mut self,
        up: &dyn Upstream,
        ino: Ino,
        parent: Ino,
        name: Box<[u8]>,
        done: Then<Attr>,
    ) {
        if let Err(e) = self.changeable(parent, &name) {
            return done(self, Err(e));
        }
        let wanted = name.clone();
        self.with_listing(up, parent, Some(&wanted), done, move |s, up| {
            let kind = s.node(ino)?.kind;
            if kind == Kind::Dir {
                return Err(libc::EPERM);
            }
            if s.child(parent, &name).is_some() {
                return Err(libc::EEXIST);
            }
            s.link_name(ino, parent, name.clone());
            let (pr, r) = (s.nodes[&parent].r, s.nodes[&ino].r);
            s.journal(up, |seq| {
                RemoteMsg::Link(NewLink {
                    seq,
                    parent: pr,
                    name: &name,
                    object: r,
                })
            });
            s.attr(ino)
        });
    }

    fn unlink(
        &mut self,
        up: &dyn Upstream,
        parent: Ino,
        name: Box<[u8]>,
        dir: bool,
        done: Then<()>,
    ) {
        if let Err(e) = self.changeable(parent, &name) {
            return done(self, Err(e));
        }
        // The parent's listing, and a directory's own, to know it is empty.
        let child = self.child(parent, &name);
        for d in [Some(parent), child.filter(|_| dir)].into_iter().flatten() {
            if let Err(e) = self.listable(d) {
                return done(self, Err(e));
            }
            if !self.complete(d) {
                let wanted = (d == parent).then(|| name.clone());
                return self.wait_listing(up, d, wanted.as_deref(), move |s, up| {
                    s.unlink(up, parent, name, dir, done)
                });
            }
        }
        let r = (|| {
            let child = self.child(parent, &name).ok_or(libc::ENOENT)?;
            match (self.nodes[&child].kind == Kind::Dir, dir) {
                (true, false) => return Err(libc::EISDIR),
                (false, true) => return Err(libc::ENOTDIR),
                _ => {}
            }
            if dir && !self.listing_empty(child) {
                return Err(libc::ENOTEMPTY);
            }
            self.unlink_name(parent, &name);
            let pr = self.nodes[&parent].r;
            self.journal(up, |seq| {
                let m = Remove {
                    seq,
                    parent: pr,
                    name: &name,
                };
                if dir {
                    RemoteMsg::Rmdir(m)
                } else {
                    RemoteMsg::Unlink(m)
                }
            });
            Ok(())
        })();
        done(self, r)
    }

    fn listing_empty(&self, ino: Ino) -> bool {
        self.nodes[&ino]
            .listing
            .as_ref()
            .is_some_and(|l| l.entries.is_empty())
    }

    /// A directory whose listing can be fetched: not a file, no error pending.
    fn listable(&self, ino: Ino) -> Result<(), Errno> {
        let n = self.node(ino)?;
        if n.kind != Kind::Dir {
            return Err(libc::ENOTDIR);
        }
        n.dir_error.map_or(Ok(()), Err)
    }

    fn complete(&self, ino: Ino) -> bool {
        self.nodes[&ino]
            .listing
            .as_ref()
            .is_some_and(Listing::is_complete)
    }

    /// Asks for directory `ino`'s listing and runs `retry` once it has arrived (or failed).
    fn wait_listing(
        &mut self,
        up: &dyn Upstream,
        ino: Ino,
        wanted: Option<&[u8]>,
        retry: impl FnOnce(&mut State, &dyn Upstream) + Send + 'static,
    ) {
        self.stats.dir_misses += 1;
        self.fetch_dir(up, ino, wanted);
        self.dir_wait.entry(ino).or_default().push(Box::new(retry));
    }

    /// Asks for the listings of `dirs`, at least one, and runs `f` once every one has arrived or
    /// failed, with those that failed.
    fn wait_listings(
        &mut self,
        up: &dyn Upstream,
        dirs: BTreeSet<Ino>,
        f: impl FnOnce(&mut State, &dyn Upstream, HashSet<Ino>) + Send + 'static,
    ) {
        let left = Arc::new(Mutex::new((HashSet::new(), f)));
        for dir in dirs {
            let left = left.clone();
            self.wait_listing(up, dir, None, move |s, up| {
                // Known only now: the error clears after the waiters.
                if s.listable(dir).is_err() {
                    left.lock().unwrap_or_else(|e| e.into_inner()).0.insert(dir);
                }
                if let Some(m) = Arc::into_inner(left) {
                    let (failed, f) = m.into_inner().unwrap_or_else(|e| e.into_inner());
                    f(s, up, failed);
                }
            });
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the FUSE rename arguments, the upstream and the continuation"
    )]
    fn rename(
        &mut self,
        up: &dyn Upstream,
        parent: Ino,
        name: Box<[u8]>,
        new_parent: Ino,
        new_name: Box<[u8]>,
        flags: u32,
        done: Then<()>,
    ) {
        if let Err(e) = self
            .changeable(parent, &name)
            .and(self.changeable(new_parent, &new_name))
        {
            return done(self, Err(e));
        }
        if flags & !acola_proto::rename_flags::NOREPLACE != 0 {
            return done(self, Err(libc::EINVAL));
        }
        // Both listings, and that of a directory being replaced, to know it is empty.
        let target = self
            .child(new_parent, &new_name)
            .filter(|t| self.nodes[t].kind == Kind::Dir);
        for d in [Some(parent), Some(new_parent), target]
            .into_iter()
            .flatten()
        {
            if let Err(e) = self.listable(d) {
                return done(self, Err(e));
            }
            if !self.complete(d) {
                let wanted = if d == parent {
                    Some(name.clone())
                } else if d == new_parent {
                    Some(new_name.clone())
                } else {
                    None
                };
                return self.wait_listing(up, d, wanted.as_deref(), move |s, up| {
                    s.rename(up, parent, name, new_parent, new_name, flags, done)
                });
            }
        }
        let r = self.rename_now(up, parent, &name, new_parent, &new_name, flags);
        done(self, r)
    }

    fn rename_now(
        &mut self,
        up: &dyn Upstream,
        parent: Ino,
        name: &[u8],
        new_parent: Ino,
        new_name: &[u8],
        flags: u32,
    ) -> Result<(), Errno> {
        let src = self.child(parent, name).ok_or(libc::ENOENT)?;
        let src_dir = self.nodes[&src].kind == Kind::Dir;
        if src_dir && self.is_ancestor(src, new_parent) {
            return Err(libc::EINVAL);
        }
        if let Some(dst) = self.child(new_parent, new_name) {
            if dst == src {
                return Ok(());
            }
            if flags & acola_proto::rename_flags::NOREPLACE != 0 {
                return Err(libc::EEXIST);
            }
            match (src_dir, self.nodes[&dst].kind == Kind::Dir) {
                (true, false) => return Err(libc::ENOTDIR),
                (false, true) => return Err(libc::EISDIR),
                (true, true) if !self.listing_empty(dst) => return Err(libc::ENOTEMPTY),
                _ => {}
            }
            self.unlink_name(new_parent, new_name);
        }
        let l = self
            .nodes
            .get_mut(&parent)
            .unwrap()
            .listing
            .as_mut()
            .unwrap();
        l.entries.remove(name);
        self.touch(parent);
        let n = self.nodes.get_mut(&src).unwrap();
        for (p, nm) in n.names.iter_mut() {
            if *p == parent && **nm == *name {
                (*p, *nm) = (new_parent, new_name.into());
            }
        }
        n.ctime = now_ns();
        if src_dir && parent != new_parent {
            self.add_links(parent, -1);
            self.add_links(new_parent, 1);
        }
        let l = self
            .nodes
            .get_mut(&new_parent)
            .unwrap()
            .listing
            .as_mut()
            .unwrap();
        l.entries.insert(new_name.into(), src);
        self.touch(new_parent);
        let (pr, npr) = (self.nodes[&parent].r, self.nodes[&new_parent].r);
        self.journal(up, |seq| {
            RemoteMsg::Rename(Rename {
                seq,
                parent: pr,
                name,
                new_parent: npr,
                new_name,
                flags,
            })
        });
        Ok(())
    }

    fn is_ancestor(&self, a: Ino, mut b: Ino) -> bool {
        loop {
            if a == b {
                return true;
            }
            match self.nodes[&b].names.first() {
                Some(&(p, _)) if b != ROOT => b = p,
                _ => return false,
            }
        }
    }

    fn setattr(&mut self, up: &dyn Upstream, ino: Ino, set: SetAttrs, done: Then<Attr>) {
        let kind = match self.node(ino) {
            Ok(n) => n.kind,
            Err(e) => return done(self, Err(e)),
        };
        let changes =
            set.mode.is_some() || set.size.is_some() || set.atime.is_some() || set.mtime.is_some();
        if self.read_only && changes {
            return done(self, Err(libc::EROFS));
        }
        if let Some(size) = set.size {
            if kind != Kind::File {
                return done(self, Err(libc::EISDIR));
            }
            match self.writable(up, ino, Some(size)) {
                Err(e) => return done(self, Err(e)),
                Ok(Writable::Wait) => {
                    return self
                        .after_copy(ino, Box::new(move |s, up| s.setattr(up, ino, set, done)));
                }
                Ok(Writable::Ready(file)) => {
                    if let Err(e) = file.set_len(size) {
                        return done(self, Err(io_errno(e)));
                    }
                    self.mark_dirty(ino);
                    let n = self.nodes.get_mut(&ino).unwrap();
                    // The kernel takes the size of a truncation's reply.
                    (n.size, n.diverged) = (size, false);
                    n.staged.as_mut().unwrap().idle(Instant::now());
                }
            }
        }
        let n = self.nodes.get_mut(&ino).unwrap();
        let t = now_ns();
        if let Some(m) = set.mode {
            n.mode = m & 0o7777;
        }
        if let Some(a) = set.atime {
            n.atime = Some(a);
        }
        if let Some(m) = set.mtime {
            n.mtime = m;
        } else if set.size.is_some() {
            // ftruncate or open(O_TRUNC): the kernel leaves the time to the file system.
            n.mtime = t;
        }
        if changes {
            n.ctime = t;
        }
        // A file whose CLOSE_WRITE is still to come gets its mtime with it.
        let later = n.staged.as_ref().is_some_and(|st| st.dirty);
        let (mode, mtime) = (set.mode.map(|m| m & 0o7777), set.mtime.filter(|_| !later));
        if mode.is_some() || mtime.is_some() {
            let r = n.r;
            n.own.push((n.mode, n.mtime));
            self.journal(up, |seq| {
                RemoteMsg::SetAttr(SetAttr {
                    seq,
                    object: r,
                    mode,
                    size: None,
                    atime: mtime.and(set.atime),
                    mtime,
                })
            });
        }
        let a = self.attr(ino);
        done(self, a)
    }

    fn path_of(&self, node: NodeRef) -> Option<Vec<Box<[u8]>>> {
        self.names_of(*self.by_ref.get(&node)?)
    }

    /// The names from the root down to `ino`, each node by its first name.
    fn names_of(&self, mut ino: Ino) -> Option<Vec<Box<[u8]>>> {
        let mut path = Vec::new();
        while ino != ROOT {
            let (p, name) = self.nodes.get(&ino)?.names.first()?;
            path.push(name.clone());
            ino = *p;
        }
        path.reverse();
        Some(path)
    }

    fn take_due(&mut self, now: Instant, all: bool) -> Vec<Due> {
        #[cfg(test)]
        self.check_dirty();
        let nodes = &self.nodes;
        let mut inos = Vec::new();
        // In inode order. Kept: dirty files not due yet, and open ones without names, until
        // their last close drops the content.
        self.dirty.retain(|ino| {
            let Some(n) = nodes.get(ino) else {
                return false;
            };
            let Some(st) = n.staged.as_ref().filter(|st| st.dirty) else {
                return false;
            };
            let due = !n.names.is_empty()
                && (all
                    || st.writers == 0
                        && st
                            .closed
                            .is_some_and(|c| now.duration_since(c) >= UPLOAD_DELAY));
            if due {
                inos.push(*ino);
            }
            !due
        });
        let mut due = Vec::new();
        for ino in inos {
            let content = self.next_content;
            self.next_content += 1;
            let n = self.nodes.get_mut(&ino).unwrap();
            let st = n.staged.as_mut().unwrap();
            (st.dirty, st.frozen) = (false, true);
            due.push(Due {
                ino,
                content,
                blob: st.blob.clone(),
                size: n.size,
                mtime: n.mtime,
            });
        }
        self.journaling += due.len();
        due
    }

    /// Every inode with dirty staged content is in the dirty set.
    #[cfg(test)]
    fn check_dirty(&self) {
        for (ino, n) in &self.nodes {
            if n.staged.as_ref().is_some_and(|st| st.dirty) {
                assert!(
                    self.dirty.contains(ino),
                    "inode {ino} is dirty outside the set"
                );
            }
        }
    }

    fn close_write(&mut self, up: &dyn Upstream, due: Due, hash: Option<[u8; 32]>) {
        self.journaling -= 1;
        // Removed meanwhile: nothing to send.
        let Some(n) = self.nodes.get(&due.ino).filter(|n| !n.names.is_empty()) else {
            return;
        };
        let (r, mtime) = (n.r, due.mtime);
        let could = hash.is_some() && self.delta;
        let delta = could && up.link_rate() < DELTA_MAX_RATE;
        self.stats.delta_fast_link += (could && !delta) as u64;
        // An earlier content of the same file is replaced by this one.
        let before = self.uploads.len();
        self.uploads.retain(|u| u.object != due.ino);
        self.stats.upload_cancelled += (before - self.uploads.len()) as u64;
        self.journal(up, |seq| {
            RemoteMsg::CloseWrite(CloseWrite {
                seq,
                object: r,
                content: due.content,
                size: due.size,
                hash,
                delta: delta.then_some(true),
            })
        });
        if let Some(Answer::Waiting(c)) = self.streaming.results.get_mut(&due.ino) {
            c.close = Some((self.seq, due.content));
        }
        self.journal(up, |seq| {
            RemoteMsg::SetAttr(SetAttr {
                seq,
                object: r,
                mode: None,
                size: None,
                atime: None,
                mtime: Some(mtime),
            })
        });
        if due.size > 0 {
            self.stats.uploads += 1;
            self.uploads.push_back(Upload {
                content: due.content,
                object: due.ino,
                blob: due.blob,
                size: due.size,
                sent: 0,
                phase: if hash.is_some() {
                    Phase::Asked
                } else {
                    Phase::Whole
                },
            });
        }
    }

    fn next_piece(&mut self) -> Option<(u64, Arc<Blob>, u64, usize)> {
        let u = self.uploads.iter().find(|u| u.phase == Phase::Whole)?;
        let len = (u.size - u.sent).min(UPLOAD_PIECE as u64) as usize;
        Some((u.content, u.blob.clone(), u.sent, len))
    }

    /// Whether the delta of `content` is still being scanned and wanted.
    pub(crate) fn scanning(&self, content: u64) -> bool {
        (self.uploads.iter()).any(|u| u.content == content && u.phase == Phase::Scanning)
    }

    /// The scan of `job` ended: its upload waits for DELTA_END, or goes whole when the
    /// signature did not fit; a failure drops it, so the client reports the content missing.
    fn delta_done(&mut self, job: &crate::delta::Job, r: io::Result<crate::delta::Outcome>) {
        use crate::delta::Outcome;
        if let Ok(Outcome::Sent(literal)) = r {
            self.stats.delta_files += 1;
            self.stats.delta_bytes += literal;
            self.stats.delta_saved += job.size.saturating_sub(literal);
        }
        // DELTA_END may have come first.
        let Some(i) = (self.uploads.iter())
            .position(|u| u.content == job.content && u.phase == Phase::Scanning)
        else {
            return;
        };
        match r {
            Ok(Outcome::Sent(_)) => self.uploads[i].phase = Phase::Verify,
            Ok(Outcome::BadSignature) => self.uploads[i].phase = Phase::Whole,
            Ok(Outcome::Stopped) => {}
            Err(_) => {
                self.uploads.remove(i);
                self.stats.errors += 1;
            }
        }
    }

    fn piece_sent(&mut self, content: u64, len: usize) {
        self.stats.upload_bytes += len as u64;
        if let Some(i) = self.uploads.iter().position(|u| u.content == content) {
            let u = &mut self.uploads[i];
            u.sent += len as u64;
            if u.sent >= u.size {
                self.uploads.remove(i);
            }
        }
    }
}

pub(crate) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match file.read_at(&mut buf[n..], offset + n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn hash_file(file: &File, size: u64) -> io::Result<[u8; 32]> {
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0; 1 << 20];
    let mut at = 0;
    while at < size {
        let k = read_at(file, &mut buf[..(size - at).min(1 << 20) as usize], at)?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k]);
        at += k as u64;
    }
    Ok(*h.finalize().as_bytes())
}

fn copy_file(from: &File, to: &File, size: u64) -> io::Result<()> {
    let mut buf = vec![0; 1 << 20];
    let mut at = 0;
    while at < size {
        let k = read_at(from, &mut buf[..(size - at).min(1 << 20) as usize], at)?;
        if k == 0 {
            break;
        }
        to.write_all_at(&buf[..k], at)?;
        at += k as u64;
    }
    Ok(())
}
