//! The file system's state against a fake upstream: what goes over the link for what the build
//! does (tasks 5.2–5.4).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use acola_proto::{
    Applied, Attr as WireAttr, AttrReply, Class, Data, Dir, Entry, ErrReply, HashAnswer, ItemKind,
    Kind, LocalMsg, Message, NAME_MAX, NodeRef, RemoteMsg,
};

use crate::fs::{Attr, Done, Dropped, Errno, Fs, Inval, Job, ROOT, SetAttrs, Spawn, Upstream};
use crate::staging::Staging;
use crate::store::CHUNK;

/// Staged files the tests keep open at once: small, so the cache's limit shows.
const STAGING_CAP: usize = 8;

#[derive(Default)]
struct Up {
    msgs: Mutex<Vec<(u8, Vec<u8>)>>,
    wdata: Mutex<Vec<(u64, u64, usize)>>,
    /// The content of the pieces.
    pieces: Mutex<Vec<Vec<u8>>>,
    /// What `queued` answers, for every class.
    queued: AtomicUsize,
    /// What `link_rate` answers.
    rate: Mutex<f64>,
}

impl Upstream for Up {
    fn send(&self, msg: &RemoteMsg<'_>) {
        let mut body = Vec::new();
        msg.encode_body(&mut body);
        self.msgs.lock().unwrap().push((msg.ty(), body));
    }
    fn wdata(&self, content: u64, offset: u64, bytes: Vec<u8>) {
        self.wdata
            .lock()
            .unwrap()
            .push((content, offset, bytes.len()));
        self.pieces.lock().unwrap().push(bytes);
    }
    fn bulk(&self, msg: &RemoteMsg<'_>) {
        self.send(msg);
    }
    fn queued(&self, _: Class) -> usize {
        self.queued.load(Ordering::SeqCst)
    }
    fn wait_below(&self, class: Class, limit: usize, timeout: Duration) -> bool {
        let below = self.queued(class) < limit;
        if !below {
            std::thread::sleep(timeout);
        }
        below
    }
    fn link_rate(&self) -> f64 {
        *self.rate.lock().unwrap()
    }
}

impl Up {
    /// Names of the messages sent since the last call.
    fn take(&self) -> Vec<(u8, Vec<u8>)> {
        std::mem::take(&mut *self.msgs.lock().unwrap())
    }
}

fn names(msgs: &[(u8, Vec<u8>)]) -> Vec<&'static str> {
    msgs.iter()
        .map(|(ty, body)| RemoteMsg::decode(*ty, body).unwrap().name())
        .collect()
}

fn attr(kind: Kind, size: u64) -> WireAttr<'static> {
    WireAttr {
        kind,
        mode: if kind == Kind::Dir { 0o755 } else { 0o644 },
        size,
        mtime: 1_000,
        ctime: 1_000,
        nlink: 1,
        birth: None,
        target: b"",
    }
}

/// Runs a copy as soon as it is handed over, which is after the lock is released.
struct Inline;

impl Spawn for Inline {
    fn spawn(&self, job: Job) {
        job();
    }
}

/// Keeps copies until [`Deferred::run_all`]; notes whether the lock was held when one came.
#[derive(Default)]
struct Deferred {
    fs: std::sync::OnceLock<std::sync::Weak<Fs>>,
    jobs: Mutex<Vec<Job>>,
    under_lock: std::sync::atomic::AtomicBool,
}

impl Spawn for Deferred {
    fn spawn(&self, job: Job) {
        if self
            .fs
            .get()
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|fs| fs.is_locked())
        {
            self.under_lock
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.jobs.lock().unwrap().push(job);
    }
}

impl Deferred {
    /// Runs the copies handed over so far; returns how many.
    fn run_all(&self) -> usize {
        let jobs = std::mem::take(&mut *self.jobs.lock().unwrap());
        let n = jobs.len();
        jobs.into_iter().for_each(|job| job());
        assert!(
            !self.under_lock.load(std::sync::atomic::Ordering::SeqCst),
            "a copy was handed over under the lock"
        );
        n
    }
}

struct T {
    up: Arc<Up>,
    fs: Arc<Fs>,
    staging: Arc<Staging>,
    _dir: tempfile::TempDir,
}

fn setup() -> T {
    setup_with(false)
}

fn setup_with(read_only: bool) -> T {
    setup_spawn(read_only, Arc::new(Inline), 64 << 20)
}

fn setup_store(read_only: bool, store_cap: u64) -> T {
    setup_spawn(read_only, Arc::new(Inline), store_cap)
}

/// A file system whose copies wait for [`Deferred::run_all`].
fn setup_deferred() -> (T, Arc<Deferred>) {
    let spawn = Arc::new(Deferred::default());
    let t = setup_spawn(false, spawn.clone(), 64 << 20);
    let _ = spawn.fs.set(Arc::downgrade(&t.fs));
    (t, spawn)
}

fn setup_spawn(read_only: bool, spawn: Arc<dyn Spawn>, store_cap: u64) -> T {
    let dir = tempfile::tempdir().unwrap();
    let staging = Staging::new(dir.path(), STAGING_CAP).unwrap();
    let up = Arc::new(Up::default());
    let fs = Fs::new(
        NodeRef(2),
        &attr(Kind::Dir, 0),
        staging.clone(),
        store_cap,
        read_only,
        up.clone(),
        spawn,
        Arc::new(Inline),
    );
    T {
        up,
        fs,
        staging,
        _dir: dir,
    }
}

/// Opens without `O_APPEND`; answers the handle.
fn open_fh(fs: &Fs, ino: u64, write: bool, truncate: bool, done: Done<u64>) {
    fs.open(
        ino,
        write,
        truncate,
        false,
        Box::new(move |r| done(r.map(|o| o.fh))),
    );
}

/// A callback and the receiver it answers to.
fn answer<V: Send + 'static>() -> (Done<V>, Receiver<Result<V, Errno>>) {
    let (tx, rx) = channel();
    (
        Box::new(move |r| {
            let _ = tx.send(r);
        }),
        rx,
    )
}

fn now<V>(rx: &Receiver<Result<V, Errno>>) -> Result<V, Errno> {
    rx.recv_timeout(Duration::from_secs(1)).expect("answered")
}

/// Runs an operation and waits for its answer.
fn op<V: Send + 'static>(f: impl FnOnce(Done<V>)) -> Result<V, Errno> {
    let (done, rx) = answer();
    f(done);
    now(&rx)
}

fn pending<V: std::fmt::Debug>(rx: &Receiver<Result<V, Errno>>) {
    assert!(rx.try_recv().is_err(), "not answered yet");
}

/// The request id of the only message, which must be named `name`.
fn req_of(msgs: &[(u8, Vec<u8>)], name: &str) -> u64 {
    assert_eq!(names(msgs), [name]);
    match RemoteMsg::decode(msgs[0].0, &msgs[0].1).unwrap() {
        RemoteMsg::GetDir(g) => g.req,
        RemoteMsg::Read(r) => r.req,
        RemoteMsg::GetAttr(g) => g.req,
        m => panic!("{}", m.name()),
    }
}

fn dir_reply(fs: &Fs, req: u64, dir: NodeRef, entries: &[(&[u8], u64, Kind, u64)]) {
    dir_page(fs, Some(req), dir, entries);
}

/// One whole page of `dir`'s listing, answering `req` or pushed.
fn dir_page(fs: &Fs, req: Option<u64>, dir: NodeRef, entries: &[(&[u8], u64, Kind, u64)]) {
    dir_entries(fs, req, dir, plain_entries(entries));
}

fn plain_entries<'a>(entries: &[(&'a [u8], u64, Kind, u64)]) -> Vec<Entry<'a>> {
    entries
        .iter()
        .map(|&(name, node, kind, size)| Entry {
            name,
            node: NodeRef(node),
            attr: attr(kind, size),
        })
        .collect()
}

fn dir_entries(fs: &Fs, req: Option<u64>, dir: NodeRef, entries: Vec<Entry<'_>>) {
    fs.on_msg(&LocalMsg::Dir(Dir {
        req,
        dir,
        version: 1,
        page: 0,
        last: true,
        entries,
    }));
}

fn lookup(fs: &Fs, parent: u64, name: &str) -> Receiver<Result<Option<Attr>, Errno>> {
    let (done, rx) = answer();
    fs.lookup(parent, name.as_bytes(), done);
    rx
}

/// The root listed with `entries`.
fn listed(t: &T, entries: &[(&[u8], u64, Kind, u64)]) {
    listed_entries(t, plain_entries(entries));
}

fn listed_entries(t: &T, entries: Vec<Entry<'_>>) {
    let rx = lookup(&t.fs, ROOT, "x");
    let req = req_of(&t.up.take(), "GETDIR");
    dir_entries(&t.fs, Some(req), NodeRef(2), entries);
    now(&rx).unwrap();
}

fn ino(t: &T, parent: u64, name: &str) -> u64 {
    now(&lookup(&t.fs, parent, name)).unwrap().unwrap().ino
}

#[test]
fn lookups_in_a_new_directory_send_one_request() {
    let t = setup();
    let names: Vec<String> = (0..50).map(|i| format!("h{i}.h")).collect();
    let rxs: Vec<_> = names.iter().map(|n| lookup(&t.fs, ROOT, n)).collect();
    let req = req_of(&t.up.take(), "GETDIR");
    rxs.iter().for_each(pending);
    // 10 of the 50 exist.
    let present: Vec<(Vec<u8>, u64)> = (0..10)
        .map(|i| (format!("h{}.h", i * 5).into_bytes(), 100 + i))
        .collect();
    let entries: Vec<(&[u8], u64, Kind, u64)> = present
        .iter()
        .map(|(n, id)| (n.as_slice(), *id, Kind::File, 10))
        .collect();
    dir_reply(&t.fs, req, NodeRef(2), &entries);
    let found = rxs.iter().filter(|rx| now(rx).unwrap().is_some()).count();
    assert_eq!(found, 10);
    // Missing names stay answered without another request.
    assert_eq!(now(&lookup(&t.fs, ROOT, "h1.h")).unwrap(), None);
    assert!(t.up.take().is_empty());
    assert_eq!(t.fs.stats().dir_requests, 1);
}

#[test]
fn a_failed_listing_answers_its_waiters_and_is_asked_again() {
    let t = setup();
    let rx = lookup(&t.fs, ROOT, "a");
    let req = req_of(&t.up.take(), "GETDIR");
    t.fs.on_msg(&LocalMsg::Err(ErrReply {
        req,
        errno: libc::EACCES as u32,
    }));
    assert_eq!(now(&rx), Err(libc::EACCES));
    let _rx = lookup(&t.fs, ROOT, "a");
    req_of(&t.up.take(), "GETDIR");
}

#[test]
fn a_client_errno_reaches_fuse_as_the_hosts() {
    let t = setup();
    let rx = lookup(&t.fs, ROOT, "a");
    let req = req_of(&t.up.take(), "GETDIR");
    // Linux's ENOTEMPTY on the wire.
    t.fs.on_msg(&LocalMsg::Err(ErrReply { req, errno: 39 }));
    assert_eq!(now(&rx), Err(libc::ENOTEMPTY));
}

#[test]
fn concurrent_reads_of_one_small_file_send_one_request() {
    let t = setup();
    listed(&t, &[(b"a.h", 10, Kind::File, 5)]);
    let a = ino(&t, ROOT, "a.h");
    let rxs: Vec<_> = (0..64)
        .map(|_| {
            let (o, orx) = answer();
            open_fh(&t.fs, a, false, false, o);
            now(&orx).unwrap();
            let (done, rx) = answer();
            t.fs.read(a, 0, 4096, done);
            rx
        })
        .collect();
    let msgs = t.up.take();
    let req = req_of(&msgs, "READ");
    let RemoteMsg::Read(r) = RemoteMsg::decode(msgs[0].0, &msgs[0].1).unwrap() else {
        unreachable!()
    };
    assert!(r.whole, "a small file moves whole");
    t.fs.on_msg(&LocalMsg::Data(Data {
        req: Some(req),
        node: NodeRef(10),
        version: 1_000,
        offset: 0,
        eof: true,
        raw: false,
        bytes: b"hello",
    }));
    for rx in &rxs {
        assert_eq!(now(rx).unwrap(), b"hello");
    }
    // Later reads are served from the store.
    let (done, rx) = answer();
    t.fs.read(a, 1, 10, done);
    assert_eq!(now(&rx).unwrap(), b"ello");
    assert!(t.up.take().is_empty());
}

#[test]
fn waits_on_the_link_are_logged_and_store_hits_are_not() {
    let t = setup();
    t.fs.log_waits(2);
    listed(
        &t,
        &[(b"a.h", 10, Kind::File, 5), (b"b.h", 11, Kind::File, 5)],
    );
    let read = |ino: u64| {
        let (done, rx) = answer();
        t.fs.read(ino, 0, 4096, done);
        rx
    };
    let a = ino(&t, ROOT, "a.h");
    let rx = read(a);
    let req = req_of(&t.up.take(), "READ");
    data(&t, req, 10, 0, true, b"hello");
    assert_eq!(now(&rx).unwrap(), b"hello");
    // From the store: answered at once, not logged.
    assert_eq!(now(&read(a)).unwrap(), b"hello");
    // The log is full (2): the next wait is counted, not logged.
    let b = ino(&t, ROOT, "b.h");
    let rx = read(b);
    let req = req_of(&t.up.take(), "READ");
    data(&t, req, 11, 0, true, b"world");
    now(&rx).unwrap();
    assert_eq!(t.fs.stats().waits_dropped, 1);
    let waits = t.fs.take_waits();
    let got: Vec<(NodeRef, ItemKind)> = waits.iter().map(|w| (w.node, w.kind)).collect();
    assert_eq!(
        got,
        [
            (NodeRef(2), ItemKind::Listing),
            (NodeRef(10), ItemKind::Data)
        ]
    );
    assert!(waits[0].start_us <= waits[1].start_us);
}

#[test]
fn sequential_reads_grow_the_readahead_window() {
    let t = setup();
    let size = 16 * CHUNK;
    listed(&t, &[(b"big", 11, Kind::File, size)]);
    let big = ino(&t, ROOT, "big");
    let mut asked = Vec::new();
    let mut offset = 0;
    while offset < size {
        let (done, rx) = answer();
        t.fs.read(big, offset, 128 << 10, done);
        for (ty, body) in t.up.take() {
            let RemoteMsg::Read(r) = RemoteMsg::decode(ty, &body).unwrap() else {
                panic!()
            };
            asked.push((r.offset / CHUNK, r.length / CHUNK));
            let content = vec![1u8; (r.length.min(size - r.offset)) as usize];
            for (i, piece) in content.chunks(CHUNK as usize).enumerate() {
                let at = r.offset + i as u64 * CHUNK;
                t.fs.on_msg(&LocalMsg::Data(Data {
                    req: Some(r.req),
                    node: NodeRef(11),
                    version: 1_000,
                    offset: at,
                    eof: at + piece.len() as u64 == size,
                    raw: false,
                    bytes: piece,
                }));
            }
        }
        assert_eq!(now(&rx).unwrap().len(), 128 << 10);
        offset += 128 << 10;
    }
    // Each chunk asked for once, in growing runs.
    let total: u64 = asked.iter().map(|a| a.1).sum();
    assert_eq!(total, 16, "{asked:?}");
    assert!(asked.iter().any(|a| a.1 >= 4), "{asked:?}");
    assert!(asked.len() <= 6, "{asked:?}");
}

/// Creates `name` in the root and writes `data`; returns its inode and handle.
fn write_file(t: &T, name: &str, data: &[u8]) -> (u64, u64) {
    let (done, rx) = answer();
    t.fs.create(ROOT, name.as_bytes(), 0o644, done);
    let (a, fh) = now(&rx).unwrap();
    assert_eq!(t.fs.write(fh, 0, data), Ok(data.len() as u32));
    (a.ino, fh)
}

fn uploads(t: &T) {
    t.fs.upload_step(true, usize::MAX);
}

#[test]
fn the_upload_step_says_when_it_stopped_at_a_full_class() {
    let t = setup();
    listed(&t, &[]);
    for name in ["a.o", "b.o"] {
        let (_, fh) = write_file(&t, name, b"object");
        t.fs.release(fh);
    }
    t.up.queued.store(1 << 20, Ordering::SeqCst);
    assert!(t.fs.upload_step(true, 1 << 20), "full, two pieces left");
    assert!(t.up.wdata.lock().unwrap().is_empty());
    t.up.queued.store(0, Ordering::SeqCst);
    assert!(!t.fs.upload_step(true, 1 << 20), "both queued");
    assert_eq!(t.up.wdata.lock().unwrap().len(), 2);
    t.up.queued.store(1 << 20, Ordering::SeqCst);
    assert!(!t.fs.upload_step(true, 1 << 20), "full, nothing left");
}

