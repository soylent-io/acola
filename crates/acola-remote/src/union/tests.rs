use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use super::*;
use crate::exec::block_on;
use crate::feed::Fed;
use crate::overlay::{Disk, Kind as UpKind, RealDisk};
use crate::stream::Watcher;

/// An answer of the lower layer held back.
type Pending = Box<dyn FnOnce() + Send>;

/// A lower layer in memory that counts the lookups it gave out.
#[derive(Default)]
struct FakeLower {
    nodes: Mutex<HashMap<Ino, FakeNode>>,
    refs: Mutex<HashMap<Ino, i64>>,
    dirs: Mutex<HashMap<u64, Arc<Vec<DirItem>>>>,
    /// Lookups waiting for an answer, while held.
    held: Mutex<Option<Vec<Pending>>>,
    /// Runs at the next read.
    at_read: Mutex<Option<Pending>>,
    /// Files the build opened for reading.
    shown: Mutex<Vec<Ino>>,
}

struct FakeNode {
    kind: Kind,
    mode: u32,
    data: Vec<u8>,
    children: BTreeMap<Vec<u8>, Ino>,
}

impl FakeLower {
    /// A tree of `paths`: a trailing `/` makes a directory, `name=text` a file, `name->t` a
    /// symlink.
    fn new(paths: &[&str]) -> Arc<FakeLower> {
        let f = FakeLower::default();
        f.nodes.lock().unwrap().insert(ROOT, FakeNode::dir());
        let mut next = ROOT;
        for path in paths {
            let mut parent = ROOT;
            let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
            for (i, part) in parts.iter().enumerate() {
                let last = i + 1 == parts.len();
                let (name, node) = match (last, part.split_once('='), part.split_once("->")) {
                    (true, Some((n, text)), _) => (n, FakeNode::file(text)),
                    (true, _, Some((n, t))) => (n, FakeNode::link(t)),
                    _ => (*part, FakeNode::dir()),
                };
                let mut nodes = f.nodes.lock().unwrap();
                let have = nodes[&parent].children.get(name.as_bytes()).copied();
                parent = match have {
                    Some(c) => c,
                    None => {
                        next += 1;
                        nodes.insert(next, node);
                        nodes
                            .get_mut(&parent)
                            .unwrap()
                            .children
                            .insert(name.as_bytes().to_vec(), next);
                        next
                    }
                };
            }
        }
        Arc::new(f)
    }

    fn attr_of(ino: Ino, n: &FakeNode) -> Attr {
        Attr {
            ino,
            kind: n.kind,
            mode: n.mode,
            size: n.data.len() as u64,
            atime: 1_000_000_000_000_000_000,
            mtime: 1_000_000_000_000_000_000,
            ctime: 0,
            nlink: 1,
        }
    }

    fn held(&self) -> i64 {
        self.refs.lock().unwrap().values().sum()
    }
}

impl FakeNode {
    fn dir() -> FakeNode {
        FakeNode {
            kind: Kind::Dir,
            mode: 0o755,
            data: Vec::new(),
            children: BTreeMap::new(),
        }
    }

    fn file(text: &str) -> FakeNode {
        FakeNode {
            kind: Kind::File,
            mode: 0o640,
            data: text.as_bytes().to_vec(),
            children: BTreeMap::new(),
        }
    }

    fn link(target: &str) -> FakeNode {
        FakeNode {
            kind: Kind::Symlink,
            mode: 0o777,
            data: target.as_bytes().to_vec(),
            children: BTreeMap::new(),
        }
    }
}

impl FakeLower {
    fn answer_lookup(&self, parent: Ino, name: &[u8]) -> Result<Option<Attr>, Errno> {
        let nodes = self.nodes.lock().unwrap();
        let Some(&ino) = nodes.get(&parent).ok_or(libc::ESTALE)?.children.get(name) else {
            return Ok(None);
        };
        *self.refs.lock().unwrap().entry(ino).or_default() += 1;
        Ok(Some(FakeLower::attr_of(ino, &nodes[&ino])))
    }

