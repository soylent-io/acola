//! Request executor (design.md D9): a pool of threads answering GETDIR, LOOKUP, GETATTR and READ
//! from the tree, each reply handed to the transport as it completes.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use acola_proto::{
    Attr, AttrReply, Class, Data, Dir, Entry, EntryReply, ErrReply, Kind, LocalMsg, NodeAttr,
    NodeRef, RemoteMsg,
};

use crate::apply::is_temp;
use crate::node::{Opened, Resolved, Tree, mount_shown};
use crate::platform::{self, AsFd, BorrowedFd, FileExt, Stat, err, errno};

/// Entries per DIR page (D1).
pub const PAGE: usize = 4096;
/// Largest DATA body: files up to this size move whole (D1).
pub const CHUNK: usize = acola_proto::CHUNK as usize;
/// Reads or listings retried while the object changes under them.
const ATTEMPTS: usize = 3;
/// DATA pieces a whole READ sends before it waits for room on the link: copies of up to 1 MiB
/// never wait.
const FREE_PIECES: usize = 4;

/// Where replies go: the link, or a fake in tests.
pub trait Transport: Send + Sync {
    fn send(&self, msg: &LocalMsg<'_>) -> io::Result<()>;

    /// Waits until the link has room for more DATA, so a large file is not read faster than it
    /// leaves. An error ends the read without a reply: the session is ending.
    fn wait_room(&self) -> io::Result<()> {
        Ok(())
    }

    /// Waits up to `wait` for room in `class` on the link for another push (C3 for a listing, C4
    /// for contents): true when there is. An error ends the push: the session is ending.
    fn push_room(&self, _class: Class, _wait: Duration) -> io::Result<bool> {
        Ok(true)
    }

    /// How the reply to a READ of `length` bytes goes (separate-flows F5); its pieces then go
    /// through [`Transport::send_reply`].
    fn reply(&self, _length: u64) -> Reply {
        Reply::WHOLE
    }

    /// Sends a piece of a READ's reply as `reply` says.
    fn send_reply(&self, msg: &LocalMsg<'_>, _reply: Reply) -> io::Result<()> {
        self.send(msg)
    }
}

/// How a READ's reply goes: whole in C2, or as bulk (C2L) on the lane it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reply(pub Option<u32>);

impl Reply {
    pub const WHOLE: Reply = Reply(None);
}

/// A request from the remote, owned so it can wait in the pool's queue. READ's version is not
/// kept: the reply carries the version its bytes were read at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    GetDir {
        req: u64,
        dir: NodeRef,
        wanted: Option<Vec<u8>>,
        afresh: bool,
    },
    Lookup {
        req: u64,
        dir: NodeRef,
        name: Vec<u8>,
    },
    GetAttr {
        req: u64,
        node: NodeRef,
    },
    Read {
        req: u64,
        node: NodeRef,
        offset: u64,
        length: u64,
        whole: bool,
    },
}

impl Request {
    /// The request a message carries, if it is one this executor serves.
    pub fn from_msg(msg: &RemoteMsg<'_>) -> Option<Request> {
        Some(match msg {
            RemoteMsg::GetDir(m) => Request::GetDir {
                req: m.req,
                dir: m.dir,
                wanted: m.wanted.map(<[u8]>::to_vec),
                afresh: m.afresh == Some(true),
            },
            RemoteMsg::Lookup(m) => Request::Lookup {
                req: m.req,
                dir: m.dir,
                name: m.name.to_vec(),
            },
            RemoteMsg::GetAttr(m) => Request::GetAttr {
                req: m.req,
                node: m.node,
            },
            RemoteMsg::Read(m) => Request::Read {
                req: m.req,
                node: m.node,
                offset: m.offset,
                length: m.length,
                whole: m.whole,
            },
            _ => return None,
        })
    }

    fn req(&self) -> u64 {
        match *self {
            Request::GetDir { req, .. }
            | Request::Lookup { req, .. }
            | Request::GetAttr { req, .. }
            | Request::Read { req, .. } => req,
        }
    }
}

/// Why a request failed: the tree's error goes back as ERR, the transport's ends the request.
enum Fail {
    Tree(io::Error),
    Link(io::Error),
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Fail {
        Fail::Tree(e)
    }
}