#[test]
fn many_written_files_keep_few_open() {
    let t = setup();
    listed(&t, &[]);
    let n = 40 * STAGING_CAP;
    for i in 0..n {
        let (_, fh) = write_file(&t, &format!("f{i}.o"), format!("object {i}").as_bytes());
        t.fs.release(fh);
        assert!(t.staging.open_files() <= STAGING_CAP);
    }
    for i in 0..n {
        let (done, rx) = answer();
        t.fs.read(ino(&t, ROOT, &format!("f{i}.o")), 0, 64, done);
        assert_eq!(now(&rx).unwrap(), format!("object {i}").as_bytes());
    }
    uploads(&t);
    assert_eq!(t.up.wdata.lock().unwrap().len(), n);
    assert!(t.up.wdata.lock().unwrap().iter().all(|w| w.2 > 0));
    assert!(t.staging.open_files() <= STAGING_CAP);
}

#[test]
fn a_listing_opened_before_a_change_gives_the_entries_after_it() {
    let t = setup();
    listed(&t, &[]);
    let (o, fh) = write_file(&t, "a.o", b"header");
    let (_, gone) = write_file(&t, "gone.o", b"x");
    let (_, moved) = write_file(&t, "old.o", b"y");
    let (done, rx) = answer();
    t.fs.opendir(ROOT, done);
    let dir = now(&rx).unwrap();
    // Other jobs finish a.o, remove gone.o and rename old.o, after the opendir.
    t.fs.write(fh, 6, &[0; 4000]).unwrap();
    t.fs.release(fh);
    t.fs.release(gone);
    let (done, rx) = answer();
    t.fs.unlink(ROOT, b"gone.o", false, done);
    now(&rx).unwrap();
    t.fs.release(moved);
    let (done, rx) = answer();
    t.fs.rename(ROOT, b"old.o", ROOT, b"new.o", 0, done);
    now(&rx).unwrap();
    let items = t.fs.readdir(dir).unwrap();
    let item = |name: &[u8]| items.iter().find(|it| &*it.name == name).unwrap();
    let now = |name: &[u8]| t.fs.entry_now(ROOT, item(name));
    assert_eq!(item(b"a.o").attr.size, 6, "the snapshot's");
    assert_eq!(now(b"a.o").map(|a| (a.ino, a.size)), Some((o, 4006)));
    assert!(now(b"gone.o").is_none());
    assert!(now(b"old.o").is_none(), "a renamed name is gone");
    assert_eq!(now(b".").map(|a| a.ino), Some(ROOT));
}

#[test]
fn write_then_rename_sends_the_content_once() {
    let t = setup();
    listed(&t, &[]);
    let (_, fh) = write_file(&t, "out.tmp", b"result");
    t.fs.release(fh);
    // Not due before the delay.
    assert!(t.fs.take_due(false).is_empty());
    let (done, rx) = answer();
    t.fs.rename(ROOT, b"out.tmp", ROOT, b"out", 0, done);
    now(&rx).unwrap();
    uploads(&t);
    assert_eq!(
        names(&t.up.take()),
        ["CREATE", "RENAME", "CLOSE_WRITE", "SETATTR"]
    );
    assert_eq!(t.up.wdata.lock().unwrap().len(), 1);
    assert_eq!(t.fs.stats().upload_bytes, 6);
}

#[test]
fn a_file_removed_before_its_upload_is_never_sent() {
    let t = setup();
    listed(&t, &[]);
    let (_, fh) = write_file(&t, "scratch.o", b"tmp");
    t.fs.release(fh);
    let (done, rx) = answer();
    t.fs.unlink(ROOT, b"scratch.o", false, done);
    now(&rx).unwrap();
    uploads(&t);
    assert_eq!(names(&t.up.take()), ["CREATE", "UNLINK"]);
    assert!(t.up.wdata.lock().unwrap().is_empty());
}

#[test]
fn a_file_created_and_closed_unwritten_is_journaled() {
    let t = setup();
    listed(&t, &[]);
    let (done, rx) = answer();
    t.fs.create(ROOT, b"stamp", 0o644, done);
    let (_, fh) = now(&rx).unwrap();
    t.fs.release(fh);
    assert!(!t.fs.results_done(), "its CLOSE_WRITE is still to come");
    let due = t.fs.take_due(true);
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].size, 0);
}

#[test]
fn an_unlinked_written_file_leaves_the_dirty_set() {
    let t = setup();
    listed(&t, &[]);
    let (a_ino, a) = write_file(&t, "a.o", b"a");
    let (b_ino, b) = write_file(&t, "b.o", b"b");
    let (_, c) = write_file(&t, "c.o", b"c");
    assert_eq!(t.fs.dirty_len(), 3);
    let closed = Instant::now();
    t.fs.release(a);
    t.fs.release(c);
    op(|d| t.fs.unlink(ROOT, b"a.o", false, d)).unwrap();
    t.fs.forget(a_ino, 1);
    // Removed while open: its content stays until the close and the kernel's FORGET.
    op(|d| t.fs.unlink(ROOT, b"b.o", false, d)).unwrap();
    let early = closed + crate::fs::UPLOAD_DELAY - Duration::from_millis(1);
    assert!(t.fs.take_due_at(early, false).is_empty(), "c.o not due yet");
    assert_eq!(t.fs.dirty_len(), 2, "b.o still open, c.o not due yet");
    t.fs.release(b);
    t.fs.forget(b_ino, 1);
    assert_eq!(t.fs.take_due(true).len(), 1, "c.o only");
    assert_eq!(t.fs.dirty_len(), 0);
}

#[test]
fn the_upload_waits_until_the_delay_after_the_last_close() {
    let t = setup();
    listed(&t, &[]);
    let (_, fh) = write_file(&t, "o", b"x");
    let delay = crate::fs::UPLOAD_DELAY;
    assert!(
        t.fs.take_due_at(Instant::now() + delay, false).is_empty(),
        "still open"
    );
    let before = Instant::now();
    t.fs.release(fh);
    let after = Instant::now();
    let early = before + delay - Duration::from_millis(1);
    assert!(t.fs.take_due_at(early, false).is_empty(), "not due yet");
    assert_eq!(t.fs.take_due_at(after + delay, false).len(), 1);
}

#[test]
fn opening_with_o_trunc_empties_the_file() {
    let t = setup();
    listed(&t, &[(b"f", 12, Kind::File, 10)]);
    let f = ino(&t, ROOT, "f");
    let open_trunc = || {
        let (done, rx) = answer();
        open_fh(&t.fs, f, true, true, done);
        now(&rx).unwrap()
    };
    // Local content, then a staged file: both start empty.
    for data in [&b"abc"[..], b"x"] {
        let fh = open_trunc();
        assert_eq!(t.fs.getattr(f).unwrap().size, 0);
        t.fs.write(fh, 0, data).unwrap();
        t.fs.release(fh);
        assert_eq!(t.fs.getattr(f).unwrap().size, data.len() as u64);
    }
    let due = t.fs.take_due(true);
    assert_eq!(due.iter().map(|d| d.size).collect::<Vec<_>>(), [1]);
}

#[test]
fn a_hashed_output_waits_for_the_answer() {
    let t = setup();
    listed(&t, &[(b"lib.a", 12, Kind::File, 0)]);
    let a = ino(&t, ROOT, "lib.a");
    // Rewritten from scratch: no copy-up.
    let (done, rx) = answer();
    open_fh(&t.fs, a, true, true, done);
    let fh = now(&rx).unwrap();
    let big = vec![7u8; 3 << 20];
    t.fs.write(fh, 0, &big).unwrap();
    t.fs.release(fh);
    let due = t.fs.take_due(true);
    assert_eq!(due.len(), 1);
    let hash = *blake3::hash(&big).as_bytes();
    let content = {
        let d = &due[0];
        assert_eq!(d.size, big.len() as u64);
        d.size
    };
    let _ = content;
    for d in due {
        t.fs.close_write(d, Some(hash));
    }
    let msgs = t.up.take();
    assert_eq!(names(&msgs), ["CLOSE_WRITE", "SETATTR"]);
    let RemoteMsg::CloseWrite(cw) = RemoteMsg::decode(msgs[0].0, &msgs[0].1).unwrap() else {
        unreachable!()
    };
    assert_eq!((cw.object, cw.hash), (NodeRef(12), Some(hash)));
    assert!(t.fs.next_piece().is_none(), "no WDATA before the answer");
    t.fs.on_msg(&LocalMsg::Applied(Applied {
        seq: 2,
        errors: vec![],
        outputs: vec![],
        hashed: vec![HashAnswer {
            content: cw.content,
            have: true,
        }],
    }));
    assert!(t.fs.results_done());
    assert_eq!(t.fs.stats().upload_skipped, 1);
}

#[test]
fn results_wait_for_a_file_being_hashed() {
    let t = setup();
    listed(&t, &[]);
    let (_, fh) = write_file(&t, "big", &vec![1u8; 2 << 20]);
    t.fs.release(fh);
    assert!(!t.fs.results_done(), "written, not journaled");
    // Taken for journaling, hashed outside the lock: the session can't end yet.
    let due = t.fs.take_due(true).pop().unwrap();
    assert!(!t.fs.results_done(), "being hashed");
    t.fs.close_write(due, Some([0; 32]));
    assert!(!t.fs.results_done(), "waiting for the hash answer");
    t.fs.on_msg(&LocalMsg::Applied(Applied {
        seq: 0,
        errors: vec![],
        outputs: vec![],
        hashed: vec![HashAnswer {
            content: 1,
            have: false,
        }],
    }));
    uploads(&t);
    assert!(t.fs.results_done());
}

/// Copy-back's pacing counts what will upload: not a file deleted while still open.
#[test]
fn the_upload_backlog_leaves_out_files_without_names() {
    let t = setup();
    listed(&t, &[]);
    let (_, fh) = write_file(&t, "big", &vec![1u8; 2 << 20]);
    t.fs.release(fh);
    assert_eq!(t.fs.upload_backlog(), 2 << 20);
    let (_, open) = write_file(&t, "tmp", &vec![1u8; 1 << 20]);
    assert_eq!(t.fs.upload_backlog(), 3 << 20);
    op(|d| t.fs.unlink(ROOT, b"tmp", false, d)).unwrap();
    assert_eq!(t.fs.upload_backlog(), 2 << 20);
    t.fs.release(open);
}

#[test]
fn a_changed_hashed_output_is_sent_when_asked() {
    let t = setup();
    listed(&t, &[]);
    let (_, fh) = write_file(&t, "big", &vec![1u8; 2 << 20]);
    t.fs.release(fh);
    // Hashed: no WDATA before the answer.
    t.fs.upload_step(true, usize::MAX);
    let content = t.fs.lock().stats.journal_ops; // CREATE, CLOSE_WRITE, SETATTR
    assert_eq!(content, 3);
    assert!(t.up.wdata.lock().unwrap().is_empty());
    t.fs.on_msg(&LocalMsg::Applied(Applied {
        seq: 0,
        errors: vec![],
        outputs: vec![],
        hashed: vec![HashAnswer {
            content: 1,
            have: false,
        }],
    }));
    uploads(&t);
    assert_eq!(t.fs.stats().upload_bytes, 2 << 20);
    assert!(t.fs.results_done());
}

#[test]
fn writing_an_existing_file_copies_it_up_first() {
    let t = setup();
    listed(&t, &[(b"log", 13, Kind::File, 4)]);
    let log = ino(&t, ROOT, "log");
    let (done, rx) = answer();
    open_fh(&t.fs, log, true, false, done);
    let msgs = t.up.take();
    let req = req_of(&msgs, "READ");
    pending(&rx);
    t.fs.on_msg(&LocalMsg::Data(Data {
        req: Some(req),
        node: NodeRef(13),
        version: 1_000,
        offset: 0,
        eof: true,
        raw: false,
        bytes: b"abcd",
    }));
    let fh = now(&rx).unwrap();
    t.fs.write(fh, 4, b"ef").unwrap();
    let (done, rx) = answer();
    t.fs.read(log, 0, 100, done);
    assert_eq!(now(&rx).unwrap(), b"abcdef");
    t.fs.release(fh);
    uploads(&t);
    assert_eq!(names(&t.up.take()), ["CLOSE_WRITE", "SETATTR"]);
    assert_eq!(t.fs.stats().upload_bytes, 6);
}

#[test]
fn a_local_file_believed_empty_is_copied_up_before_a_write() {
    let t = setup();
    listed(&t, &[(b"f", 12, Kind::File, 0)]);
    let f = ino(&t, ROOT, "f");
    let (done, rx) = answer();
    t.fs.open(f, true, false, true, done);
    let msgs = t.up.take();
    let req = req_of(&msgs, "READ");
    assert!(matches!(
        RemoteMsg::decode(msgs[0].0, &msgs[0].1).unwrap(),
        RemoteMsg::Read(r) if r.whole
    ));
    pending(&rx);
    // Written locally since it was listed.
    data(&t, req, 12, 0, true, b"abcde");
    let o = now(&rx).unwrap();
    assert!(o.direct_io, "the kernel has the size listed, 0");
    // The kernel appends at the size it has.
    assert_eq!(t.fs.append(o.fh, 0, b"x"), Ok(1));
    let (done, read) = answer();
    t.fs.read(f, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"abcdex");
    t.fs.release(o.fh);
    uploads(&t);
    assert_eq!(t.fs.stats().upload_bytes, 6);
}

#[test]
fn a_file_known_to_be_empty_is_written_without_a_copy_up() {
    let t = setup();
    listed(&t, &[(b"f", 12, Kind::File, 0)]);
    let f = ino(&t, ROOT, "f");
    // Truncated by the open.
    let fh = op(|d| open_fh(&t.fs, f, true, true, d)).unwrap();
    assert!(t.up.take().is_empty());
    t.fs.release(fh);
    // Made by the build.
    let (n, fh) = write_file(&t, "n", b"");
    t.fs.release(fh);
    t.up.take();
    let o = op(|d| t.fs.open(n, true, false, true, d)).unwrap();
    assert!(t.up.take().is_empty());
    assert!(!o.direct_io, "the kernel's size is right");
    assert_eq!(t.fs.append(o.fh, 0, b"y"), Ok(1));
    assert_eq!(t.fs.append(o.fh, 1, b"z"), Ok(1));
    let (done, read) = answer();
    t.fs.read(n, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"yz");
}

#[test]
fn a_size_that_moved_stays_in_doubt_until_a_truncation() {
    let t = setup();
    listed(&t, &[(b"f", 12, Kind::File, 0)]);
    let f = ino(&t, ROOT, "f");
    let append = |t: &T| op(|d| t.fs.open(f, true, false, true, d)).unwrap();
    // Copied up at 5 bytes, listed at 0.
    let (done, rx) = answer();
    t.fs.open(f, true, false, true, done);
    data(&t, req_of(&t.up.take(), "READ"), 12, 0, true, b"abcde");
    let o = now(&rx).unwrap();
    assert!(o.direct_io);
    t.fs.release(o.fh);
    // A GETATTR reply may be dropped by the kernel: it settles nothing.
    assert_eq!(t.fs.getattr(f).unwrap().size, 5);
    let o = append(&t);
    assert!(o.direct_io, "still in doubt after a GETATTR");
    t.fs.release(o.fh);
    // A truncation's reply is always taken.
    let set = SetAttrs {
        size: Some(3),
        ..SetAttrs::default()
    };
    op(|d| t.fs.setattr(f, set, d)).unwrap();
    let o = append(&t);
    assert!(!o.direct_io);
    t.fs.release(o.fh);
}

#[test]
fn only_a_direct_io_handle_appends_past_the_kernels_offset() {
    let t = setup();
    listed(&t, &[]);
    let (o, fh) = write_file(&t, "o", b"abcdef");
    t.fs.release(fh);
    // With the page cache the kernel's offset is right, also for a pwritev2 with
    // RWF_NOAPPEND on an O_APPEND handle.
    let a = op(|d| t.fs.open(o, true, false, true, d)).unwrap();
    assert!(!a.direct_io);
    assert_eq!(t.fs.append(a.fh, 0, b"XY"), Ok(2));
    let (done, rx) = answer();
    t.fs.read(o, 0, 100, done);
    assert_eq!(now(&rx).unwrap(), b"XYcdef");
}

#[test]
fn a_late_chunk_reply_leaves_a_staged_file_alone() {
    let t = setup();
    listed(&t, &[(b"f", 12, Kind::File, 4)]);
    let f = ino(&t, ROOT, "f");
    // A read, then an append whose copy-up is answered first.
    let (done, read) = answer();
    t.fs.read(f, 0, 100, done);
    let chunk = req_of(&t.up.take(), "READ");
    let (done, rx) = answer();
    t.fs.open(f, true, false, true, done);
    let copy = req_of(&t.up.take(), "READ");
    data(&t, copy, 12, 0, true, b"abcde");
    let o = now(&rx).unwrap();
    assert!(o.direct_io);
    assert_eq!(t.fs.append(o.fh, 4, b"xy"), Ok(2));
    // Sent before the file changed locally, answered after the copy.
    data(&t, chunk, 12, 0, true, b"abcd");
    assert_eq!(now(&read).unwrap(), b"abcdexy");
    assert_eq!(t.fs.append(o.fh, 4, b"z"), Ok(1));
    assert_eq!(t.fs.getattr(f).unwrap().size, 8);
    let (done, rx) = answer();
    t.fs.read(f, 0, 100, done);
    assert_eq!(now(&rx).unwrap(), b"abcdexyz");
}