    /// Lookups wait from now on until [`FakeLower::answer_held`].
    fn hold(&self) {
        *self.held.lock().unwrap() = Some(Vec::new());
    }

    /// Answers the lookups held, and holds no more.
    fn answer_held(&self) -> usize {
        let held = self.held.lock().unwrap().take().unwrap_or_default();
        let n = held.len();
        for f in held {
            f();
        }
        n
    }
}

impl Lower for Arc<FakeLower> {
    fn lookup(&self, parent: Ino, name: &[u8], done: Done<Option<Attr>>) {
        let mut held = self.held.lock().unwrap();
        match held.as_mut() {
            Some(h) => {
                let (me, name) = (self.clone(), name.to_vec());
                h.push(Box::new(move || done(me.answer_lookup(parent, &name))));
            }
            None => {
                drop(held);
                done(self.answer_lookup(parent, name))
            }
        }
    }

    fn forget(&self, ino: Ino, n: u64) {
        *self.refs.lock().unwrap().entry(ino).or_default() -= n as i64;
    }

    fn getattr(&self, ino: Ino) -> Result<Attr, Errno> {
        let nodes = self.nodes.lock().unwrap();
        Ok(FakeLower::attr_of(
            ino,
            nodes.get(&ino).ok_or(libc::ESTALE)?,
        ))
    }

    fn readlink(&self, ino: Ino) -> Result<Vec<u8>, Errno> {
        Ok(self.nodes.lock().unwrap()[&ino].data.clone())
    }

    fn opendir(&self, ino: Ino, done: Done<u64>) {
        let nodes = self.nodes.lock().unwrap();
        let items: Vec<DirItem> = nodes[&ino]
            .children
            .iter()
            .map(|(name, &c)| DirItem {
                name: name.clone().into(),
                attr: FakeLower::attr_of(c, &nodes[&c]),
            })
            .collect();
        let mut dirs = self.dirs.lock().unwrap();
        let fh = dirs.len() as u64 + 1;
        dirs.insert(fh, Arc::new(items));
        drop((dirs, nodes));
        done(Ok(fh))
    }

    fn readdir(&self, fh: u64) -> Option<Arc<Vec<DirItem>>> {
        self.dirs.lock().unwrap().get(&fh).cloned()
    }

    fn releasedir(&self, _fh: u64) {}

    fn read(&self, ino: Ino, offset: u64, size: u32, done: Done<Vec<u8>>) {
        if let Some(f) = self.at_read.lock().unwrap().take() {
            f();
        }
        let nodes = self.nodes.lock().unwrap();
        let d = &nodes[&ino].data;
        let at = (offset as usize).min(d.len());
        let b = d[at..(at + size as usize).min(d.len())].to_vec();
        drop(nodes);
        done(Ok(b))
    }

    fn show(&self, ino: Ino) {
        *self.refs.lock().unwrap().entry(ino).or_default() += 1;
        self.shown.lock().unwrap().push(ino);
    }
}

fn setup(paths: &[&str]) -> (tempfile::TempDir, Arc<FakeLower>, Union) {
    let t = tempfile::tempdir().unwrap();
    let lower = FakeLower::new(paths);
    let u = Union::new(
        Arc::new(lower.clone()),
        &t.path().join("upper"),
        Arc::default(),
    )
    .unwrap();
    (t, lower, u)
}

/// The node at `path`, looked up from the root.
fn walk(u: &Union, path: &str) -> Option<Attr> {
    let mut a = u.getattr(ROOT, None).unwrap();
    for part in path.split('/') {
        a = block_on(u.lookup(a.ino, part.as_bytes())).unwrap()?;
    }
    Some(a)
}

fn names(u: &Union, ino: Ino) -> Vec<String> {
    let fh = block_on(u.opendir(ino)).unwrap();
    let items = u.readdir(fh).unwrap();
    u.releasedir(fh);
    let mut v: Vec<String> = items
        .iter()
        .map(|i| String::from_utf8_lossy(&i.name).into_owned())
        .filter(|n| n != "." && n != "..")
        .collect();
    v.sort();
    v
}