impl From<Fail> for io::Error {
    fn from(f: Fail) -> io::Error {
        match f {
            Fail::Tree(e) | Fail::Link(e) => e,
        }
    }
}

fn send(out: &dyn Transport, msg: LocalMsg<'_>) -> Result<(), Fail> {
    out.send(&msg).map_err(Fail::Link)
}

/// Answers one request. Errors of the tree go back as ERR; the result is the transport's.
pub fn serve(tree: &Tree, out: &dyn Transport, r: &Request) -> io::Result<()> {
    let result = match r {
        Request::GetDir {
            req,
            dir,
            wanted,
            afresh,
        } => get_dir(tree, out, Some(*req), *dir, wanted.as_deref(), *afresh).map(drop),
        Request::Lookup { req, dir, name } => lookup(tree, out, *req, *dir, name),
        Request::GetAttr { req, node } => get_attr(tree, out, *req, *node),
        Request::Read {
            req,
            node,
            offset,
            length,
            whole,
        } => read(tree, out, Some(*req), *node, *offset, *length, *whole).map(drop),
    };
    match result {
        Ok(()) => Ok(()),
        Err(Fail::Tree(e)) => out.send(&LocalMsg::Err(ErrReply {
            req: r.req(),
            errno: platform::linux_errno(&e),
        })),
        Err(Fail::Link(e)) => Err(e),
    }
}

fn attr<'a>(st: &Stat, target: &'a [u8]) -> Attr<'a> {
    Attr {
        kind: st.kind,
        mode: st.mode,
        // Windows gives a symlink no size.
        size: match target {
            [] => st.size,
            t => t.len() as u64,
        },
        mtime: st.mtime,
        ctime: st.ctime,
        nlink: st.nlink,
        birth: st.birth,
        target,
    }
}

/// The root's attributes, for HELLO.
pub fn root_attr(tree: &Tree) -> io::Result<Attr<'static>> {
    Ok(attr(&platform::fstat(tree.root_fd())?, &[]))
}

/// Runs `f` until the object's version and size are the same before and after it; returns the
/// attributes the result belongs to.
fn consistent<T>(
    fd: BorrowedFd,
    mut f: impl FnMut(&Stat) -> io::Result<T>,
) -> io::Result<(Stat, T)> {
    for _ in 0..ATTEMPTS {
        let before = platform::fstat(fd)?;
        let value = f(&before)?;
        let after = platform::fstat(fd)?;
        if (after.version(), after.size) == (before.version(), before.size) {
            return Ok((before, value));
        }
    }
    Err(err(errno::EAGAIN))
}

/// A listed entry: its NodeRef, attributes as shown and symlink target.
struct Listed {
    name: Vec<u8>,
    node: NodeRef,
    stat: Stat,
    target: Vec<u8>,
}

/// Pushes the listings from the root down to `path` below it (D2: RUN's working directory is
/// known to the remote before the build starts), and returns its node.
pub fn push_path(tree: &Tree, out: &dyn Transport, path: &Path) -> io::Result<NodeRef> {
    let mut dir = tree.root();
    for name in path.components() {
        let name = platform::name_bytes(name.as_os_str());
        dir = match get_dir(tree, out, None, dir, Some(&name), false) {
            Ok(Some(node)) => node,
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "{}: not a directory of the tree's file system",
                        path.display()
                    ),
                ));
            }
            Err(f) => return Err(f.into()),
        };
    }
    push_dir(tree, out, dir).map(|()| dir)
}

/// Pushes `dir`'s listing.
pub(crate) fn push_dir(tree: &Tree, out: &dyn Transport, dir: NodeRef) -> io::Result<()> {
    get_dir(tree, out, None, dir, None, false)?;
    Ok(())
}

/// Pushes a file's first chunk (D12, source 6), with eof when that is the whole file; returns
/// the bytes sent. A file that grew past a chunk since its listing sends one piece without eof.
pub(crate) fn push_file(tree: &Tree, out: &dyn Transport, file: NodeRef) -> io::Result<u64> {
    Ok(read(tree, out, None, file, 0, CHUNK as u64, false)?)
}