#[test]
fn a_write_inside_a_file_keeps_its_size() {
    let t = setup();
    listed(&t, &[]);
    let (o, fh) = write_file(&t, "o", b"abcdef");
    assert_eq!(t.fs.write(fh, 2, b"XY"), Ok(2));
    assert_eq!(t.fs.getattr(o).unwrap().size, 6);
    let (done, rx) = answer();
    t.fs.read(o, 0, 100, done);
    assert_eq!(now(&rx).unwrap(), b"abXYef");
}

/// DATA answering `req` for `node` at version 1000.
fn data(t: &T, req: u64, node: u64, offset: u64, eof: bool, bytes: &[u8]) {
    data_at(t, req, node, 1_000, offset, eof, bytes);
}

/// DATA answering `req` for `node` at `version`.
fn data_at(t: &T, req: u64, node: u64, version: u64, offset: u64, eof: bool, bytes: &[u8]) {
    data_msg(t, Some(req), node, version, offset, eof, bytes);
}

/// DATA answering `req`, or pushed without it.
fn data_msg(
    t: &T,
    req: Option<u64>,
    node: u64,
    version: u64,
    offset: u64,
    eof: bool,
    bytes: &[u8],
) {
    t.fs.on_msg(&LocalMsg::Data(Data {
        req,
        node: NodeRef(node),
        version,
        offset,
        eof,
        raw: false,
        bytes,
    }));
}

/// A DATA piece: offset, eof and bytes.
type Piece = (u64, bool, Vec<u8>);

/// Sends `p` as DATA answering `req` for `node`.
fn piece(t: &T, req: u64, node: u64, p: &Piece) {
    data(t, req, node, p.0, p.1, &p.2);
}

/// A file of three chunks and 10 bytes, a different byte in each piece, and its pieces as the
/// local side sends them.
fn four_pieces() -> (Vec<u8>, Vec<Piece>) {
    let size = 3 * CHUNK + 10;
    let content: Vec<u8> = (0..size).map(|i| (i / CHUNK) as u8 + 1).collect();
    let pieces = content
        .chunks(CHUNK as usize)
        .enumerate()
        .map(|(i, p)| {
            let at = i as u64 * CHUNK;
            (at, at + p.len() as u64 == size, p.to_vec())
        })
        .collect();
    (content, pieces)
}

#[test]
fn a_copy_up_completes_only_when_every_piece_arrived() {
    let t = setup();
    let (content, pieces) = four_pieces();
    listed(&t, &[(b"f", 14, Kind::File, content.len() as u64)]);
    let f = ino(&t, ROOT, "f");
    let (done, rx) = answer();
    open_fh(&t.fs, f, true, false, done);
    let req = req_of(&t.up.take(), "READ");
    // The tail, with eof, first: the copy is not complete yet.
    for i in [3, 0, 2] {
        piece(&t, req, 14, &pieces[i]);
        pending(&rx);
    }
    piece(&t, req, 14, &pieces[1]);
    let fh = now(&rx).unwrap();
    let (done, rx) = answer();
    t.fs.read(f, 0, 4 * CHUNK as u32, done);
    assert!(now(&rx).unwrap() == content, "the copy has every piece");
    assert!(t.up.take().is_empty());
    t.fs.release(fh);
}

#[test]
fn chunks_out_of_order_are_not_asked_again() {
    let t = setup();
    let (content, pieces) = four_pieces();
    listed(&t, &[(b"f", 15, Kind::File, content.len() as u64)]);
    let f = ino(&t, ROOT, "f");
    let (done, rx) = answer();
    t.fs.read(f, 0, 4 * CHUNK as u32, done);
    let msgs = t.up.take();
    let req = req_of(&msgs, "READ");
    let RemoteMsg::Read(r) = RemoteMsg::decode(msgs[0].0, &msgs[0].1).unwrap() else {
        unreachable!()
    };
    assert_eq!((r.offset, r.length, r.whole), (0, 4 * CHUNK, false));
    for i in [3, 0, 1, 2] {
        piece(&t, req, 15, &pieces[i]);
    }
    assert!(now(&rx).unwrap() == content, "the reader gets every piece");
    assert!(t.up.take().is_empty(), "nothing asked again");
    assert_eq!(t.fs.stats().read_requests, 1);
}

#[test]
fn a_copy_restarted_at_a_new_version_keeps_only_the_new_content() {
    let t = setup();
    listed(&t, &[(b"f", 16, Kind::File, 2 * CHUNK)]);
    let f = ino(&t, ROOT, "f");
    let (done, rx) = answer();
    open_fh(&t.fs, f, true, false, done);
    let req = req_of(&t.up.take(), "READ");
    data(&t, req, 16, 0, false, &vec![1; CHUNK as usize]);
    pending(&rx);
    // The file changed while it was read: a client that streams the reply sends it again from
    // offset 0 at the new version.
    data_at(&t, req, 16, 2_000, 0, true, b"new");
    let fh = now(&rx).unwrap();
    let staged: Vec<_> = std::fs::read_dir(t.staging.dir())
        .unwrap()
        .map(|e| std::fs::read(e.unwrap().path()).unwrap())
        .collect();
    assert_eq!(staged, [b"new".to_vec()]);
    let (done, rx) = answer();
    t.fs.read(f, 0, 4 * CHUNK as u32, done);
    assert_eq!(now(&rx).unwrap(), b"new");
    t.fs.release(fh);
}

#[test]
fn a_copy_with_pieces_of_two_versions_fails_and_is_asked_again() {
    let t = setup();
    listed(&t, &[(b"f", 17, Kind::File, 2 * CHUNK)]);
    let f = ino(&t, ROOT, "f");
    let (done, rx) = answer();
    open_fh(&t.fs, f, true, false, done);
    let req = req_of(&t.up.take(), "READ");
    data(&t, req, 17, 0, false, &vec![1; CHUNK as usize]);
    data_at(&t, req, 17, 2_000, CHUNK, true, &[2; 10]);
    assert_eq!(now(&rx), Err(libc::EIO));
    // A later open copies again.
    let (done, rx) = answer();
    open_fh(&t.fs, f, true, false, done);
    req_of(&t.up.take(), "READ");
    pending(&rx);
}

#[test]
fn a_read_waiting_for_a_failed_copy_up_reads_the_local_content() {
    let t = setup();
    listed(&t, &[(b"f", 12, Kind::File, 4)]);
    let f = ino(&t, ROOT, "f");
    let (done, open) = answer();
    open_fh(&t.fs, f, true, false, done);
    let copy = req_of(&t.up.take(), "READ");
    let (done, read) = answer();
    t.fs.read(f, 0, 100, done);
    pending(&read);
    t.fs.on_msg(&LocalMsg::Err(ErrReply {
        req: copy,
        errno: libc::EACCES as u32,
    }));
    assert_eq!(now(&open), Err(libc::EACCES));
    data(&t, req_of(&t.up.take(), "READ"), 12, 0, true, b"abcd");
    assert_eq!(now(&read).unwrap(), b"abcd");
}

#[test]
fn an_agent_error_is_counted() {
    let t = setup();
    t.fs.note_error();
    assert!(t.fs.stats().list().contains(&("errors", 1)));
}

#[test]
fn a_rewrite_during_the_upload_writes_to_a_copy() {
    let t = setup();
    listed(&t, &[]);
    let (o, frozen) = frozen_file(&t, b"first");
    let (done, rx) = answer();
    open_fh(&t.fs, o, true, false, done);
    let fh = now(&rx).unwrap();
    t.fs.write(fh, 0, b"FIRST").unwrap();
    assert_eq!(
        read_blob(&frozen, 5),
        b"first",
        "the upload's content stays"
    );
    t.fs.release(fh);
    let d = t.fs.take_due(true).pop().unwrap();
    t.fs.close_write(d, None);
    // The first content's upload is replaced by the second's.
    assert_eq!(t.fs.stats().upload_cancelled, 1);
}

/// Writes `o` with `data` and journals it: its staged file is frozen for the upload.
fn frozen_file(t: &T, data: &[u8]) -> (u64, Arc<crate::staging::Blob>) {
    let (o, fh) = write_file(t, "o", data);
    t.fs.release(fh);
    let d = t.fs.take_due(true).pop().unwrap();
    let frozen = d.blob.clone();
    t.fs.close_write(d, None);
    (o, frozen)
}

fn read_blob(blob: &crate::staging::Blob, len: usize) -> Vec<u8> {
    let mut buf = vec![0; len];
    std::os::unix::fs::FileExt::read_exact_at(&*blob.file().unwrap(), &mut buf, 0).unwrap();
    buf
}

#[test]
fn a_thaw_copy_runs_outside_the_lock() {
    let (t, spawn) = setup_deferred();
    listed(&t, &[]);
    let (o, frozen) = frozen_file(&t, b"first");
    let (done, rx) = answer();
    open_fh(&t.fs, o, true, false, done);
    pending(&rx);
    // Meanwhile the file system answers, and reads get the frozen content.
    let (done, read) = answer();
    t.fs.read(o, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"first");
    let (done, again) = answer();
    open_fh(&t.fs, o, true, false, done);
    pending(&again);
    assert_eq!(spawn.run_all(), 1, "one copy for both opens");
    let fh = now(&rx).unwrap();
    now(&again).unwrap();
    t.fs.write(fh, 0, b"FIRST").unwrap();
    assert_eq!(
        read_blob(&frozen, 5),
        b"first",
        "the upload's content stays"
    );
    let (done, read) = answer();
    t.fs.read(o, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"FIRST");
}

#[test]
fn a_store_copy_up_runs_outside_the_lock() {
    let (t, spawn) = setup_deferred();
    listed(&t, &[(b"f", 12, Kind::File, 4)]);
    let f = ino(&t, ROOT, "f");
    let (done, read) = answer();
    t.fs.read(f, 0, 100, done);
    data(&t, req_of(&t.up.take(), "READ"), 12, 0, true, b"abcd");
    assert_eq!(now(&read).unwrap(), b"abcd");
    let (done, rx) = answer();
    open_fh(&t.fs, f, true, false, done);
    pending(&rx);
    assert!(t.up.take().is_empty(), "copied from the store");
    assert_eq!(spawn.run_all(), 1);
    let fh = now(&rx).unwrap();
    t.fs.write(fh, 4, b"ef").unwrap();
    let (done, read) = answer();
    t.fs.read(f, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"abcdef");
}

#[test]
fn an_open_waiting_for_the_thaw_copy_of_a_file_unlinked_meanwhile_gets_the_copy() {
    let (t, spawn) = setup_deferred();
    listed(&t, &[]);
    let (o, _) = frozen_file(&t, b"first");
    let (done, rx) = answer();
    open_fh(&t.fs, o, true, false, done);
    pending(&rx);
    op(|d| t.fs.unlink(ROOT, b"o", false, d)).unwrap();
    assert_eq!(spawn.run_all(), 1);
    let fh = now(&rx).unwrap();
    t.fs.write(fh, 0, b"F").unwrap();
    let (done, read) = answer();
    t.fs.read(o, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"First");
    t.fs.release(fh);
    t.fs.forget(o, u64::MAX);
    assert!(t.fs.take_due(true).is_empty(), "no name to journal");
    assert_eq!(staged_files(&t), 0, "the frozen file and the copy are gone");
}

#[test]
fn a_copy_that_panics_fails_its_open_and_is_made_again() {
    let (t, spawn) = setup_deferred();
    listed(&t, &[]);
    let (o, _) = frozen_file(&t, b"first");
    t.fs.set_fault(crate::fs::Fault::Run);
    let (done, rx) = answer();
    open_fh(&t.fs, o, true, false, done);
    assert_eq!(spawn.run_all(), 1);
    assert_eq!(now(&rx), Err(libc::EIO));
    t.fs.set_fault(crate::fs::Fault::None);
    let (done, rx) = answer();
    open_fh(&t.fs, o, true, false, done);
    pending(&rx);
    assert_eq!(spawn.run_all(), 1, "the failed copy is gone");
    now(&rx).unwrap();
}