fn read_all(u: &Union, ino: Ino) -> Vec<u8> {
    let fh = block_on(u.open(ino, libc::O_RDONLY)).unwrap();
    let b = block_on(u.read(fh, 0, 1 << 16)).unwrap();
    u.release(fh);
    b
}

fn up_kind(t: &tempfile::TempDir, rel: &str) -> Option<UpKind> {
    RealDisk
        .meta(&t.path().join("upper").join(rel))
        .unwrap()
        .map(|m| m.kind)
}

#[test]
fn reads_come_from_the_lower_layer_until_a_write_copies_up() {
    let (t, lower, u) = setup(&["src/a.c=hello", "src/l->a.c"]);
    let f = walk(&u, "src/a.c").unwrap();
    assert_eq!(f.kind, Kind::File);
    assert_eq!(read_all(&u, f.ino), b"hello");
    assert_eq!(u.readlink(walk(&u, "src/l").unwrap().ino).unwrap(), b"a.c");
    assert!(!t.path().join("upper/src").exists(), "reads write nothing");

    let fh = block_on(u.open(f.ino, libc::O_WRONLY)).unwrap();
    let a = u.getattr(f.ino, Some(fh)).unwrap();
    assert_eq!((a.ino, a.mode, a.size), (f.ino, 0o640, 5));
    assert_eq!(
        a.mtime, 1_000_000_000_000_000_000,
        "the copy keeps the mtime"
    );
    assert_eq!(u.write(fh, 0, b"J").unwrap(), 1);
    u.release(fh);
    assert_eq!(
        std::fs::read(t.path().join("upper/src/a.c")).unwrap(),
        b"Jello"
    );
    assert_eq!(read_all(&u, f.ino), b"Jello");
    let src = walk(&u, "src").unwrap();
    assert_eq!(u.getattr(src.ino, None).unwrap().mode, 0o755);
    let lower_file = lower.answer_lookup(2, b"a.c").unwrap().unwrap().ino;
    assert_eq!(
        lower.nodes.lock().unwrap()[&lower_file].data,
        b"hello",
        "the client's file stays"
    );
    assert_eq!(names(&u, src.ino), ["a.c", "l"]);
}

#[test]
fn removals_leave_whiteouts_and_a_new_directory_over_one_is_opaque() {
    let (t, _lower, u) = setup(&["d/x=1", "d/y=2", "e/"]);
    let d = walk(&u, "d").unwrap();
    assert_eq!(block_on(u.unlink(ROOT, b"d", true)), Err(libc::ENOTEMPTY));
    block_on(u.unlink(d.ino, b"x", false)).unwrap();
    assert_eq!(up_kind(&t, "d/x"), Some(UpKind::Whiteout));
    assert_eq!(block_on(u.lookup(d.ino, b"x")).unwrap(), None);
    assert_eq!(names(&u, d.ino), ["y"]);
    assert_eq!(block_on(u.unlink(d.ino, b"x", false)), Err(libc::ENOENT));
    assert_eq!(block_on(u.unlink(ROOT, b"d", true)), Err(libc::ENOTEMPTY));
    block_on(u.unlink(d.ino, b"y", false)).unwrap();
    block_on(u.unlink(ROOT, b"d", true)).unwrap();
    assert_eq!(up_kind(&t, "d"), Some(UpKind::Whiteout));
    assert_eq!(names(&u, ROOT), ["e"]);

    let d2 = block_on(u.mkdir(ROOT, b"d", 0o750)).unwrap();
    let m = RealDisk.meta(&t.path().join("upper/d")).unwrap().unwrap();
    assert!(m.opaque && m.kind == UpKind::Dir);
    assert!(
        names(&u, d2.ino).is_empty(),
        "the client's entries stay hidden"
    );
    assert_eq!(block_on(u.lookup(d2.ino, b"y")).unwrap(), None);

    // A new file over a whiteout is a file.
    let e = walk(&u, "e").unwrap();
    let (_, fh) = block_on(u.create(e.ino, b"n", 0o600)).unwrap();
    u.release(fh);
    assert_eq!(
        block_on(u.create(e.ino, b"n", 0o600)).map(|_| ()),
        Err(libc::EEXIST)
    );
    block_on(u.unlink(e.ino, b"n", false)).unwrap();
    assert_eq!(
        up_kind(&t, "e/n"),
        None,
        "an upper-only file leaves no whiteout"
    );
}