/// Sends `dir`'s listing, as the answer to `req` or as a push; returns the node of `wanted`.
/// `afresh`: as [`Tree::learn_all`].
fn get_dir(
    tree: &Tree,
    out: &dyn Transport,
    req: Option<u64>,
    dir: NodeRef,
    wanted: Option<&[u8]>,
    afresh: bool,
) -> Result<Option<NodeRef>, Fail> {
    let fd = match tree.open_dir(dir)? {
        Opened::Dir(fd, _) => fd,
        Opened::MountPoint(st) => {
            let msg = Dir {
                req,
                dir,
                version: st.version(),
                page: 0,
                last: true,
                entries: Vec::new(),
            };
            return send(out, LocalMsg::Dir(msg)).map(|()| None);
        }
    };
    let (st, mut raw) = consistent(fd.as_fd(), |st| platform::list(fd.as_fd(), st.mount))?;
    raw.retain(|e| !is_temp(&e.name));
    let nodes = tree.learn_all(dir, &raw, afresh)?;
    tree.mark_executable(dir, raw.iter_mut().map(|e| (&e.name[..], &mut e.stat)));
    let entries: Vec<Listed> = raw
        .into_iter()
        .zip(nodes)
        .map(|(e, node)| {
            // A symlink that changes under the listing shows without a target, as the next one will.
            let target = platform::target_of(fd.as_fd(), &e.name, e.stat.kind).unwrap_or_default();
            let stat = if e.mount_point {
                mount_shown(e.stat)
            } else {
                e.stat
            };
            Listed {
                name: e.name,
                node,
                stat,
                target,
            }
        })
        .collect();
    let mut pages: Vec<&[Listed]> = entries.chunks(PAGE).collect();
    if pages.is_empty() {
        pages.push(&[]);
    }
    // The page holding the wanted name goes first (D1); entries are sorted by name.
    let found = wanted.map(|w| entries.binary_search_by(|e| e.name.as_slice().cmp(w)));
    let first = found.map_or(0, |(Ok(i) | Err(i))| (i / PAGE).min(pages.len() - 1));
    for page in std::iter::once(first).chain((0..pages.len()).filter(|&p| p != first)) {
        let msg = Dir {
            req,
            dir,
            version: st.version(),
            page: page as u32,
            last: page == pages.len() - 1,
            entries: pages[page]
                .iter()
                .map(|e| Entry {
                    name: &e.name,
                    node: e.node,
                    attr: attr(&e.stat, &e.target),
                })
                .collect(),
        };
        send(out, LocalMsg::Dir(msg))?;
    }
    Ok(match found {
        Some(Ok(i)) if entries[i].stat.kind == Kind::Dir => Some(entries[i].node),
        _ => None,
    })
}

fn lookup(
    tree: &Tree,
    out: &dyn Transport,
    req: u64,
    dir: NodeRef,
    name: &[u8],
) -> Result<(), Fail> {
    if !platform::valid_name(name) {
        return Err(err(errno::EINVAL).into());
    }
    let found = match tree.open_dir(dir)? {
        Opened::MountPoint(_) => None,
        Opened::Dir(..) if is_temp(name) => None,
        Opened::Dir(fd, st) => match platform::entry_at(fd.as_fd(), name, st.mount)? {
            None => None,
            Some(e) => {
                let node = tree.learn_shown(dir, &e)?;
                let target = platform::target_of(fd.as_fd(), name, e.stat.kind)?;
                let mut stat = if e.mount_point {
                    mount_shown(e.stat)
                } else {
                    e.stat
                };
                tree.mark_executable(dir, [(name, &mut stat)]);
                Some((node, stat, target))
            }
        },
    };
    let found = found.as_ref().map(|(node, stat, target)| NodeAttr {
        node: *node,
        attr: attr(stat, target),
    });
    send(
        out,
        LocalMsg::Entry(EntryReply {
            req,
            dir,
            name,
            found,
        }),
    )
}

fn get_attr(tree: &Tree, out: &dyn Transport, req: u64, node: NodeRef) -> Result<(), Fail> {
    let (stat, target) = match tree.resolve(node)? {
        Resolved::Root(st) | Resolved::MountPoint(st) => (st, Vec::new()),
        Resolved::Object(mut l) => {
            let target = platform::target_of(l.dir.as_fd(), &l.name, l.stat.kind)?;
            tree.shown(node, &l.stat);
            tree.mark_executable(l.parent, [(&*l.name, &mut l.stat)]);
            (l.stat, target)
        }
    };
    send(
        out,
        LocalMsg::Attr(AttrReply {
            req,
            node,
            attr: attr(&stat, &target),
        }),
    )
}