#[test]
fn a_panic_while_a_copy_ends_drops_its_waiters_and_the_copy() {
    let (t, spawn) = setup_deferred();
    listed(&t, &[]);
    let (o, _) = frozen_file(&t, b"first");
    t.fs.set_fault(crate::fs::Fault::Done);
    let (done, rx) = answer();
    open_fh(&t.fs, o, true, false, done);
    assert_eq!(spawn.run_all(), 1);
    // Dropped unanswered: fuser answers such a request with EIO.
    assert!(matches!(
        rx.recv_timeout(Duration::from_secs(1)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    ));
    t.fs.set_fault(crate::fs::Fault::None);
    let (done, rx) = answer();
    open_fh(&t.fs, o, true, false, done);
    pending(&rx);
    assert_eq!(spawn.run_all(), 1, "the copy is made again");
    now(&rx).unwrap();
}

#[test]
fn the_copy_thread_outlives_a_panicking_job() {
    let copies = crate::fs::CopyThread::new("acola-copy").unwrap();
    let (tx, rx) = channel();
    copies.spawn(Box::new(|| panic!("a copy failed")));
    copies.spawn(Box::new(move || tx.send(()).unwrap()));
    rx.recv_timeout(Duration::from_secs(1)).unwrap();
}

#[test]
fn directories_are_removed_only_when_empty() {
    let t = setup();
    listed(&t, &[(b"d", 20, Kind::Dir, 0)]);
    let d = ino(&t, ROOT, "d");
    let (done, rx) = answer();
    t.fs.unlink(ROOT, b"d", true, done);
    // The directory's own listing first.
    let req = req_of(&t.up.take(), "GETDIR");
    dir_reply(&t.fs, req, NodeRef(20), &[(b"f", 21, Kind::File, 1)]);
    assert_eq!(now(&rx), Err(libc::ENOTEMPTY));
    let (done, rx) = answer();
    t.fs.unlink(d, b"f", false, done);
    now(&rx).unwrap();
    let (done, rx) = answer();
    t.fs.unlink(ROOT, b"d", true, done);
    now(&rx).unwrap();
    assert_eq!(names(&t.up.take()), ["UNLINK", "RMDIR"]);
    assert_eq!(now(&lookup(&t.fs, ROOT, "d")).unwrap(), None);
}

#[test]
fn read_only_refuses_writes() {
    let t = setup_with(true);
    listed(&t, &[(b"f", 30, Kind::File, 1)]);
    let f = ino(&t, ROOT, "f");
    let (done, rx) = answer();
    t.fs.create(ROOT, b"x", 0o644, done);
    assert_eq!(now(&rx).map(|_| ()), Err(libc::EROFS));
    let (done, rx) = answer();
    open_fh(&t.fs, f, true, false, done);
    assert_eq!(now(&rx), Err(libc::EROFS));
    let (done, rx) = answer();
    t.fs.setattr(
        f,
        SetAttrs {
            mode: Some(0o600),
            ..SetAttrs::default()
        },
        done,
    );
    assert_eq!(now(&rx).map(|_| ()), Err(libc::EROFS));
    assert!(t.up.take().is_empty());
}

#[test]
fn hard_links_are_one_inode_and_paths_resolve() {
    let t = setup();
    listed(
        &t,
        &[
            (b"a", 40, Kind::File, 1),
            (b"b", 40, Kind::File, 1),
            (b"src", 41, Kind::Dir, 0),
        ],
    );
    assert_eq!(ino(&t, ROOT, "a"), ino(&t, ROOT, "b"));
    let src = ino(&t, ROOT, "src");
    let rx = lookup(&t.fs, src, "lib");
    let req = req_of(&t.up.take(), "GETDIR");
    dir_reply(&t.fs, req, NodeRef(41), &[(b"lib", 42, Kind::Dir, 0)]);
    now(&rx).unwrap();
    let path = t.fs.path_of(NodeRef(42)).unwrap();
    assert_eq!(path, [b"src".to_vec().into(), b"lib".to_vec().into()]);
    assert_eq!(t.fs.path_of(NodeRef(2)).unwrap(), Vec::<Box<[u8]>>::new());
}

fn attr_of(t: &T, ino: u64) -> Attr {
    t.fs.getattr(ino).unwrap()
}

#[test]
fn nlink_is_the_objects_count() {
    let t = setup();
    // A file with three names on the client, two of them in this directory.
    let rx = lookup(&t.fs, ROOT, "x");
    let req = req_of(&t.up.take(), "GETDIR");
    let linked = WireAttr {
        nlink: 3,
        ..attr(Kind::File, 1)
    };
    let entries = [&b"a"[..], b"b"]
        .map(|name| Entry {
            name,
            node: NodeRef(40),
            attr: linked.clone(),
        })
        .to_vec();
    dir_entries(&t.fs, Some(req), NodeRef(2), entries);
    now(&rx).unwrap();
    assert_eq!(attr_of(&t, ino(&t, ROOT, "a")).nlink, 3);
    let root = attr_of(&t, ROOT).nlink;

    let (f, fh) = write_file(&t, "f", b"x");
    assert_eq!(attr_of(&t, f).nlink, 1);
    op(|d| t.fs.link(f, ROOT, b"g", d)).unwrap();
    assert_eq!(attr_of(&t, f).nlink, 2);
    op(|d| t.fs.unlink(ROOT, b"f", false, d)).unwrap();
    assert_eq!(attr_of(&t, f).nlink, 1);
    // Still open after its last name goes.
    op(|d| t.fs.unlink(ROOT, b"g", false, d)).unwrap();
    assert_eq!(attr_of(&t, f).nlink, 0);
    t.fs.release(fh);

    // A directory: `.`, its name and its subdirectories' `..`.
    let d = op(|done| t.fs.mkdir(ROOT, b"d", 0o755, done)).unwrap().ino;
    assert_eq!(
        (attr_of(&t, d).nlink, attr_of(&t, ROOT).nlink),
        (2, root + 1)
    );
    let e = op(|done| t.fs.mkdir(d, b"e", 0o755, done)).unwrap().ino;
    assert_eq!((attr_of(&t, d).nlink, attr_of(&t, e).nlink), (3, 2));
    op(|done| t.fs.rename(d, b"e", ROOT, b"e", 0, done)).unwrap();
    assert_eq!(attr_of(&t, d).nlink, 2);
    assert_eq!(attr_of(&t, ROOT).nlink, root + 2);
    op(|done| t.fs.unlink(ROOT, b"e", true, done)).unwrap();
    assert_eq!(attr_of(&t, ROOT).nlink, root + 1);
}

#[test]
fn names_longer_than_name_max_are_refused() {
    let t = setup();
    listed(&t, &[(b"f", 40, Kind::File, 1)]);
    let f = ino(&t, ROOT, "f");
    let long = vec![b'a'; NAME_MAX + 1];
    let max = vec![b'a'; NAME_MAX];
    let too_long = Err(libc::ENAMETOOLONG);
    let lookup: Result<Option<Attr>, Errno> = op(|d| t.fs.lookup(ROOT, &long, d));
    assert_eq!(lookup.map(drop), too_long);
    assert_eq!(
        op(|d| t.fs.create(ROOT, &long, 0o644, d)).map(drop),
        too_long
    );
    assert_eq!(
        op(|d| t.fs.mkdir(ROOT, &long, 0o755, d)).map(drop),
        too_long
    );
    assert_eq!(
        op(|d| t.fs.symlink(ROOT, &long, b"f", d)).map(drop),
        too_long
    );
    assert_eq!(op(|d| t.fs.link(f, ROOT, &long, d)).map(drop), too_long);
    assert_eq!(op(|d| t.fs.unlink(ROOT, &long, false, d)), too_long);
    assert_eq!(op(|d| t.fs.rename(ROOT, b"f", ROOT, &long, 0, d)), too_long);
    assert!(t.up.take().is_empty());
    op(|d| t.fs.rename(ROOT, b"f", ROOT, &max, 0, d)).unwrap();
}

#[test]
fn link_unlink_and_rename_change_the_ctime() {
    let t = setup();
    listed(&t, &[(b"f", 40, Kind::File, 1)]);
    let f = ino(&t, ROOT, "f");
    let mut last = attr_of(&t, f).ctime;
    // Each change a clock tick apart.
    let tick = || std::thread::sleep(Duration::from_millis(2));
    tick();
    let mut changed = |what: &str| {
        let c = attr_of(&t, f).ctime;
        assert!(c > last, "{what}");
        last = c;
        tick();
    };
    op(|d| t.fs.rename(ROOT, b"f", ROOT, b"g", 0, d)).unwrap();
    changed("rename");
    op(|d| t.fs.link(f, ROOT, b"h", d)).unwrap();
    changed("link");
    op(|d| t.fs.unlink(ROOT, b"g", false, d)).unwrap();
    changed("unlink");
}

#[test]
fn atime_is_kept() {
    let t = setup();
    listed(&t, &[(b"f", 40, Kind::File, 1)]);
    let f = ino(&t, ROOT, "f");
    let set = SetAttrs {
        atime: Some(1_000_000_000_000_000_000),
        ..SetAttrs::default()
    };
    let a = op(|d| t.fs.setattr(f, set, d)).unwrap();
    assert_eq!((a.atime, a.mtime), (1_000_000_000_000_000_000, 1_000));
    assert_eq!(attr_of(&t, f).atime, 1_000_000_000_000_000_000);
}

/// A truncation changes the mtime even without a write, also of an empty file (`: > stamp`),
/// and the client gets it.
#[test]
fn a_truncation_sets_the_mtime() {
    let t = setup();
    let entries = [(&b"s"[..], 40, Kind::File, 3), (b"o", 41, Kind::File, 0)];
    listed(&t, &entries);
    let s = ino(&t, ROOT, "s");
    let set = SetAttrs {
        size: Some(0),
        ..SetAttrs::default()
    };
    let a = op(|d| t.fs.setattr(s, set, d)).unwrap();
    assert!(a.mtime > 1_000);
    let o = ino(&t, ROOT, "o");
    let fh = op(|d| t.fs.open(o, true, true, false, d)).unwrap().fh;
    t.fs.release(fh);
    let b = attr_of(&t, o);
    assert!(b.mtime > 1_000);
    uploads(&t);
    let sent: Vec<_> = (t.up.take().iter())
        .filter_map(|(ty, b)| match RemoteMsg::decode(*ty, b).unwrap() {
            RemoteMsg::SetAttr(m) => m.mtime,
            _ => None,
        })
        .collect();
    assert!(sent.contains(&a.mtime) && sent.contains(&b.mtime));
    // A time given with the size is kept.
    let set = SetAttrs {
        size: Some(0),
        mtime: Some(5),
        ..SetAttrs::default()
    };
    assert_eq!(op(|d| t.fs.setattr(s, set, d)).unwrap().mtime, 5);
}

#[test]
fn a_push_racing_a_getdir_completes_the_listing_once() {
    let t = setup();
    listed(&t, &[(b"d", 10, Kind::Dir, 0)]);
    let d = ino(&t, ROOT, "d");
    let rx = lookup(&t.fs, d, "f");
    let req = req_of(&t.up.take(), "GETDIR");
    dir_page(&t.fs, None, NodeRef(10), &[(b"f", 11, Kind::File, 3)]);
    assert_eq!(now(&rx).unwrap().unwrap().size, 3);
    // The answer arrives after the push: nothing changes, nobody is answered twice.
    dir_reply(
        &t.fs,
        req,
        NodeRef(10),
        &[(b"f", 11, Kind::File, 3), (b"g", 12, Kind::File, 1)],
    );
    assert!(rx.try_recv().is_err());
    assert_eq!(now(&lookup(&t.fs, d, "g")).unwrap(), None);
    assert!(t.up.take().is_empty());
    let s = t.fs.stats();
    assert_eq!((s.dir_pages, s.dir_pushed, s.dir_ahead), (1, 1, 0));
}

/// Page `page` of `dir`'s listing at `version`, answering `req` or pushed.
fn page_of(
    t: &T,
    req: Option<u64>,
    version: u64,
    page: u32,
    last: bool,
    name: &'static [u8],
    node: u64,
) {
    t.fs.on_msg(&LocalMsg::Dir(Dir {
        req,
        dir: NodeRef(10),
        version,
        page,
        last,
        entries: vec![Entry {
            name,
            node: NodeRef(node),
            attr: attr(Kind::File, 1),
        }],
    }));
}

#[test]
fn pages_of_another_version_are_not_mixed_into_a_listing() {
    let t = setup();
    listed(&t, &[(b"d", 10, Kind::Dir, 0)]);
    let d = ino(&t, ROOT, "d");
    // A push's first page, then the build asks: the answer is of a newer version.
    page_of(&t, None, 1, 0, false, b"a", 11);
    let rx = lookup(&t.fs, d, "z");
    let req = req_of(&t.up.take(), "GETDIR");
    page_of(&t, Some(req), 2, 0, false, b"b", 12);
    // The push's last page, of the old version, is not taken.
    page_of(&t, None, 1, 1, true, b"y", 13);
    pending(&rx);
    page_of(&t, Some(req), 2, 1, true, b"z", 14);
    assert!(now(&rx).unwrap().is_some());
    // Only the answer's entries: `a` came with the old version.
    assert_eq!(now(&lookup(&t.fs, d, "a")).unwrap(), None);
    assert!(now(&lookup(&t.fs, d, "b")).unwrap().is_some());
    assert!(t.up.take().is_empty());
    // `a`'s node no longer has the name of the dropped page.
    assert_eq!(t.fs.path_of(NodeRef(11)), None);
    assert_eq!(
        t.fs.path_of(NodeRef(12)),
        Some(vec![b"d".to_vec().into(), b"b".to_vec().into()])
    );
}

#[test]
fn a_listing_pushed_ahead_needs_no_request() {
    let t = setup();
    listed(&t, &[(b"d", 10, Kind::Dir, 0)]);
    dir_page(&t.fs, None, NodeRef(10), &[(b"f", 11, Kind::File, 3)]);
    let d = ino(&t, ROOT, "d");
    assert!(now(&lookup(&t.fs, d, "f")).unwrap().is_some());
    assert!(t.up.take().is_empty());
    let s = t.fs.stats();
    assert_eq!((s.dir_requests, s.dir_pushed, s.dir_ahead), (1, 1, 1));
}

// ---- 7.9 file push ----

/// Pushed DATA for `node` at `version`: offset, eof and bytes.
fn push(t: &T, node: u64, version: u64, offset: u64, eof: bool, bytes: &[u8]) {
    data_msg(t, None, node, version, offset, eof, bytes);
}

fn read_all(t: &T, ino: u64) -> Result<Vec<u8>, Errno> {
    op(|done| t.fs.read(ino, 0, CHUNK as u32, done))
}

#[test]
fn a_pushed_file_is_read_without_a_request() {
    let t = setup();
    listed(&t, &[(b"Kconfig", 20, Kind::File, 5)]);
    push(&t, 20, 1_000, 0, true, b"hello");
    let f = ino(&t, ROOT, "Kconfig");
    assert_eq!(read_all(&t, f).unwrap(), b"hello");
    assert_eq!(read_all(&t, f).unwrap(), b"hello");
    assert!(t.up.take().is_empty(), "nothing asked");
    let s = t.fs.stats();
    assert_eq!(
        (
            s.push_files,
            s.push_bytes,
            s.push_read,
            s.push_dropped(),
            s.read_requests
        ),
        (1, 5, 1, 0, 0)
    );
}

#[test]
fn a_push_answers_a_reader_waiting_for_its_read() {
    let t = setup();
    listed(&t, &[(b"f", 21, Kind::File, 3)]);
    let f = ino(&t, ROOT, "f");
    let (done, rx) = answer();
    t.fs.read(f, 0, CHUNK as u32, done);
    let req = req_of(&t.up.take(), "READ");
    pending(&rx);
    push(&t, 21, 1_000, 0, true, b"abc");
    assert_eq!(now(&rx).unwrap(), b"abc");
    // The answer that follows changes nothing.
    data(&t, req, 21, 0, true, b"abc");
    assert_eq!(read_all(&t, f).unwrap(), b"abc");
    assert!(t.up.take().is_empty());
}

#[test]
fn pushes_that_do_not_fit_are_dropped() {
    let t = setup();
    listed(
        &t,
        &[
            (b"a", 22, Kind::File, 3),
            (b"big", 23, Kind::File, CHUNK + 1),
            (b"d", 24, Kind::Dir, 0),
        ],
    );
    // Another version, another size, a piece of a file, not a file, an unknown node.
    push(&t, 22, 2_000, 0, true, b"abc");
    push(&t, 22, 1_000, 0, true, b"ab");
    push(&t, 23, 1_000, 0, false, &vec![0; CHUNK as usize]);
    push(&t, 24, 1_000, 0, true, b"x");
    push(&t, 99, 1_000, 0, true, b"x");
    let s = t.fs.stats();
    assert_eq!((s.push_dropped(), s.push_files), (5, 0));
    assert_eq!(
        (
            s.dropped(Dropped::Stale),
            s.dropped(Dropped::NotFile),
            s.dropped(Dropped::Unlisted)
        ),
        (3, 1, 1)
    );
    // Read on demand.
    let a = ino(&t, ROOT, "a");
    let (done, rx) = answer();
    t.fs.read(a, 0, 3, done);
    let req = req_of(&t.up.take(), "READ");
    data(&t, req, 22, 0, true, b"abc");
    assert_eq!(now(&rx).unwrap(), b"abc");
    assert_eq!(t.fs.stats().push_read, 0);
}

#[test]
fn every_drop_reason_has_its_own_counter() {
    for (i, why) in Dropped::ALL.iter().enumerate() {
        assert_eq!(*why as usize, i, "{why:?}");
    }
}

#[test]
fn pushes_dropped_after_a_read_or_a_write_say_so() {
    let t = setup();
    listed(&t, &[(b"a", 28, Kind::File, 3), (b"b", 29, Kind::File, 3)]);
    // `a` is read on demand before its push arrives.
    let a = ino(&t, ROOT, "a");
    let (done, rx) = answer();
    t.fs.read(a, 0, 3, done);
    let req = req_of(&t.up.take(), "READ");
    data(&t, req, 28, 0, true, b"abc");
    assert_eq!(now(&rx).unwrap(), b"abc");
    push(&t, 28, 1_000, 0, true, b"abc");
    // `b` is truncated by the build before its push arrives.
    let b = ino(&t, ROOT, "b");
    let set = SetAttrs {
        size: Some(0),
        ..SetAttrs::default()
    };
    op(|d| t.fs.setattr(b, set, d)).unwrap();
    push(&t, 29, 1_000, 0, true, b"abc");
    let s = t.fs.stats();
    assert_eq!(
        (
            s.push_dropped(),
            s.dropped(Dropped::Held),
            s.dropped(Dropped::Written)
        ),
        (2, 1, 1)
    );
    assert_eq!(read_all(&t, b).unwrap(), b"");
}

#[test]
fn pushes_fill_the_store_and_a_read_evicts_the_oldest_unread() {
    let t = setup_store(false, 2 * CHUNK);
    let size = CHUNK;
    listed(
        &t,
        &[
            (b"a", 25, Kind::File, size),
            (b"b", 26, Kind::File, size),
            (b"c", 27, Kind::File, size),
        ],
    );
    let bytes = vec![7; size as usize];
    for node in [25, 26, 27] {
        push(&t, node, 1_000, 0, true, &bytes);
    }
    let s = t.fs.stats();
    assert_eq!(
        (s.push_files, s.dropped(Dropped::Full), s.store_size),
        (2, 1, 2 * CHUNK)
    );
    // `c` was dropped: read on demand, it evicts `a`, the oldest unread push, not `b`.
    let c = ino(&t, ROOT, "c");
    let (done, rx) = answer();
    t.fs.read(c, 0, CHUNK as u32, done);
    let req = req_of(&t.up.take(), "READ");
    data(&t, req, 27, 0, true, &bytes);
    assert_eq!(now(&rx).unwrap().len(), size as usize);
    assert_eq!(
        read_all(&t, ino(&t, ROOT, "b")).unwrap().len(),
        size as usize
    );
    assert!(t.up.take().is_empty(), "b read from the store");
    let s = t.fs.stats();
    assert_eq!((s.push_read, s.push_evicted), (1, 1));
    let (done, _rx) = answer();
    t.fs.read(ino(&t, ROOT, "a"), 0, 1, done);
    req_of(&t.up.take(), "READ");
}

// fuse-no-open: the kernel opens files itself and writes with handle 0.

fn write_ino(
    t: &T,
    ino: u64,
    offset: u64,
    append: bool,
    data: &[u8],
) -> Receiver<Result<u32, Errno>> {
    let (done, rx) = answer();
    t.fs.write_ino(ino, offset, append, data, done);
    rx
}

fn truncate(t: &T, ino: u64) {
    let set = SetAttrs {
        size: Some(0),
        ..SetAttrs::default()
    };
    op(|d| t.fs.setattr(ino, set, d)).unwrap();
}

fn staged_files(t: &T) -> usize {
    std::fs::read_dir(t.staging.dir()).unwrap().count()
}

#[test]
fn a_write_without_a_handle_copies_local_content_up_once() {
    let t = setup();
    listed(&t, &[(b"f", 12, Kind::File, 5)]);
    let f = ino(&t, ROOT, "f");
    let rx = write_ino(&t, f, 0, false, b"XY");
    let req = req_of(&t.up.take(), "READ");
    pending(&rx);
    data(&t, req, 12, 0, true, b"abcde");
    assert_eq!(now(&rx), Ok(2));
    assert_eq!(now(&write_ino(&t, f, 2, false, b"Z")), Ok(1));
    assert!(t.up.take().is_empty(), "copied once");
    let (done, read) = answer();
    t.fs.read(f, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"XYZde");
}

#[test]
fn a_truncation_then_writes_without_a_handle_fetch_nothing() {
    // `cp` onto an existing file: the kernel truncates with SETATTR, then writes.
    let t = setup();
    listed(&t, &[(b"f", 12, Kind::File, 4000)]);
    let f = ino(&t, ROOT, "f");
    truncate(&t, f);
    assert_eq!(now(&write_ino(&t, f, 0, false, b"new")), Ok(3));
    assert!(t.up.take().is_empty(), "none of the old content");
    let (done, read) = answer();
    t.fs.read(f, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"new");
    uploads(&t);
    assert_eq!(t.fs.stats().upload_bytes, 3);
}

#[test]
fn a_file_written_without_a_handle_is_journaled_after_its_last_write() {
    let t = setup();
    listed(&t, &[(b"f", 12, Kind::File, 0)]);
    let f = ino(&t, ROOT, "f");
    truncate(&t, f);
    // Instants around the writes, so no check depends on how long the runner sleeps.
    let delay = crate::fs::UPLOAD_DELAY;
    let first = Instant::now();
    now(&write_ino(&t, f, 0, false, b"a")).unwrap();
    let early = first + delay - Duration::from_millis(1);
    assert!(
        t.fs.take_due_at(early, false).is_empty(),
        "written just now"
    );
    std::thread::sleep(Duration::from_millis(80));
    let before = Instant::now();
    now(&write_ino(&t, f, 1, false, b"b")).unwrap();
    let after = Instant::now();
    // Over the delay after the first write, under it after the last: not due yet.
    assert!(
        t.fs.take_due_at(before + delay - Duration::from_millis(1), false)
            .is_empty(),
        "the delay runs from the last write"
    );
    assert_eq!(t.fs.take_due_at(after + delay, false).len(), 1);
}

#[test]
fn an_append_at_a_stale_size_goes_to_the_end_and_invalidates() {
    let t = setup();
    let (tx, invals) = channel();
    t.fs.set_inval(tx);
    listed(&t, &[(b"f", 12, Kind::File, 0)]);
    let f = ino(&t, ROOT, "f");
    // Listed empty, written locally since: the kernel appends at 0.
    let rx = write_ino(&t, f, 0, true, b"x");
    data(&t, req_of(&t.up.take(), "READ"), 12, 0, true, b"abcde");
    assert_eq!(now(&rx), Ok(1));
    // Once for the size the copy-up found, once for the append.
    let drop = Inval {
        ino: f,
        torn: false,
    };
    assert_eq!(invals.try_iter().collect::<Vec<_>>(), [drop, drop]);
    // At the right size: nothing to drop.
    assert_eq!(now(&write_ino(&t, f, 6, true, b"y")), Ok(1));
    assert!(invals.try_recv().is_err());
    // A plain write at an offset inside the file is no append.
    assert_eq!(now(&write_ino(&t, f, 0, false, b"A")), Ok(1));
    assert!(invals.try_recv().is_err());
    let (done, read) = answer();
    t.fs.read(f, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"Abcdexy");
}

#[test]
fn a_file_without_names_keeps_its_content_until_the_kernel_forgets_it() {
    let t = setup();
    listed(&t, &[]);
    // Made by the build, written through the kernel's own open of it.
    let (o, fh) = write_file(&t, "o", b"data");
    t.fs.release(fh);
    assert_eq!(now(&write_ino(&t, o, 4, false, b"+")), Ok(1));
    op(|d| t.fs.unlink(ROOT, b"o", false, d)).unwrap();
    assert_eq!(staged_files(&t), 1, "the kernel still holds it");
    assert_eq!(now(&write_ino(&t, o, 5, false, b"!")), Ok(1));
    let (done, read) = answer();
    t.fs.read(o, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"data+!");
    // CREATE's entry is the only lookup.
    t.fs.forget(o, 1);
    assert_eq!(staged_files(&t), 0);
    uploads(&t);
    assert_eq!(t.fs.stats().upload_bytes, 0, "never journaled");
}

#[test]
fn every_entry_counts_a_lookup_until_forgotten() {
    let t = setup();
    listed(&t, &[]);
    let (o, fh) = write_file(&t, "o", b"x");
    t.fs.release(fh);
    // Two more entries.
    assert_eq!(ino(&t, ROOT, "o"), o);
    assert_eq!(ino(&t, ROOT, "o"), o);
    op(|d| t.fs.unlink(ROOT, b"o", false, d)).unwrap();
    t.fs.forget(o, 2);
    assert_eq!(staged_files(&t), 1, "one lookup left");
    t.fs.forget(o, 1);
    assert_eq!(staged_files(&t), 0);
}

#[test]
fn a_file_created_where_the_kernel_opens_files_itself_has_no_handle() {
    let t = setup();
    t.fs.set_no_open(true);
    listed(&t, &[]);
    let (done, rx) = answer();
    t.fs.create(ROOT, b"o", 0o644, done);
    let (a, fh) = now(&rx).unwrap();
    assert_eq!(fh, 0, "no RELEASE would come for it");
    let delay = crate::fs::UPLOAD_DELAY;
    let before = Instant::now();
    assert_eq!(now(&write_ino(&t, a.ino, 0, false, b"x")), Ok(1));
    let after = Instant::now();
    let early = before + delay - Duration::from_millis(1);
    assert!(
        t.fs.take_due_at(early, false).is_empty(),
        "written just now"
    );
    assert_eq!(
        t.fs.take_due_at(after + delay, false).len(),
        1,
        "journaled after the last write"
    );
}

// ---- pull-files: the pull through the file system ----

/// A pull's round trips are the requests the file system sends to the client.
#[test]
fn replay_counts_the_requests_to_the_client() {
    use crate::pull::Client as _;
    let t = setup();
    let stopped = || false;
    let client = crate::replay::Replay::new(&t.fs, &stopped);
    assert_eq!(client.requests(), 0);
    let _rx = lookup(&t.fs, ROOT, "x");
    req_of(&t.up.take(), "GETDIR");
    assert_eq!(client.requests(), 1);
}

#[test]
fn a_pull_comes_back_as_results_and_goes_when_the_build_removes_it() {
    pull_through_the_file_system(false);
    pull_through_the_file_system(true);
}

fn pull_through_the_file_system(no_open: bool) {
    use std::os::unix::fs::PermissionsExt;
    let t = setup();
    t.fs.set_no_open(no_open);
    listed(&t, &[(b"target", 3, Kind::Dir, 0)]);
    dir_page(&t.fs, None, NodeRef(3), &[]);
    let work = tempfile::tempdir().unwrap();
    let app = work.path().join("upper/target/debug/app");
    std::fs::create_dir_all(app.parent().unwrap()).unwrap();
    std::fs::write(&app, b"elf").unwrap();
    std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o755)).unwrap();
    let c = acola_tools::Config::parse(r#"pull_files = ["target/debug/app"]"#).unwrap();
    let rules = acola_tools::PullRules::new(&["target".into()], &c.pull_files.pulls).unwrap();
    let stopped = || false;
    let pull = || {
        let mut client = crate::replay::Replay::new(&t.fs, &stopped);
        crate::pull::pull(work.path(), &rules, &[], &mut client, &mut |w| {
            panic!("{w}")
        })
    };

    let n = pull();
    // `target` is listed: nothing asked of the client.
    assert_eq!((n.sent, n.bytes, n.round_trips), (1, 3, 0));
    uploads(&t);
    let sent = names(&t.up.take());
    for m in ["MKDIR", "CREATE", "CLOSE_WRITE"] {
        assert!(sent.contains(&m), "{sent:?}");
    }
    assert_eq!(
        t.up.wdata
            .lock()
            .unwrap()
            .iter()
            .map(|w| w.2)
            .sum::<usize>(),
        3
    );
    let target = ino(&t, ROOT, "target");
    let debug = ino(&t, target, "debug");
    let a = now(&lookup(&t.fs, debug, "app")).unwrap().unwrap();
    assert_eq!((a.size, a.mode & 0o777), (3, 0o755));
    assert_eq!(
        a.mtime,
        acola_proto::wire_time(std::fs::metadata(&app).unwrap().modified().unwrap())
    );

    // Unchanged: nothing goes.
    let n = pull();
    assert_eq!((n.sent, n.unchanged), (0, 1));
    assert!(t.up.take().is_empty());

    // Removed on the host: removed here, with the directory it leaves empty.
    std::fs::remove_file(&app).unwrap();
    let n = pull();
    assert_eq!(n.removed, 1);
    assert_eq!(now(&lookup(&t.fs, target, "debug")).unwrap(), None);
}