#[test]
fn renames_copy_up_and_refuse_lower_directories() {
    let (t, _lower, u) = setup(&["d/f=abc", "g/"]);
    let d = walk(&u, "d").unwrap();
    walk(&u, "d/f").unwrap();
    let g = walk(&u, "g").unwrap();
    assert_eq!(
        block_on(u.rename(ROOT, b"d", ROOT, b"d2", 0)),
        Err(libc::EXDEV)
    );
    block_on(u.rename(d.ino, b"f", g.ino, b"f2", 0)).unwrap();
    assert_eq!(up_kind(&t, "d/f"), Some(UpKind::Whiteout));
    assert_eq!(std::fs::read(t.path().join("upper/g/f2")).unwrap(), b"abc");
    assert_eq!(names(&u, d.ino), Vec::<String>::new());
    assert_eq!(names(&u, g.ino), ["f2"]);

    // An upper-only directory moves with its entries.
    let n = block_on(u.mkdir(ROOT, b"n", 0o755)).unwrap();
    block_on(u.symlink(n.ino, b"s", b"t")).unwrap();
    block_on(u.rename(ROOT, b"n", g.ino, b"n", 0)).unwrap();
    assert_eq!(names(&u, n.ino), ["s"]);
    assert_eq!(
        block_on(u.rename(g.ino, b"n", ROOT, b"d", rename_flags::NOREPLACE)),
        Err(libc::EEXIST)
    );
    assert_eq!(
        block_on(u.rename(g.ino, b"n", ROOT, b"x", rename_flags::EXCHANGE)),
        Err(libc::EINVAL)
    );
}

#[test]
fn listings_merge_both_layers() {
    let (t, _lower, u) = setup(&["a=1", "b=2", "d/"]);
    std::fs::create_dir_all(t.path().join("upper")).unwrap();
    std::fs::write(t.path().join("upper/c"), b"3").unwrap();
    std::fs::write(t.path().join("upper/.acola-union-0"), b"").unwrap();
    walk(&u, "b").unwrap();
    block_on(u.unlink(ROOT, b"b", false)).unwrap();
    assert_eq!(names(&u, ROOT), ["a", "c", "d"]);
    let c = walk(&u, "c").unwrap();
    assert_eq!(read_all(&u, c.ino), b"3");
}

#[test]
fn lookups_of_the_lower_layer_are_given_back() {
    let (_t, lower, u) = setup(&["d/f=1"]);
    let d = walk(&u, "d").unwrap();
    let f = block_on(u.lookup(d.ino, b"f")).unwrap().unwrap();
    walk(&u, "d").unwrap();
    assert_eq!(lower.held(), 3);
    u.forget(f.ino, 1);
    u.forget(d.ino, 2);
    assert_eq!(lower.held(), 0);
}

#[test]
fn setattr_copies_up() {
    let (t, _lower, u) = setup(&["f=hello"]);
    let f = walk(&u, "f").unwrap();
    let set = SetAttrs {
        mode: Some(0o600),
        size: Some(2),
        atime: None,
        mtime: None,
    };
    let a = block_on(u.setattr(f.ino, None, &set)).unwrap();
    assert_eq!((a.mode, a.size), (0o600, 2));
    assert_eq!(std::fs::read(t.path().join("upper/f")).unwrap(), b"he");
}