/// The file `node` open for reading, and its attributes as it was found.
fn open_file(tree: &Tree, node: NodeRef) -> Result<(File, Stat), Fail> {
    let l = match tree.resolve(node)? {
        Resolved::Object(l) => l,
        Resolved::Root(_) | Resolved::MountPoint(_) => return Err(err(errno::EISDIR).into()),
    };
    match l.stat.kind {
        Kind::File => {}
        Kind::Dir => return Err(err(errno::EISDIR).into()),
        _ => return Err(err(errno::EINVAL).into()),
    }
    Ok((platform::open_read_at(l.dir.as_fd(), &l.name)?, l.stat))
}

/// Sends the file's bytes in `[offset, offset + length)`, or all of them with `whole`, as DATA
/// pieces of at most [`CHUNK`] bytes, answering `req` or pushed without it, each read and sent in
/// turn at the version it was read at; returns the end of the last piece. A range past the end
/// gets one empty piece with eof.
///
/// A whole READ is one version of the file: when the file gets a new version after its first
/// piece, it starts again from offset 0 at the new version, at most [`ATTEMPTS`] times, then
/// fails with EAGAIN; the remote keeps the pieces from the last offset 0 (D13). A new size at
/// the same version fails at once ([`Whole::Fail`]). After [`FREE_PIECES`] pieces it waits for
/// room on the link. A range is as long as the remote's readahead and never waits: a worker it
/// held would keep LOOKUP and GETATTR waiting behind it.
fn read(
    tree: &Tree,
    out: &dyn Transport,
    req: Option<u64>,
    node: NodeRef,
    offset: u64,
    length: u64,
    whole: bool,
) -> Result<u64, Fail> {
    let mut opened = Some(open_file(tree, node)?);
    let mut buf = Vec::new();
    let mut at = if whole { 0 } else { offset };
    // A whole read's version and size, from its first piece.
    let mut first = None;
    // How the reply goes, chosen at its first piece and kept across restarts: all its pieces
    // use one lane, in order (D7).
    let mut how = None;
    let (mut sent, mut restarts) = (0, 0);
    loop {
        if whole && sent >= FREE_PIECES {
            // The wait may be long, and an open file would hold up a rename above it.
            if platform::HOLDS_DIRS {
                opened = None;
            }
            out.wait_room().map_err(Fail::Link)?;
        }
        let (file, located) = match &mut opened {
            Some(o) => o,
            none => none.insert(open_file(tree, node)?),
        };
        let (st, (from, end, limit)) = consistent(file.as_fd(), |st| {
            // The same object as located: the name was not replaced in between.
            if (st.ino, st.birth) != (located.ino, located.birth) {
                return Err(err(errno::ESTALE));
            }
            let limit = if whole {
                st.size
            } else {
                offset.saturating_add(length).min(st.size)
            };
            // A range whose file shrank below `at` ends with an empty piece at the new end.
            let from = at.min(limit);
            let end = from.saturating_add(CHUNK as u64).min(limit);
            buf.resize((end - from) as usize, 0);
            file.read_exact_at(&mut buf, from)?;
            Ok((from, end, limit))
        })?;
        tree.shown(node, &st);
        let read_at = (st.version(), st.size);
        if whole && let Some(f) = first {
            match whole_next(f, read_at) {
                Whole::Send => {}
                Whole::Restart => {
                    restarts += 1;
                    if restarts > ATTEMPTS {
                        return Err(err(errno::EAGAIN).into());
                    }
                    (at, first) = (0, None);
                    continue;
                }
                Whole::Fail => return Err(err(errno::EAGAIN).into()),
            }
        }
        if whole {
            first.get_or_insert(read_at);
        }
        let msg = Data {
            req,
            node,
            version: st.version(),
            offset: from,
            eof: end == st.size,
            raw: false,
            bytes: &buf,
        };
        let how = *how.get_or_insert_with(|| out.reply(limit - from));
        out.send_reply(&LocalMsg::Data(msg), how)
            .map_err(Fail::Link)?;
        sent += 1;
        if end == limit {
            return Ok(end);
        }
        at = end;
    }
}