/// The copy-back of a file whose old version has another name here: that name keeps its content.
#[test]
fn a_copy_back_leaves_other_hard_links_alone() {
    use crate::overlay::{Client as _, Disk as _};
    let t = setup();
    listed(&t, &[(b"d", 10, Kind::Dir, 0)]);
    dir_page(&t.fs, None, NodeRef(10), &[]);
    let work = tempfile::tempdir().unwrap();
    let stopped = || false;
    let mut c = crate::replay::Replay::new(&t.fs, &stopped);
    let put = |c: &mut crate::replay::Replay, rel: &[u8], data: &[u8]| {
        let p = work.path().join("f");
        std::fs::write(&p, data).unwrap();
        let meta = crate::overlay::RealDisk.meta(&p).unwrap().unwrap();
        let p = crate::hostfile::HostFile::new(work.path(), b"f");
        c.put(rel, &p, &meta).unwrap();
    };
    put(&mut c, b"d/a", b"old");
    c.link(b"d/b", b"d/a").unwrap();
    put(&mut c, b"d/a", b"newer");
    let d = ino(&t, ROOT, "d");
    let at = |n: &str| now(&lookup(&t.fs, d, n)).unwrap().unwrap();
    assert_eq!((at("a").size, at("a").nlink), (5, 1));
    assert_eq!((at("b").size, at("b").nlink), (3, 1));
    let sent = names(&t.up.take());
    assert!(
        sent.contains(&"RENAME") && !sent.contains(&"UNLINK"),
        "{sent:?}"
    );
    // The other name is a new file too: on the client both are one until the first is there.
    let b = at("b").ino;
    put(&mut c, b"d/b", b"second");
    assert_eq!(at("b").size, 6);
    assert_ne!(at("b").ino, b);
}

/// The bases of what a removed directory held come from the listings held, at any depth, and
/// asking for them sends nothing.
#[test]
fn what_is_known_below_a_directory_has_its_base() {
    use crate::overlay::{Base, Client as _};
    let t = setup();
    listed(&t, &[(b"d", 10, Kind::Dir, 0), (b"e", 11, Kind::File, 1)]);
    let below = [(&b"sub"[..], 12, Kind::Dir, 0), (b"f", 13, Kind::File, 4)];
    dir_page(&t.fs, None, NodeRef(10), &below);
    dir_page(&t.fs, None, NodeRef(12), &[(b"g", 14, Kind::File, 5)]);
    t.up.take();
    let mut got = t.fs.known_below(b"d");
    got.sort_by(|a, b| a.0.cmp(&b.0));
    let names: Vec<_> = got.iter().map(|(rel, _)| &rel[..]).collect();
    assert_eq!(names, [&b"d/f"[..], b"d/sub", b"d/sub/g"]);
    for (rel, base) in &got {
        assert_eq!(*base, t.fs.base_of(rel));
        assert!(matches!(base, Base::Present(_)));
    }
    assert!(t.fs.known_below(b"e").is_empty() && t.fs.known_below(b"none").is_empty());
    // The replay lists the same.
    let stopped = || false;
    let mut c = crate::replay::Replay::new(&t.fs, &stopped);
    let list = c.list(b"d/sub").unwrap();
    assert_eq!(
        (list.len(), &list[0].0[..], list[0].1.size),
        (1, &b"g"[..], 5)
    );
    assert!(t.up.take().is_empty());
}

/// Only the kernel's OPENDIR marks a directory listed by the build: a listing the client
/// pushed does not (freebsd-overlay G5).
#[test]
fn a_directory_counts_as_listed_once_the_kernel_opens_it() {
    let t = setup();
    listed(&t, &[(b"d", 10, Kind::Dir, 0), (b"e", 11, Kind::Dir, 0)]);
    dir_page(&t.fs, None, NodeRef(10), &[(b"f", 12, Kind::File, 1)]);
    assert!(!t.fs.opened_dir(b"d"), "pushed, not opened");
    let d = ino(&t, ROOT, "d");
    let (done, rx) = answer();
    t.fs.opendir(d, done);
    now(&rx).unwrap();
    assert!(t.fs.opened_dir(b"d"));
    assert!(!t.fs.opened_dir(b"e"));
    assert!(!t.fs.opened_dir(b"d/f"));
    assert!(!t.fs.opened_dir(b"nothing"));
}

/// The READs sent since the last call.
fn reads(t: &T) -> Vec<acola_proto::Read> {
    t.up.take()
        .into_iter()
        .filter_map(|(ty, body)| match RemoteMsg::decode(ty, &body).unwrap() {
            RemoteMsg::Read(r) => Some(r),
            _ => None,
        })
        .collect()
}

/// The reply to `r` of a file whose content is `content`, at `version`: one piece per chunk,
/// each cut into parts of at most `part` bytes, as a client with PACED_READS sends it.
fn parts(
    r: &acola_proto::Read,
    node: u64,
    version: u64,
    content: &[u8],
    part: usize,
) -> Vec<(u64, u64, u64, bool, Vec<u8>)> {
    let size = content.len() as u64;
    let end = if r.whole {
        size
    } else {
        (r.offset + r.length).min(size)
    };
    let mut out = vec![];
    let mut at = if r.whole { 0 } else { r.offset };
    while at < end {
        let chunk_end = ((at / CHUNK + 1) * CHUNK).min(end);
        let to = (at + part as u64).min(chunk_end);
        let bytes = content[at as usize..to as usize].to_vec();
        out.push((node, version, at, to == size, bytes));
        at = to;
    }
    out
}

fn send_part(
    t: &T,
    req: u64,
    (node, version, offset, eof, bytes): &(u64, u64, u64, bool, Vec<u8>),
) {
    data_at(t, req, *node, *version, *offset, *eof, bytes);
}

/// separate-flows 2.1: chunks of two replies arrive in parts, interleaved: each is built from
/// its parts. A part that does not follow the ones before is dropped, and its chunk with it.
#[test]
fn chunks_in_parts_of_two_interleaved_replies() {
    let t = setup();
    let size = CHUNK + 1000;
    listed(
        &t,
        &[
            (b"a", 20, Kind::File, size),
            (b"b", 21, Kind::File, size),
            (b"c", 22, Kind::File, 100_000),
        ],
    );
    let content =
        |seed: u8, n: u64| -> Vec<u8> { (0..n).map(|i| (i % 251) as u8 ^ seed).collect() };
    let (ca, cb, cc) = (content(1, size), content(2, size), content(3, 100_000));
    let read = |name: &str, n: u64| {
        let (done, rx) = answer();
        t.fs.read(ino(&t, ROOT, name), 0, n as u32, done);
        rx
    };
    let (ra, rb) = (read("a", size), read("b", size));
    let rs = reads(&t);
    assert_eq!(rs.len(), 2);
    let pa = parts(&rs[0], 20, 1_000, &ca, 40 << 10);
    let pb = parts(&rs[1], 21, 1_000, &cb, 24 << 10);
    assert!(pa.len() > 2 && pb.len() > 2);
    for i in 0..pa.len().max(pb.len()) {
        if let Some(p) = pa.get(i) {
            send_part(&t, rs[0].req, p);
        }
        if let Some(p) = pb.get(i) {
            send_part(&t, rs[1].req, p);
        }
    }
    assert_eq!(now(&ra).unwrap(), ca);
    assert_eq!(now(&rb).unwrap(), cb);

    // A part before the chunk's start: the chunk is dropped and its reader asks again.
    let rx = read("c", 100);
    let r = reads(&t).remove(0);
    let p = parts(&r, 22, 1_000, &cc, 16 << 10);
    send_part(&t, r.req, &p[1]);
    for q in &p {
        send_part(&t, r.req, q);
    }
    pending(&rx);
    let again = reads(&t).remove(0);
    for q in parts(&again, 22, 1_000, &cc, 16 << 10) {
        send_part(&t, again.req, &q);
    }
    assert_eq!(now(&rx).unwrap(), &cc[..100]);
}