#[test]
fn a_copy_up_finds_lower_directories_the_kernel_forgot() {
    let (t, lower, u) = setup(&["a/b/f=x"]);
    let f = walk(&u, "a/b/f").unwrap();
    let (a, b) = (walk(&u, "a").unwrap(), walk(&u, "a/b").unwrap());
    u.forget(a.ino, 3);
    u.forget(b.ino, 2);
    let fh = block_on(u.open(f.ino, libc::O_WRONLY)).unwrap();
    u.release(fh);
    assert!(t.path().join("upper/a/b/f").exists());
    u.forget(f.ino, 1);
    assert_eq!(lower.held(), 0, "the copy-up's lookups are given back");
}

#[test]
fn lookups_waiting_for_the_lower_layer_hold_up_no_upper_request() {
    let (_t, lower, u) = setup(&["src/a=1", "src/b=2"]);
    let u = Arc::new(u);
    let exec = crate::exec::Exec::new(1, "test-union").unwrap();
    block_on(u.create(ROOT, b"up", 0o644)).unwrap();
    let src = walk(&u, "src").unwrap();
    lower.hold();
    let (tx, rx) = std::sync::mpsc::channel();
    for i in 0..100 {
        let (u, tx) = (u.clone(), tx.clone());
        let name = if i % 2 == 0 { b"a" } else { b"b" };
        exec.spawn(async move {
            tx.send(u.lookup(src.ino, name).await.unwrap().is_some())
                .unwrap();
        });
    }
    assert!(rx.try_recv().is_err(), "the lookups wait");
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let v = u.clone();
    exec.spawn(async move {
        done_tx.send(v.lookup(ROOT, b"up").await.unwrap()).unwrap();
    });
    assert!(done_rx.try_recv().unwrap().is_some(), "answered at once");
    assert_eq!(lower.answer_held(), 100);
    for _ in 0..100 {
        assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
    }
}

#[test]
fn forgotten_and_unlisted_nodes_go() {
    let (_t, lower, u) = setup(&["a/b/f=x", "a/g=y"]);
    let f = walk(&u, "a/b/f").unwrap();
    let a = walk(&u, "a").unwrap();
    let b = walk(&u, "a/b").unwrap();
    assert_eq!(names(&u, a.ino), ["b", "g"]);
    assert_eq!(
        u.nodes(),
        4,
        "root, a, a/b, a/b/f; a/g went with the listing"
    );
    u.forget(a.ino, 1);
    assert_eq!(u.nodes(), 4, "a stays while a/b is known");
    u.forget(f.ino, 1);
    u.forget(b.ino, 1);
    assert_eq!(u.nodes(), 3, "a/b/f went, a/b stays with a lookup left");
    u.forget(b.ino, 1);
    assert_eq!(u.nodes(), 2, "a/b went");
    u.forget(a.ino, 2);
    assert_eq!(u.nodes(), 1, "only the root");
    assert_eq!(lower.held(), 0, "every lower lookup given back");
    let f2 = walk(&u, "a/b/f").unwrap();
    assert_eq!(read_all(&u, f2.ino), b"x");
}