/// What a whole READ does with a piece read at `now`, after its first piece at `first`: both
/// are (version, size).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Whole {
    Send,
    /// Start again from offset 0: the file has a new version.
    Restart,
    /// EAGAIN: the size changed within one tick of the version (the ctime). The remote tells a
    /// restart by its new version, so a restart at the same one would add a second copy's bytes
    /// to the first's count, and the copy would never complete.
    Fail,
}

pub(crate) fn whole_next(first: (u64, u64), now: (u64, u64)) -> Whole {
    match (first.0 == now.0, first.1 == now.1) {
        (true, true) => Whole::Send,
        (false, _) => Whole::Restart,
        (true, false) => Whole::Fail,
    }
}

/// A pool of threads serving requests in parallel (D9: 2 × cores by default). Dropping it serves
/// what is queued, then stops the threads.
pub struct Pool {
    tx: Option<Sender<Request>>,
    threads: Vec<JoinHandle<()>>,
    /// Requests submitted and not yet taken by a worker.
    waiting: Arc<AtomicUsize>,
}

impl Pool {
    pub fn default_threads() -> usize {
        2 * std::thread::available_parallelism().map_or(1, |n| n.get())
    }

    /// Starts `threads` workers (at least one). A thread that cannot be started is an error; the
    /// workers started before it are stopped.
    pub fn new(tree: Arc<Tree>, out: Arc<dyn Transport>, threads: usize) -> io::Result<Pool> {
        Pool::with_spawner(tree, out, threads, |i, work| {
            std::thread::Builder::new()
                .name(format!("acola-io-{i}"))
                .spawn(work)
                .map_err(|e| io::Error::new(e.kind(), format!("starting an I/O thread: {e}")))
        })
    }

    /// [`Pool::new`] with the thread start supplied, so tests can make it fail.
    pub(crate) fn with_spawner(
        tree: Arc<Tree>,
        out: Arc<dyn Transport>,
        threads: usize,
        mut spawn: impl FnMut(usize, Box<dyn FnOnce() + Send>) -> io::Result<JoinHandle<()>>,
    ) -> io::Result<Pool> {
        let threads = threads.max(1);
        let (tx, rx) = channel::<Request>();
        let rx = Arc::new(Mutex::new(rx));
        // Built first, so an early return drops it: that closes the channel and joins the
        // workers already started.
        let mut pool = Pool {
            tx: Some(tx),
            threads: Vec::with_capacity(threads),
            waiting: Arc::default(),
        };
        for i in 0..threads {
            let (tree, out, rx) = (tree.clone(), out.clone(), rx.clone());
            let waiting = pool.waiting.clone();
            pool.threads.push(spawn(
                i,
                Box::new(move || worker(&tree, &*out, &rx, &waiting)),
            )?);
        }
        Ok(pool)
    }

    pub fn submit(&self, r: Request) {
        if let Some(tx) = &self.tx {
            self.waiting.fetch_add(1, Ordering::Relaxed);
            // Workers only stop when the pool is dropped.
            let _ = tx.send(r);
        }
    }

    /// The count of requests waiting for a worker.
    pub fn waiting(&self) -> Arc<AtomicUsize> {
        self.waiting.clone()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.tx = None;
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

fn worker(tree: &Tree, out: &dyn Transport, rx: &Mutex<Receiver<Request>>, waiting: &AtomicUsize) {
    loop {
        let next = rx.lock().unwrap().recv();
        let Ok(r) = next else { return };
        waiting.fetch_sub(1, Ordering::Relaxed);
        // A failed send means the link is gone; the session ends through it, not here.
        let _ = serve(tree, out, &r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_symlink_is_as_long_as_its_target() {
        let st = Stat {
            ino: 1,
            mount: 0,
            kind: Kind::Symlink,
            mode: 0o777,
            size: 0,
            mtime: 0,
            ctime: 0,
            nlink: 1,
            birth: None,
        };
        assert_eq!(attr(&st, b"a/b").size, 3);
    }
}