/// separate-flows 2.1: a reply older than one that came before it on another lane does not
/// take the file back to its old version; the read it would have answered asks again.
#[test]
fn an_older_reply_after_a_newer_one_keeps_the_newer_version() {
    let t = setup();
    let size = 8 * CHUNK;
    listed(&t, &[(b"f", 23, Kind::File, size)]);
    let f = ino(&t, ROOT, "f");
    let (old, new) = (vec![1u8; size as usize], vec![2u8; size as usize]);
    let (done, first) = answer();
    t.fs.read(f, 0, 10, done);
    let r1 = reads(&t).remove(0);
    let (done, far) = answer();
    t.fs.read(f, 6 * CHUNK, 10, done);
    let r2 = reads(&t).remove(0);
    assert_eq!(r2.offset, 6 * CHUNK);
    for p in parts(&r2, 23, 2_000, &new, 64 << 10) {
        send_part(&t, r2.req, &p);
    }
    attr_reply(&t, 23, attr_at(Kind::File, size, 2_000));
    assert_eq!(now(&far).unwrap(), &new[..10]);
    for p in parts(&r1, 23, 1_000, &old, 64 << 10) {
        send_part(&t, r1.req, &p);
    }
    assert_eq!(t.fs.getattr(f).unwrap().ctime, 2_000);
    pending(&first);
    let r3 = reads(&t).remove(0);
    assert_eq!(r3.offset, 0);
    for p in parts(&r3, 23, 2_000, &new, 64 << 10) {
        send_part(&t, r3.req, &p);
    }
    assert_eq!(now(&first).unwrap(), &new[..10]);
}

/// separate-flows 2.1: a whole READ in parts that the client starts again at a new version
/// gives the new version.
#[test]
fn a_whole_read_in_parts_restarted_at_a_new_version() {
    let t = setup();
    listed(&t, &[(b"f", 24, Kind::File, 2)]);
    let f = ino(&t, ROOT, "f");
    let (done, rx) = answer();
    t.fs.open(f, true, false, true, done);
    let r = reads(&t).remove(0);
    assert!(r.whole);
    data_at(&t, r.req, 24, 1_000, 0, false, b"a");
    data_at(&t, r.req, 24, 2_000, 0, false, b"xy");
    pending(&rx);
    data_at(&t, r.req, 24, 2_000, 2, true, b"z");
    now(&rx).unwrap();
    let (done, read) = answer();
    t.fs.read(f, 0, 100, done);
    assert_eq!(now(&read).unwrap(), b"xyz");
}

/// separate-flows 2.1: after the local clock went back, a reply to a request sent once the
/// higher version was known brings the lower one.
#[test]
fn a_lower_version_asked_for_later_is_taken() {
    let t = setup();
    listed(&t, &[(b"f", 25, Kind::File, 5)]);
    let f = ino(&t, ROOT, "f");
    let (done, first) = answer();
    t.fs.read(f, 0, 10, done);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 25, 2_000, 0, true, b"hello");
    attr_reply(&t, 25, attr_at(Kind::File, 5, 2_000));
    assert_eq!(now(&first).unwrap(), b"hello");
    // Gone from the store (a test can't evict): the next read asks at the lower version.
    t.fs.forget_chunks_for_tests(f);
    let (done, rx) = answer();
    t.fs.read(f, 0, 10, done);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 25, 1_500, 0, true, b"world");
    // The same mtime: an edit would fail the read, as the kernel may hold the old content.
    let back = WireAttr {
        ctime: 1_500,
        ..attr_at(Kind::File, 5, 2_000)
    };
    attr_reply(&t, 25, back);
    assert_eq!(now(&rx).unwrap(), b"world");
    assert_eq!(t.fs.getattr(f).unwrap().ctime, 1_500);
}

// ---- files edited on the client during the session (native-protocol D10) ----

/// The attributes of an object of `size` bytes, last changed at `version`.
fn attr_at(kind: Kind, size: u64, version: u64) -> WireAttr<'static> {
    WireAttr {
        mtime: version as i64,
        ctime: version as i64,
        ..attr(kind, size)
    }
}

/// Answers the GETATTR sent, perhaps among other messages.
fn attr_reply(t: &T, node: u64, attr: WireAttr<'_>) {
    let mut sent = t.up.take();
    sent.retain(|m| names(std::slice::from_ref(m)) == ["GETATTR"]);
    let req = req_of(&sent, "GETATTR");
    t.fs.on_msg(&LocalMsg::Attr(AttrReply {
        req,
        node: NodeRef(node),
        attr,
    }));
}

fn read_at(t: &T, ino: u64, offset: u64, size: u32) -> Receiver<Result<Vec<u8>, Errno>> {
    let (done, rx) = answer();
    t.fs.read(ino, offset, size, done);
    rx
}

/// A listed file `f` of `size` bytes the kernel has looked up, and what is to be dropped.
fn looked_up(t: &T, size: u64) -> (u64, Receiver<Inval>) {
    let (tx, invals) = channel();
    t.fs.set_inval(tx);
    listed(t, &[(b"f", 30, Kind::File, size)]);
    (ino(t, ROOT, "f"), invals)
}

#[test]
fn a_file_that_grew_since_it_was_listed_is_not_read_cut_at_its_old_size() {
    let t = setup();
    let (f, invals) = looked_up(&t, 5);
    let first = read_at(&t, f, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 2_000, 0, true, b"hello world");
    // The new content waits for the attributes it belongs to.
    pending(&first);
    attr_reply(&t, 30, attr_at(Kind::File, 11, 2_000));
    // The kernel, and perhaps the reader, took the old size: no content rather than a cut one.
    assert_eq!(now(&first), Err(libc::EIO));
    let a = t.fs.getattr(f).unwrap();
    assert_eq!((a.size, a.mtime), (11, 2_000));
    assert_eq!(invals.try_recv(), Ok(Inval { ino: f, torn: true }));
    // Another try of the same reader fails too, also just after the kernel dropped the size.
    assert_eq!(now(&read_at(&t, f, 0, 4096)), Err(libc::EIO));
    t.fs.invalidated(f);
    assert_eq!(now(&read_at(&t, f, 0, 4096)), Err(libc::EIO));
    let long_ago = Instant::now() - Duration::from_secs(5);
    t.fs.invalidated_at(f, long_ago);
    assert_eq!(now(&read_at(&t, f, 0, 4096)).unwrap(), b"hello world");
    assert!(t.up.take().is_empty());
}

/// A large file's first chunk says nothing of the new size.
#[test]
fn a_large_file_that_grew_gets_its_size_before_its_content_is_read() {
    let t = setup();
    let (f, invals) = looked_up(&t, 2 * CHUNK);
    let first = read_at(&t, f, 0, 10);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 2_000, 0, false, &vec![2; CHUNK as usize]);
    attr_reply(&t, 30, attr_at(Kind::File, 3 * CHUNK, 2_000));
    assert_eq!(now(&first), Err(libc::EIO));
    assert_eq!(t.fs.getattr(f).unwrap().size, 3 * CHUNK);
    assert_eq!(invals.try_recv(), Ok(Inval { ino: f, torn: true }));
}

/// The size the kernel holds is right, and it has none of the old content.
#[test]
fn an_unread_file_edited_at_the_same_size_is_read_at_once() {
    let t = setup();
    let (f, invals) = looked_up(&t, 5);
    let rx = read_at(&t, f, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 2_000, 0, true, b"newer");
    attr_reply(&t, 30, attr_at(Kind::File, 5, 2_000));
    assert_eq!(now(&rx).unwrap(), b"newer");
    let torn = false;
    assert_eq!(invals.try_recv(), Ok(Inval { ino: f, torn }));
}

/// macOS's kernel fills the read up with zeros.
#[test]
fn a_file_that_shrank_is_not_read_at_its_old_size() {
    let t = setup();
    let (f, invals) = looked_up(&t, 5);
    let rx = read_at(&t, f, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 2_000, 0, true, b"new");
    attr_reply(&t, 30, attr_at(Kind::File, 3, 2_000));
    assert_eq!(now(&rx), Err(libc::EIO));
    assert_eq!(invals.try_recv(), Ok(Inval { ino: f, torn: true }));
}

#[test]
fn old_and_new_content_of_a_file_are_not_mixed() {
    let t = setup();
    let (f, invals) = looked_up(&t, 8 * CHUNK);
    let rx = read_at(&t, f, 0, 10);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 1_000, 0, false, &vec![1; CHUNK as usize]);
    assert_eq!(now(&rx).unwrap(), [1; 10]);
    t.up.take();
    let rx = read_at(&t, f, 6 * CHUNK, 10);
    let r = reads(&t).remove(0);
    let new = vec![2; CHUNK as usize];
    data_at(&t, r.req, 30, 2_000, 6 * CHUNK, false, &new);
    attr_reply(&t, 30, attr_at(Kind::File, 8 * CHUNK, 2_000));
    assert_eq!(now(&rx), Err(libc::EIO));
    assert_eq!(invals.try_recv(), Ok(Inval { ino: f, torn: true }));
}

/// A `chmod` moves the version, not the content.
#[test]
fn a_new_version_with_the_same_content_fails_no_read() {
    let t = setup();
    let (f, invals) = looked_up(&t, 5);
    let rx = read_at(&t, f, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 1_000, 0, true, b"hello");
    assert_eq!(now(&rx).unwrap(), b"hello");
    t.fs.forget_chunks_for_tests(f);
    let rx = read_at(&t, f, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 2_000, 0, true, b"hello");
    let same = WireAttr {
        mtime: 1_000,
        ..attr_at(Kind::File, 5, 2_000)
    };
    attr_reply(&t, 30, same);
    assert_eq!(now(&rx).unwrap(), b"hello");
    assert!(invals.try_recv().is_err());
}

/// The client applying the build's `chmod` and `touch` moves the version too.
#[test]
fn the_builds_own_mode_and_time_are_no_edit() {
    let t = setup();
    let (f, invals) = looked_up(&t, 5);
    let rx = read_at(&t, f, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 1_000, 0, true, b"hello");
    now(&rx).unwrap();
    let set = SetAttrs {
        mode: Some(0o755),
        size: None,
        atime: None,
        mtime: Some(5_000),
    };
    op(|done| t.fs.setattr(f, set, done)).unwrap();
    t.up.take();
    // The mode applied, the time not yet; then both.
    for (version, mtime) in [(2_000, 1_000), (3_000, 5_000)] {
        t.fs.forget_chunks_for_tests(f);
        let rx = read_at(&t, f, 0, 4096);
        let r = reads(&t).remove(0);
        data_at(&t, r.req, 30, version, 0, true, b"hello");
        let applied = WireAttr {
            mode: 0o755,
            mtime,
            ..attr_at(Kind::File, 5, version)
        };
        attr_reply(&t, 30, applied);
        assert_eq!(now(&rx).unwrap(), b"hello");
        let a = t.fs.getattr(f).unwrap();
        assert_eq!((a.mode, a.mtime), (0o755, 5_000));
    }
    assert!(invals.try_recv().is_err());
}

#[test]
fn what_the_client_applies_in_part_is_no_edit() {
    let t = setup();
    let (f, invals) = looked_up(&t, 5);
    let rx = read_at(&t, f, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 1_000, 0, true, b"hello");
    now(&rx).unwrap();
    let set = SetAttrs {
        mode: Some(0o4755),
        size: None,
        atime: None,
        mtime: Some(7_123_456_789),
    };
    op(|done| t.fs.setattr(f, set, done)).unwrap();
    t.fs.forget_chunks_for_tests(f);
    t.up.take();
    let rx = read_at(&t, f, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 2_000, 0, true, b"hello");
    let applied = WireAttr {
        // No set-id bits and whole seconds.
        mode: 0o755,
        mtime: 7_000_000_000,
        ..attr_at(Kind::File, 5, 2_000)
    };
    attr_reply(&t, 30, applied);
    assert_eq!(now(&rx).unwrap(), b"hello");
    let a = t.fs.getattr(f).unwrap();
    assert_eq!((a.mode, a.mtime), (0o4755, 7_123_456_789));
    assert!(invals.try_recv().is_err());
}

#[test]
fn the_builds_earlier_mode_and_time_do_not_replace_its_last() {
    let t = setup();
    let (f, invals) = looked_up(&t, 5);
    let rx = read_at(&t, f, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 1_000, 0, true, b"hello");
    now(&rx).unwrap();
    for (mode, mtime) in [(0o755, 5_000), (0o600, 6_000)] {
        let set = SetAttrs {
            mode: Some(mode),
            size: None,
            atime: None,
            mtime: Some(mtime),
        };
        op(|done| t.fs.setattr(f, set, done)).unwrap();
    }
    t.up.take();
    for (version, mode, mtime) in [(2_000, 0o755, 5_000), (3_000, 0o600, 6_000)] {
        t.fs.forget_chunks_for_tests(f);
        let rx = read_at(&t, f, 0, 4096);
        let r = reads(&t).remove(0);
        data_at(&t, r.req, 30, version, 0, true, b"hello");
        let applied = WireAttr {
            mode,
            mtime,
            ..attr_at(Kind::File, 5, version)
        };
        attr_reply(&t, 30, applied);
        assert_eq!(now(&rx).unwrap(), b"hello");
        let a = t.fs.getattr(f).unwrap();
        assert_eq!((a.mode, a.mtime), (0o600, 6_000));
    }
    assert!(invals.try_recv().is_err());
}

#[test]
fn a_file_whose_new_attributes_do_not_come_is_not_read_at_the_old_size() {
    let t = setup();
    let (f, _invals) = looked_up(&t, 5);
    let rx = read_at(&t, f, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 30, 2_000, 0, true, b"hello world");
    let req = req_of(&t.up.take(), "GETATTR");
    let errno = libc::EACCES as u32;
    t.fs.on_msg(&LocalMsg::Err(ErrReply { req, errno }));
    assert_eq!(now(&rx), Err(libc::EIO));
}

#[test]
fn what_was_listed_before_a_wait_is_listed_again() {
    let t = setup();
    let page = |req, dir, entries: &[(&'static [u8], u64, Kind, u64, u64)]| {
        let entries = entries
            .iter()
            .map(|&(name, node, kind, size, version)| Entry {
                name,
                node: NodeRef(node),
                attr: attr_at(kind, size, version),
            })
            .collect();
        dir_entries(&t.fs, req, NodeRef(dir), entries);
    };
    let root: [(&[u8], u64, Kind, u64, u64); 2] =
        [(b"d", 10, Kind::Dir, 0, 1), (b"f", 11, Kind::File, 5, 1)];
    page(None, 2, &root);
    page(None, 10, &[(b"gone", 12, Kind::File, 5, 1)]);
    push(&t, 11, 1, 0, true, b"hello");
    t.fs.relist();
    let sent = t.up.take();
    assert_eq!(names(&sent), ["GETATTR", "GETDIR", "GETDIR"]);
    for (ty, body) in &sent[1..] {
        let RemoteMsg::GetDir(g) = RemoteMsg::decode(*ty, body).unwrap() else {
            unreachable!()
        };
        assert_eq!(g.afresh, Some(true));
    }
    // Read before the wait ended, and still on its way.
    page(None, 2, &root);
    let rx = lookup(&t.fs, ROOT, "f");
    pending(&rx);
    page(
        Some(req_of(&sent[1..2], "GETDIR")),
        2,
        &[(b"d", 10, Kind::Dir, 0, 1), (b"f", 11, Kind::File, 11, 2)],
    );
    let f = now(&rx).unwrap().unwrap();
    assert_eq!(f.size, 11);
    // The directory listed before was asked for ahead of its use; one that fails is asked for
    // again when used, and no longer `afresh`: the build may have seen its files elsewhere.
    let d = ino(&t, ROOT, "d");
    t.up.take();
    let req = req_of(&sent[2..], "GETDIR");
    let errno = libc::ESTALE as u32;
    t.fs.on_msg(&LocalMsg::Err(ErrReply { req, errno }));
    let gone = lookup(&t.fs, d, "gone");
    let sent = t.up.take();
    let req = req_of(&sent, "GETDIR");
    let RemoteMsg::GetDir(g) = RemoteMsg::decode(sent[0].0, &sent[0].1).unwrap() else {
        unreachable!()
    };
    assert_eq!(g.afresh, None);
    page(Some(req), 10, &[(b"added", 13, Kind::File, 5, 2)]);
    assert_eq!(now(&gone).unwrap(), None);
    assert!(now(&lookup(&t.fs, d, "added")).unwrap().is_some());
    // The copy-back's base is what the build can see.
    let crate::overlay::Base::Present(base) = t.fs.base_of(b"f") else {
        panic!("no base");
    };
    assert_eq!(base.size, 11);
    let rx = read_at(&t, f.ino, 0, 4096);
    let r = reads(&t).remove(0);
    data_at(&t, r.req, 11, 2, 0, true, b"hello world");
    assert_eq!(now(&rx).unwrap(), b"hello world");
}

// ---- delta copy-back (delta-copy-back D3) ----

fn random(n: usize, seed: u64) -> Vec<u8> {
    acola_proto::fuzz::Rng(seed).bytes(n)
}

/// A 2 MiB output written and journaled with the client taking deltas: its CLOSE_WRITE, and
/// the output.
fn delta_output(t: &T) -> (acola_proto::CloseWrite, Vec<u8>) {
    t.fs.take_deltas(true);
    listed(t, &[]);
    let new = random(2 << 20, 2);
    let (_, fh) = write_file(t, "big", &new);
    t.fs.release(fh);
    uploads(t);
    let msgs = t.up.take();
    let cw = msgs
        .iter()
        .find_map(|(ty, b)| match RemoteMsg::decode(*ty, b).unwrap() {
            RemoteMsg::CloseWrite(c) => Some(c),
            _ => None,
        })
        .unwrap();
    (cw, new)
}

/// The client's answer: the signature of `old`.
fn sign(t: &T, content: u64, old: &[u8]) {
    let mut f = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut f, old).unwrap();
    let block = acola_local::delta::block_size(old.len() as u64);
    let sums = acola_local::delta::signature(&f, old.len() as u64, block, &|| false)
        .unwrap()
        .unwrap();
    t.fs.on_msg(&LocalMsg::Signature(acola_proto::Signature {
        content,
        size: old.len() as u64,
        block,
        sums: &sums,
    }));
}