/// What the union tells its feed, as the upper layer's watcher sees it.
#[test]
fn the_feed_hears_of_files_closed_or_moved() {
    let t = tempfile::tempdir().unwrap();
    let upper = t.path().join("upper");
    let lower = FakeLower::new(&["d/a=old", "gone=x", "gone2=x"]);
    let feed = Arc::new(Feed::open());
    let u = Union::new(Arc::new(lower.clone()), &upper, feed.clone()).unwrap();
    let mut w = Fed::new(feed, upper.clone(), upper).unwrap();
    let file = |p: &str| Event::File(p.into());
    let d = walk(&u, "d").unwrap().ino;

    // A new file, whole only once it is closed.
    let (f, fh) = block_on(u.create(d, b"new", 0o644)).unwrap();
    u.write(fh, 0, b"x").unwrap();
    assert!(w.events().is_empty());
    u.release(fh);
    assert_eq!(w.events(), [file("d/new")]);

    // Readers and a copy-up say nothing; a writer does when it closes.
    let a = walk(&u, "d/a").unwrap().ino;
    assert_eq!(read_all(&u, a), b"old");
    let fh = block_on(u.open(a, libc::O_RDWR)).unwrap();
    assert_eq!(read_all(&u, a), b"old");
    assert!(w.events().is_empty());
    u.release(fh);
    assert_eq!(w.events(), [file("d/a")]);

    // Moved, linked, and closed under the name it has by then.
    let fh = block_on(u.open(f.ino, libc::O_WRONLY)).unwrap();
    block_on(u.rename(d, b"new", ROOT, b"n2", 0)).unwrap();
    block_on(u.link(f.ino, d, b"n3")).unwrap();
    assert!(w.open(b"n2") && w.open(b"d/n3"));
    u.release(fh);
    assert!(!w.open(b"n2") && !w.open(b"d/n3"));
    assert_eq!(w.events(), [file("n2"), file("d/n3"), file("n2")]);

    // A directory; its files have no events of their own.
    let e = block_on(u.mkdir(ROOT, b"e", 0o755)).unwrap().ino;
    let (_, fh) = block_on(u.create(e, b"x", 0o644)).unwrap();
    block_on(u.rename(ROOT, b"e", d, b"e2", 0)).unwrap();
    u.release(fh);
    assert_eq!(w.events(), [Event::Dir(b"d/e2".to_vec()), file("d/e2/x")]);
    assert_eq!(w.list(b"d/e2").unwrap(), [(b"x".to_vec(), false)]);

    // Removed before it was closed; a failed rename.
    let gone = walk(&u, "gone").unwrap().ino;
    let fh = block_on(u.open(gone, libc::O_WRONLY)).unwrap();
    block_on(u.unlink(ROOT, b"gone", false)).unwrap();
    u.release(fh);
    assert!(block_on(u.rename(ROOT, b"none", ROOT, b"x", 0)).is_err());
    assert!(w.events().is_empty());
}

/// A file moved into place while the old one is copied up stays, and so does a removal.
#[test]
fn a_copy_up_replaces_nothing_newer() {
    let (t, lower, u) = setup(&["a=old", "b=old"]);
    let (a, b) = (walk(&u, "a").unwrap().ino, walk(&u, "b").unwrap().ino);
    let upper = t.path().join("upper");
    let new = upper.join("a");
    *lower.at_read.lock().unwrap() = Some(Box::new(move || std::fs::write(new, "new").unwrap()));
    let fh = block_on(u.open(a, libc::O_RDWR)).unwrap();
    assert_eq!(block_on(u.read(fh, 0, 9)).unwrap(), b"new");
    let dir = u.upper.try_clone().unwrap();
    *lower.at_read.lock().unwrap() = Some(Box::new(move || put_whiteout(&dir, b"b").unwrap()));
    assert_eq!(block_on(u.open(b, libc::O_RDWR)), Err(libc::ENOENT));
    assert_eq!(
        std::fs::read_dir(upper).unwrap().count(),
        2,
        "no temporary file"
    );
}

/// Only a reader keeps streaming from a client's file, not the copy-up of one rewritten.
#[test]
fn a_copy_up_shows_the_build_nothing() {
    let (_t, lower, u) = setup(&["a=old", "b=old"]);
    let (a, b) = (walk(&u, "a").unwrap().ino, walk(&u, "b").unwrap().ino);
    let fh = block_on(u.open(a, libc::O_WRONLY | libc::O_TRUNC)).unwrap();
    u.release(fh);
    assert!(lower.shown.lock().unwrap().is_empty());
    // Before it reads: the content could change under it.
    let fh = block_on(u.open(b, libc::O_RDONLY)).unwrap();
    let [l] = lower.shown.lock().unwrap()[..] else {
        panic!("shown once");
    };
    // Renamed, its node lets the lower file go; the handle still reads that.
    block_on(u.rename(ROOT, b"b", ROOT, b"c", 0)).unwrap();
    assert_eq!(lower.refs.lock().unwrap()[&l], 1);
    assert_eq!(block_on(u.read(fh, 0, 9)).unwrap(), b"old");
    u.release(fh);
    assert_eq!(lower.refs.lock().unwrap()[&l], 0);
}