/// The content the DELTA frames sent build from `old`, and their literal bytes.
fn rebuilt(t: &T, old: &[u8], size: usize) -> (Vec<u8>, usize) {
    let block = acola_local::delta::block_size(old.len() as u64);
    let mut out = vec![0; size];
    let mut literal = 0;
    for (ty, b) in t.up.take() {
        let RemoteMsg::Delta(d) = RemoteMsg::decode(ty, &b).unwrap() else {
            continue;
        };
        let mut at = d.offset as usize;
        for p in d.pieces {
            out[at..at + p.literal.len()].copy_from_slice(p.literal);
            at += p.literal.len();
            literal += p.literal.len();
            if p.blocks > 0 {
                let (from, len) =
                    acola_local::delta::span(old.len() as u64, block, p.block, p.blocks).unwrap();
                let (from, len) = (from as usize, len as usize);
                out[at..at + len].copy_from_slice(&old[from..from + len]);
                at += len;
            }
        }
    }
    (out, literal)
}

fn delta_end(t: &T, content: u64, refetch: bool) {
    t.fs.on_msg(&LocalMsg::DeltaEnd(acola_proto::DeltaEnd {
        content,
        refetch,
    }));
}

#[test]
fn a_signature_is_answered_with_a_delta() {
    let t = setup();
    let (cw, new) = delta_output(&t);
    assert_eq!(cw.delta, Some(true));
    // The client's file: the output with a block at the start and 1000 bytes in the middle
    // that it lacks, so its blocks match at shifted offsets.
    let mut old = new.clone();
    old.splice(0..0, random(5000, 3));
    old.drain(1_000_000..1_001_000);
    sign(&t, cw.content, &old);
    let (out, literal) = rebuilt(&t, &old, new.len());
    assert!(out == new);
    assert!(literal < 64 << 10, "{literal}");
    assert!(t.up.wdata.lock().unwrap().is_empty());
    assert!(!t.fs.results_done(), "waits for DELTA_END");
    delta_end(&t, cw.content, false);
    assert!(t.fs.results_done());
    let s = t.fs.stats();
    assert_eq!((s.delta_files, s.delta_bytes), (1, literal as u64));
    assert_eq!(s.delta_saved, (new.len() - literal) as u64);
    assert_eq!(s.upload_bytes, 0);
}

#[test]
fn a_refetch_sends_the_whole_file() {
    let t = setup();
    let (cw, new) = delta_output(&t);
    sign(&t, cw.content, &new);
    let (out, literal) = rebuilt(&t, &new, new.len());
    assert!(out == new);
    assert_eq!(literal, 0);
    delta_end(&t, cw.content, true);
    assert!(!t.fs.results_done());
    uploads(&t);
    assert_eq!(t.fs.stats().upload_bytes, 2 << 20);
    assert_eq!(t.fs.stats().delta_refetched, 1);
    assert!(t.fs.results_done());
}

#[test]
fn no_signature_sends_wdata() {
    let t = setup();
    let (cw, _) = delta_output(&t);
    t.fs.on_msg(&LocalMsg::Applied(Applied {
        seq: 0,
        errors: vec![],
        outputs: vec![],
        hashed: vec![HashAnswer {
            content: cw.content,
            have: false,
        }],
    }));
    // A late signature changes nothing.
    sign(&t, cw.content, &random(2 << 20, 2));
    uploads(&t);
    assert_eq!(t.fs.stats().upload_bytes, 2 << 20);
    assert_eq!(t.fs.stats().delta_files, 0);
    assert!(t.fs.results_done());
}

#[test]
fn a_signature_that_does_not_fit_sends_wdata() {
    let t = setup();
    let (cw, _) = delta_output(&t);
    t.fs.on_msg(&LocalMsg::Signature(acola_proto::Signature {
        content: cw.content,
        size: 2 << 20,
        block: 1024,
        sums: &[0; 20],
    }));
    assert!(t.up.take().is_empty());
    uploads(&t);
    assert_eq!(t.fs.stats().upload_bytes, 2 << 20);
    assert!(t.fs.results_done());
}

#[test]
fn no_delta_on_a_fast_link_or_without_the_feature() {
    let t = setup();
    *t.up.rate.lock().unwrap() = 1e9;
    let (cw, _) = delta_output(&t);
    assert_eq!(cw.delta, None);
    assert_eq!(t.fs.stats().delta_fast_link, 1);
    let t = setup();
    t.fs.take_deltas(true);
    t.fs.take_deltas(false);
    listed(&t, &[]);
    let (_, fh) = write_file(&t, "big", &random(2 << 20, 2));
    t.fs.release(fh);
    uploads(&t);
    let cw =
        t.up.take()
            .iter()
            .find_map(|(ty, b)| match RemoteMsg::decode(*ty, b).unwrap() {
                RemoteMsg::CloseWrite(c) => Some((c.hash.is_some(), c.delta)),
                _ => None,
            });
    assert_eq!(cw, Some((true, None)));
}

#[test]
fn a_delta_ended_before_its_scan_is_dropped() {
    // The client dropped the content (the build removed the file) while frames were on the way.
    let t = setup();
    let (cw, new) = delta_output(&t);
    t.up.queued.store(usize::MAX, Ordering::SeqCst);
    let fs = t.fs.clone();
    let c = cw.content;
    let scan = std::thread::spawn(move || {
        let mut f = tempfile::tempfile().unwrap();
        std::io::Write::write_all(&mut f, &new).unwrap();
        let block = acola_local::delta::block_size(new.len() as u64);
        let sums = acola_local::delta::signature(&f, new.len() as u64, block, &|| false)
            .unwrap()
            .unwrap();
        fs.on_msg(&LocalMsg::Signature(acola_proto::Signature {
            content: c,
            size: new.len() as u64,
            block,
            sums: &sums,
        }));
    });
    // The scan waits for room in the upload class; DELTA_END stops it.
    while !t.fs.lock().scanning(c) {
        std::thread::sleep(Duration::from_millis(1));
    }
    delta_end(&t, c, false);
    scan.join().unwrap();
    assert!(t.fs.results_done());
    assert_eq!(t.fs.stats().delta_files, 0);
    assert!(t.up.take().is_empty());
}

#[test]
fn a_delta_end_before_its_signature_ends_the_upload() {
    let t = setup();
    let (cw, new) = delta_output(&t);
    delta_end(&t, cw.content, false);
    assert!(t.fs.results_done());
    // The late signature finds nothing to scan.
    sign(&t, cw.content, &new);
    assert!(t.up.take().is_empty());
    assert!(t.fs.results_done());
}

/// Git indexes read by the build (change git-index).
mod git_index {
    use super::*;
    use crate::git_index::tests::{T as TIME, index};
    use crate::git_index::{INO, Index};
    use acola_proto::git_index::be32;

    fn entry(name: &'static [u8], node: u64, kind: Kind, size: u64, ctime: i64) -> Entry<'static> {
        Entry {
            name,
            node: NodeRef(node),
            attr: WireAttr {
                mtime: TIME,
                ctime,
                ..attr(kind, size)
            },
        }
    }

    /// A tree of `root`'s entries and a `.git/index` of `size` bytes, whose inode it gives.
    fn tree(t: &T, size: u64, mut root: Vec<Entry<'_>>) -> u64 {
        t.fs.match_git_indexes(true);
        root.push(entry(b".git", 3, Kind::Dir, 0, TIME));
        listed_entries(t, root);
        let git = ino(t, ROOT, ".git");
        let rx = lookup(&t.fs, git, "index");
        let req = req_of(&t.up.take(), "GETDIR");
        dir_reply(&t.fs, req, NodeRef(3), &[(b"index", 20, Kind::File, size)]);
        now(&rx).unwrap().unwrap().ino
    }

    fn read(t: &T, file: u64, offset: u64, len: u32) -> Receiver<Result<Vec<u8>, Errno>> {
        let (done, rx) = answer();
        t.fs.read(file, offset, len, done);
        rx
    }

    /// Answers every READ of the index with its part of `bytes`; returns how many.
    fn feed(t: &T, bytes: &[u8]) -> usize {
        let asked = reads(t);
        for r in &asked {
            for p in parts(r, r.node.0, 1_000, bytes, CHUNK as usize) {
                send_part(t, r.req, &p);
            }
        }
        asked.len()
    }

    /// Answers the listings asked for again with `now`'s, an error where it has none; returns how
    /// many.
    fn recheck<'a>(t: &T, now: impl Fn(u64) -> Option<Vec<Entry<'a>>>) -> usize {
        let asked = t.up.take();
        for (ty, body) in &asked {
            let RemoteMsg::GetDir(g) = RemoteMsg::decode(*ty, body).unwrap() else {
                panic!("a GETDIR")
            };
            match now(g.dir.0) {
                Some(entries) => dir_entries(&t.fs, Some(g.req), g.dir, entries),
                None => t.fs.on_msg(&LocalMsg::Err(ErrReply {
                    req: g.req,
                    errno: libc::EACCES as u32,
                })),
            }
        }
        asked.len()
    }

    /// The inode the index records for `path`.
    fn inode(index: &[u8], path: &str) -> u64 {
        let end = index.windows(path.len() + 1);
        let at = end
            .enumerate()
            .find(|(_, w)| w.strip_suffix(b"\0") == Some(path.as_bytes()));
        // The path of a version 2, SHA-1 entry follows its 62 bytes.
        be32(index, at.expect("an entry").0 - 62 + INO).into()
    }

    /// One round for the index, one for all the missing listings, then the entries of
    /// unchanged files carry the mount's inodes.
    #[test]
    fn served_with_the_mounts_inodes() {
        let t = setup();
        let bytes = index(
            &[("a", 10, 5), ("b", 11, 5), ("bad/x", 12, 5), ("d/c", 13, 5)],
            b"",
        );
        let root = || {
            vec![
                entry(b"a", 10, Kind::File, 5, TIME),
                // Edited since git last looked, its size and mtime kept.
                entry(b"b", 11, Kind::File, 5, TIME + 1),
                entry(b"bad", 4, Kind::Dir, 0, TIME),
                entry(b"d", 5, Kind::Dir, 0, TIME),
            ]
        };
        let file = tree(&t, bytes.len() as u64, root());
        let (first, second) = (read(&t, file, 0, 16), read(&t, file, 16, 1 << 20));
        assert_eq!(feed(&t, &bytes), 1);
        pending(&first);
        let asked = t.up.take();
        assert_eq!(names(&asked), ["GETDIR", "GETDIR"]);
        for (ty, body) in &asked {
            let RemoteMsg::GetDir(g) = RemoteMsg::decode(*ty, body).unwrap() else {
                unreachable!()
            };
            if g.dir == NodeRef(4) {
                t.fs.on_msg(&LocalMsg::Err(ErrReply {
                    req: g.req,
                    errno: libc::EACCES as u32,
                }));
            } else {
                let c = vec![entry(b"c", 13, Kind::File, 5, TIME)];
                dir_entries(&t.fs, Some(g.req), NodeRef(5), c);
            }
        }
        pending(&first);
        let c = || vec![entry(b"c", 13, Kind::File, 5, TIME)];
        assert_eq!(recheck(&t, |d| Some(if d == 2 { root() } else { c() })), 2);
        let mut got = now(&first).unwrap();
        got.extend(now(&second).unwrap());
        assert!(t.up.take().is_empty());
        let d = ino(&t, ROOT, "d");
        assert!(Index::parse(got.clone()).is_some(), "a valid checksum");
        assert_eq!(inode(&got, "a"), ino(&t, ROOT, "a"));
        assert_eq!(inode(&got, "d/c"), ino(&t, d, "c"));
        assert_eq!((inode(&got, "b"), inode(&got, "bad/x")), (11, 12));
        let stats = t.fs.stats();
        assert_eq!((stats.git_index_matched, stats.git_index_left), (2, 2));
    }

    /// Both names of a hard link and a symlink match; a submodule's directory, a file that is
    /// gone and one the build wrote do not.
    #[test]
    fn what_matches() {
        let t = setup();
        let bytes = index(
            &[
                ("gone", 9, 5),
                ("link1", 10, 5),
                ("link2", 10, 5),
                ("sub", 11, 0),
                ("sym", 12, 5),
                ("written", 13, 5),
            ],
            b"",
        );
        let mut sym = entry(b"sym", 12, Kind::Symlink, 5, TIME);
        sym.attr.target = b"link1";
        let root = vec![
            entry(b"link1", 10, Kind::File, 5, TIME),
            entry(b"link2", 10, Kind::File, 5, TIME),
            entry(b"sub", 11, Kind::Dir, 0, TIME),
            sym,
            entry(b"written", 13, Kind::File, 5, TIME),
        ];
        let file = tree(&t, bytes.len() as u64, root.clone());
        let written = ino(&t, ROOT, "written");
        op(|done| open_fh(&t.fs, written, true, true, done)).unwrap();
        t.up.take();
        let rx = read(&t, file, 0, 1 << 20);
        feed(&t, &bytes);
        recheck(&t, |_| Some(root.clone()));
        let got = now(&rx).unwrap();
        let link = ino(&t, ROOT, "link1");
        assert_eq!((inode(&got, "link1"), inode(&got, "link2")), (link, link));
        assert_eq!(inode(&got, "sym"), ino(&t, ROOT, "sym"));
        let left = ["gone", "sub", "written"].map(|p| inode(&got, p));
        assert_eq!(left, [9, 11, 13]);
    }

    /// An index of several chunks is matched as a whole, once for its version: a file that
    /// changes between two reads changes no byte of it, and the same after eviction.
    #[test]
    fn one_copy_per_version() {
        let t = setup();
        let names: Vec<String> = (0..9_000).map(|i| format!("file{i:04}")).collect();
        let mut entries: Vec<_> = names.iter().map(|n| (n.as_str(), 9, 5)).collect();
        entries.push(("z", 10, 5));
        let bytes = index(&entries, b"");
        assert!(bytes.len() as u64 > 2 * CHUNK);
        let z = |ctime| vec![entry(b"z", 10, Kind::File, 5, ctime)];
        let file = tree(&t, bytes.len() as u64, z(TIME));
        let half = bytes.len() as u32 / 2;
        let first = read(&t, file, 0, half);
        // The first round's replies leave the listing's request behind.
        assert!(feed(&t, &bytes) > 0);
        recheck(&t, |_| Some(z(TIME)));
        let mut got = now(&first).unwrap();
        let mut root = z(TIME + 1);
        root.push(entry(b".git", 3, Kind::Dir, 0, TIME));
        t.fs.on_msg(&LocalMsg::Dir(Dir {
            req: None,
            dir: NodeRef(2),
            version: 2,
            page: 0,
            last: true,
            entries: root,
        }));
        t.fs.forget_chunks_for_tests(file);
        got.extend(now(&read(&t, file, half.into(), 1 << 20)).unwrap());
        assert!(t.up.take().is_empty());
        assert_eq!(inode(&got, "z"), ino(&t, ROOT, "z"));
        assert_eq!(t.fs.stats().git_index_matched, 1);
    }

    /// Unknown forms, files too large for the store, other files and all with the setting off
    /// come byte for byte.
    #[test]
    fn served_as_it_is() {
        let good = index(&[("a", 10, 5)], b"");
        let split = index(&[("a", 10, 5)], b"link\0\0\0\0");
        for (bytes, on, unknown) in [(&good, false, 0), (&split, true, 1)] {
            let t = setup();
            let root = vec![entry(b"a", 10, Kind::File, 5, TIME)];
            let file = tree(&t, bytes.len() as u64, root);
            t.fs.match_git_indexes(on);
            for _ in 0..2 {
                let rx = read(&t, file, 0, 1 << 20);
                feed(&t, bytes);
                assert_eq!(&now(&rx).unwrap(), bytes);
            }
            assert_eq!(t.fs.stats().git_index_unknown, unknown);
            assert_eq!(t.fs.stats().git_index_matched, 0);
        }
        let t = setup();
        let file = tree(&t, (32 << 20) + 1, Vec::new());
        read(&t, file, 0, 16);
        // Only the readahead, not the whole file.
        assert!(t.up.take().len() < 4);
        read(&t, file, 0, 16);
        assert_eq!(t.fs.stats().git_index_large, 1);
    }

    /// A failed read of the index answers every waiting read, and a later one asks again.
    #[test]
    fn a_failed_read_reaches_every_reader() {
        let t = setup();
        let bytes = index(&[("a", 10, 5)], b"");
        let root = vec![entry(b"a", 10, Kind::File, 5, TIME)];
        let file = tree(&t, bytes.len() as u64, root);
        let (first, second) = (read(&t, file, 0, 16), read(&t, file, 16, 16));
        t.fs.on_msg(&LocalMsg::Err(ErrReply {
            req: req_of(&t.up.take(), "READ"),
            errno: libc::EACCES as u32,
        }));
        assert_eq!(now(&first), Err(libc::EACCES));
        assert_eq!(now(&second), Err(libc::EACCES));
        let again = read(&t, file, 0, 1 << 20);
        assert_eq!(feed(&t, &bytes), 1);
        recheck(&t, |_| Some(vec![entry(b"a", 10, Kind::File, 5, TIME)]));
        assert_eq!(inode(&now(&again).unwrap(), "a"), ino(&t, ROOT, "a"));
    }

    /// The content that arrives is newer than the listing: it is what is matched.
    #[test]
    fn a_newer_version_is_matched() {
        let t = setup();
        let new = index(&[("a", 10, 5), ("b", 11, 5)], b"");
        let root = vec![entry(b"a", 10, Kind::File, 5, TIME)];
        let file = tree(&t, new.len() as u64 - 8, root);
        let rx = read(&t, file, 0, 1 << 20);
        for r in &reads(&t) {
            for p in parts(r, 20, 2_000, &new, CHUNK as usize) {
                send_part(&t, r.req, &p);
            }
        }
        // Matched once the attributes of that version are here.
        attr_reply(&t, 20, attr_at(Kind::File, new.len() as u64, 2_000));
        recheck(&t, |_| Some(vec![entry(b"a", 10, Kind::File, 5, TIME)]));
        // The reader may have taken the old size (native-protocol D10).
        assert_eq!(now(&rx), Err(libc::EIO));
        t.fs.invalidated_at(file, Instant::now() - Duration::from_secs(5));
        let got = now(&read(&t, file, 0, 1 << 20)).unwrap();
        assert_eq!(
            (got.len(), inode(&got, "a")),
            (new.len(), ino(&t, ROOT, "a"))
        );
    }

    /// Files edited, replaced or removed on the client since their listing are left to git, and
    /// so are those of a listing that fails now.
    #[test]
    fn an_edit_since_the_listing_is_left() {
        let bytes = index(
            &[("a", 10, 5), ("b", 11, 5), ("c", 12, 5), ("d", 13, 5)],
            b"",
        );
        let file = |name, node, ctime| entry(name, node, Kind::File, 5, ctime);
        let root = || {
            vec![
                file(b"a", 10, TIME),
                file(b"b", 11, TIME),
                file(b"c", 12, TIME),
                file(b"d", 13, TIME),
            ]
        };
        let edited = vec![
            file(b"a", 10, TIME),
            file(b"b", 11, TIME + 1),
            file(b"c", 22, TIME),
        ];
        for (now_listed, matched) in [(Some(edited), 1), (None, 0)] {
            let t = setup();
            let i = tree(&t, bytes.len() as u64, root());
            let rx = read(&t, i, 0, 1 << 20);
            feed(&t, &bytes);
            assert_eq!(recheck(&t, |_| now_listed.clone()), 1);
            let got = now(&rx).unwrap();
            assert_eq!(t.fs.stats().git_index_matched, matched);
            assert_eq!(["b", "c", "d"].map(|p| inode(&got, p)), [11, 12, 13]);
            // The build still sees the files as listed first.
            assert_eq!(now(&lookup(&t.fs, ROOT, "b")).unwrap().unwrap().ctime, TIME);
        }
    }

    /// The index the build writes, before or after its rename, is uploaded with the client's
    /// numbers for the files it left alone; the build reads its own.
    #[test]
    fn a_written_index_goes_back_with_the_clients_numbers() {
        for renamed in [false, true] {
            let t = setup();
            let bytes = index(&[("a", 10, 5), ("b", 11, 5)], b"");
            let root = || {
                vec![
                    entry(b"a", 10, Kind::File, 5, TIME),
                    entry(b"b", 11, Kind::File, 5, TIME),
                ]
            };
            let file = tree(&t, bytes.len() as u64, root());
            let rx = read(&t, file, 0, 1 << 20);
            feed(&t, &bytes);
            recheck(&t, |_| Some(root()));
            let new = now(&rx).unwrap();
            let git = ino(&t, ROOT, ".git");
            let b = ino(&t, ROOT, "b");
            // The build changes "b" and stages it.
            let fh = op(|done| open_fh(&t.fs, b, true, true, done)).unwrap();
            t.fs.write(fh, 0, b"built").unwrap();
            t.fs.release(fh);
            let (made, fh) = op(|d| t.fs.create(git, b"index.lock", 0o644, d)).unwrap();
            t.fs.write(fh, 0, &new).unwrap();
            t.fs.release(fh);
            if renamed {
                op(|d| t.fs.rename(git, b"index.lock", git, b"index", 0, d)).unwrap();
            }
            uploads(&t);
            assert_eq!(t.fs.stats().git_index_returned, 1, "renamed: {renamed}");
            let sent = t.up.pieces.lock().unwrap();
            let sent = sent.iter().find(|d| d.starts_with(b"DIRC")).unwrap();
            assert!(Index::parse(sent.clone()).is_some());
            assert_eq!((inode(sent, "a"), inode(sent, "b")), (10, b));
            // The build's own copy is as it wrote it.
            let got = now(&read(&t, made.ino, 0, 1 << 20)).unwrap();
            assert_eq!(got, new);
        }
    }

    /// The time under the lock to match an index like the Linux kernel's:
    /// `cargo test --release -p acola-remote -- --ignored --nocapture time_of_a_large`
    #[test]
    #[ignore = "a measurement"]
    fn time_of_a_large_index() {
        let t = setup();
        let name = |i: u32| format!("drivers/net/dir{:04}/some_file_name_{i:05}.c", i / 20);
        let names: Vec<String> = (0..90_000).map(name).collect();
        let entries: Vec<_> = (names.iter().zip(1_000_000..))
            .map(|(n, ino)| (n.as_str(), ino, 5))
            .collect();
        let bytes = index(&entries, b"");
        let root = vec![entry(b"drivers", 50, Kind::Dir, 0, TIME)];
        let file = tree(&t, bytes.len() as u64, root);
        let net = vec![entry(b"net", 51, Kind::Dir, 0, TIME)];
        dir_entries(&t.fs, None, NodeRef(50), net);
        let dirs: Vec<String> = (0..4_500).map(|d| format!("dir{d:04}")).collect();
        fn list<'a>(names: Vec<&'a [u8]>, first: u64, kind: Kind) -> Vec<Entry<'a>> {
            let one = |(name, node)| Entry {
                name,
                node: NodeRef(node),
                attr: entry(b"", 0, kind, 5, TIME).attr,
            };
            names.into_iter().zip(first..).map(one).collect()
        }
        let all = list(dirs.iter().map(|d| d.as_bytes()).collect(), 100, Kind::Dir);
        dir_entries(&t.fs, None, NodeRef(51), all);
        for (d, files) in names.chunks(20).enumerate() {
            let files = files.iter().map(|n| &n.as_bytes()[20..]).collect();
            let files = list(files, 1_000_000 + d as u64 * 20, Kind::File);
            dir_entries(&t.fs, None, NodeRef(100 + d as u64), files);
        }
        let rx = read(&t, file, 0, 16);
        let start = std::time::Instant::now();
        feed(&t, &bytes);
        let all = &names;
        recheck(&t, |d| {
            let d = d as usize - 100;
            let files = all[d * 20..][..20].iter().map(|n| &n.as_bytes()[20..]);
            Some(list(files.collect(), 1_000_000 + d as u64 * 20, Kind::File))
        });
        now(&rx).unwrap();
        println!("{} bytes in {:?}", bytes.len(), start.elapsed());
        assert_eq!(t.fs.stats().git_index_matched, 90_000);
    }
}

/// A streamed result (overlay-mode V3) through the file system: sent at once and whole, hidden
/// from the kernel, whose overlay reads this file system below.
#[test]
fn a_streamed_result_is_hidden_from_the_overlay() {
    use crate::overlay::Client as _;
    use crate::stream::Client as _;
    let t = setup();
    listed(
        &t,
        &[(b"old", 3, Kind::File, 5), (b"read", 4, Kind::File, 5)],
    );
    t.fs.stream(true);
    let work = tempfile::tempdir().unwrap();
    let f = work.path().join("f");
    std::fs::write(&f, b"built").unwrap();
    let host = crate::hostfile::HostFile::new(work.path(), b"f");
    let stamp = || crate::stream::Stamp::of(&std::fs::metadata(&f).unwrap());
    let stopped = || false;
    let mut c = crate::replay::Replay::new(&t.fs, &stopped);

    assert!(c.stream(b"d/new", &host, &stamp(), &|| false).unwrap());
    assert!(c.stream(b"old", &host, &stamp(), &|| false).unwrap());
    // Due at once, whole.
    t.fs.upload_step(false, usize::MAX);
    let sent = names(&t.up.take());
    for (m, n) in [("MKDIR", 1), ("CREATE", 1), ("CLOSE_WRITE", 2)] {
        assert_eq!(sent.iter().filter(|s| **s == m).count(), n, "{sent:?}");
    }
    assert_eq!(t.up.pieces.lock().unwrap().concat(), b"builtbuilt");

    assert_eq!(now(&lookup(&t.fs, ROOT, "d")).unwrap(), None);
    let fh = op(|done| t.fs.opendir(ROOT, done)).unwrap();
    let shown: Vec<_> = (t.fs.readdir(fh).unwrap().iter())
        .map(|i| String::from_utf8_lossy(&i.name).into_owned())
        .collect();
    assert!(!shown.contains(&"d".to_string()), "{shown:?}");
    assert!(shown.contains(&"old".to_string()), "{shown:?}");
    let seen = c.stat(b"d/new").unwrap().unwrap();
    assert_eq!((seen.size, seen.mtime), (5, stamp().mtime));
    assert_eq!(c.list(b"d").unwrap().len(), 1);

    // Not as described any more: nothing goes.
    let old = stamp();
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&f, b"again").unwrap();
    assert!(!c.stream(b"d/new", &host, &old, &|| false).unwrap());
    t.fs.upload_step(true, usize::MAX);
    assert!(t.up.take().is_empty());

    // A file the kernel has read stays as it is, but not for the agent's own copy.
    assert!(!c.held(b"read").unwrap());
    let read = ino(&t, ROOT, "read");
    let (tx, copied) = channel();
    t.fs.read_copy(read, 0, 4, Box::new(move |r| drop(tx.send(r))));
    let req = req_of(&t.up.take(), "READ");
    data(&t, req, 4, 0, true, b"rrrrr");
    copied.try_recv().unwrap().unwrap();
    assert!(!c.held(b"read").unwrap());
    now(&read_at(&t, read, 0, 4)).unwrap();
    assert!(c.held(b"read").unwrap());
}

/// A symlink on the client where the host has a directory: no result goes through it.
#[test]
fn no_result_goes_through_a_symlink_on_the_client() {
    use crate::pull::Client as _;
    use crate::stream::Client as _;
    let t = setup();
    listed(&t, &[(b"l", 1, Kind::Symlink, 5)]);
    t.fs.stream(false);
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("f"), b"built").unwrap();
    let host = crate::hostfile::HostFile::new(work.path(), b"f");
    let stamp = crate::stream::Stamp::of(&host.meta().unwrap());
    let stopped = || false;
    let mut c = crate::replay::Replay::new(&t.fs, &stopped);
    let refused = |e: std::io::Error| assert_eq!(e.raw_os_error(), Some(libc::ENOTDIR));
    refused(c.stream(b"l/f", &host, &stamp, &|| false).unwrap_err());
    refused(c.put_file(b"l/f", &host, 0o644, 1).unwrap_err());
    refused(c.put_symlink(b"l/s", b"f").unwrap_err());
    c.remove(b"l/f").unwrap();
    t.fs.upload_step(true, usize::MAX);
    assert!(t.up.take().is_empty());
}

/// Where a result goes, a directory with no more than directories in it makes room.
#[test]
fn a_tree_of_empty_directories_is_removed() {
    use crate::overlay::Client as _;
    use crate::pull::Client as _;
    let t = setup();
    listed(&t, &[(b"d", 10, Kind::Dir, 0)]);
    dir_page(&t.fs, None, NodeRef(10), &[]);
    let stopped = || false;
    let mut c = crate::replay::Replay::new(&t.fs, &stopped);
    for d in [&b"d/a"[..], b"d/a/b", b"d/c"] {
        assert!(c.make_dir(d).unwrap());
    }
    c.put_symlink(b"d/c/l", b"x").unwrap();
    assert!(!c.remove_empty_tree(b"d").unwrap());
    assert_eq!(c.list(b"d").unwrap().len(), 2);
    c.remove(b"d/c/l").unwrap();
    assert!(c.remove_empty_tree(b"d").unwrap());
    assert!(c.list(b"d").is_err());
    assert!(!c.remove_empty_tree(b"d").unwrap());
}

/// What the client says of a streamed result.
#[test]
fn a_streamed_result_is_taken_or_refused() {
    use crate::stream::Client as _;
    let t = setup();
    listed(&t, &[]);
    t.fs.stream(false);
    let work = tempfile::tempdir().unwrap();
    let f = work.path().join("f");
    std::fs::write(&f, b"built").unwrap();
    let host = crate::hostfile::HostFile::new(work.path(), b"f");
    let stamp = crate::stream::Stamp::of(&std::fs::metadata(&f).unwrap());
    let stopped = || false;
    let mut c = crate::replay::Replay::new(&t.fs, &stopped);
    let applied = |seq, errors, outputs| {
        t.fs.on_msg(&LocalMsg::Applied(Applied {
            seq,
            errors,
            outputs,
            hashed: vec![],
        }))
    };
    // Sends `rel`; returns CLOSE_WRITE's sequence number and content.
    let mut send = |rel: &[u8]| {
        assert!(c.stream(rel, &host, &stamp, &|| false).unwrap());
        assert_eq!(c.taken(rel).unwrap(), None);
        t.fs.upload_step(false, usize::MAX);
        let msgs = t.up.take();
        let close =
            msgs.iter()
                .find_map(|(ty, body)| match RemoteMsg::decode(*ty, body).unwrap() {
                    RemoteMsg::CloseWrite(c) => Some((c.seq, c.content)),
                    _ => None,
                });
        assert_eq!(c.taken(rel).unwrap(), None);
        close.unwrap()
    };
    let a = send(b"a");
    applied(a.0 - 1, vec![], vec![]);
    let b = send(b"b");
    let d = send(b"d");
    let taken = |rel: &[u8]| {
        crate::replay::Replay::new(&t.fs, &stopped)
            .taken(rel)
            .unwrap()
    };
    assert_eq!(taken(b"a"), None);
    applied(
        a.0,
        vec![],
        vec![acola_proto::AppliedOutput {
            content: a.1,
            node: NodeRef(50),
            version: 7,
        }],
    );
    assert_eq!(taken(b"a"), Some(true));
    applied(
        b.0,
        vec![acola_proto::ApplyError {
            seq: b.0,
            errno: libc::EIO as u32,
            detail: b"d",
        }],
        vec![],
    );
    assert_eq!(taken(b"b"), Some(false));
    // Passed without a word: skipped.
    applied(d.0, vec![], vec![]);
    assert_eq!(taken(b"d"), Some(false));
    // Unless the word comes late, as from older clients.
    let late = acola_proto::AppliedOutput {
        content: d.1,
        node: NodeRef(51),
        version: 7,
    };
    applied(d.0, vec![], vec![late]);
    assert_eq!(taken(b"d"), Some(true));
}
