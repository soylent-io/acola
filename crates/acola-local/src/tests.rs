//! Tests on a real file system: the system's temporary directory, or `ACOLA_TEST_DIR` (for
//! example a case-sensitive APFS volume).

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use acola_proto::{Frame, Kind, LocalMsg, Message, NodeRef};

use crate::apply::{Applier, Op, OpKind, is_temp};
use crate::breadth::{self, Breadth};
use crate::identity::{Registry, tree_root};
use crate::node::Tree;
use crate::platform;
use crate::serve::{CHUNK, PAGE, Pool, Reply, Request, Transport, push_path, serve};

// ---- helpers ----

/// A temporary directory under `ACOLA_TEST_DIR`, or the system's.
struct TempDir(tempfile::TempDir);

impl TempDir {
    fn new() -> TempDir {
        let base =
            std::env::var_os("ACOLA_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        TempDir(
            tempfile::Builder::new()
                .prefix("acola-test-")
                .tempdir_in(base)
                .unwrap(),
        )
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

/// The fake transport: records every frame.
#[derive(Default)]
struct Recorder(Mutex<Vec<Vec<u8>>>);

impl Transport for Recorder {
    fn send(&self, msg: &LocalMsg<'_>) -> std::io::Result<()> {
        let mut buf = Vec::new();
        msg.encode_frame(&mut buf).unwrap();
        self.0.lock().unwrap().push(buf);
        Ok(())
    }
}

impl Recorder {
    fn take(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

fn decode(frame: &[u8]) -> LocalMsg<'_> {
    let (f, n) = Frame::split(frame).unwrap().unwrap();
    assert_eq!(n, frame.len());
    LocalMsg::decode_frame(f).unwrap()
}

fn ask(tree: &Tree, r: Request) -> Vec<Vec<u8>> {
    let rec = Recorder::default();
    serve(tree, &rec, &r).unwrap();
    rec.take()
}

fn errno_of(frames: &[Vec<u8>]) -> Option<u32> {
    match decode(&frames[0]) {
        LocalMsg::Err(e) => Some(e.errno),
        _ => None,
    }
}

/// Lists `dir` through GETDIR: (name, node, kind) per entry.
fn getdir(tree: &Tree, dir: NodeRef) -> Vec<(Vec<u8>, NodeRef, Kind)> {
    let frames = ask(
        tree,
        Request::GetDir {
            req: 1,
            dir,
            wanted: None,
            afresh: false,
        },
    );
    let mut out = Vec::new();
    for f in &frames {
        match decode(f) {
            LocalMsg::Dir(d) => out.extend(
                d.entries
                    .iter()
                    .map(|e| (e.name.to_vec(), e.node, e.attr.kind)),
            ),
            m => panic!("GETDIR answered {m:?}"),
        }
    }
    out
}

fn node(tree: &Tree, dir: NodeRef, name: &str) -> NodeRef {
    getdir(tree, dir)
        .into_iter()
        .find(|e| e.0 == name.as_bytes())
        .unwrap_or_else(|| panic!("{name} not listed"))
        .1
}

fn read_all(tree: &Tree, n: NodeRef) -> Result<Vec<u8>, u32> {
    let frames = ask(
        tree,
        Request::Read {
            req: 7,
            node: n,
            offset: 0,
            length: 0,
            whole: true,
        },
    );
    let mut out = Vec::new();
    for f in &frames {
        match decode(f) {
            LocalMsg::Data(d) => out.extend_from_slice(d.bytes),
            LocalMsg::Err(e) => return Err(e.errno),
            m => panic!("READ answered {m:?}"),
        }
    }
    Ok(out)
}

const ENOENT: u32 = 2;
const EINVAL: u32 = 22;
const EISDIR: u32 = 21;
const ESTALE: u32 = 116;
const EAGAIN: u32 = 11;
const EEXIST: u32 = 17;
const ENOTDIR: u32 = 20;
const ENOTEMPTY: u32 = 39;
const EOPNOTSUPP: u32 = 95;

fn write(p: &Path, s: &str) {
    fs::write(p, s).unwrap();
}

/// Whether `dir` ignores case.
fn case_insensitive(dir: &Path) -> bool {
    write(&dir.join("case-probe"), "");
    let r = dir.join("CASE-PROBE").exists();
    fs::remove_file(dir.join("case-probe")).unwrap();
    r
}

// ---- 4.1 node table ----

#[test]
fn resolves_nested_objects() {
    let t = TempDir::new();
    fs::create_dir_all(t.path().join("a/b")).unwrap();
    write(&t.path().join("a/b/c.txt"), "deep");
    let tree = Tree::open(t.path()).unwrap();
    let a = node(&tree, tree.root(), "a");
    let b = node(&tree, a, "b");
    let c = node(&tree, b, "c.txt");
    assert_eq!(read_all(&tree, c).unwrap(), b"deep");
    assert_eq!(tree.display(c), "a/b/c.txt");
    // The object is found again after a rename that a listing reveals.
    fs::rename(t.path().join("a/b/c.txt"), t.path().join("a/b/d.txt")).unwrap();
    assert_eq!(read_all(&tree, c), Err(ENOENT));
    assert_eq!(node(&tree, b, "d.txt"), c);
    assert_eq!(read_all(&tree, c).unwrap(), b"deep");
}

#[test]
fn names_never_leave_the_tree() {
    let t = TempDir::new();
    let outside = TempDir::new();
    write(&outside.path().join("secret"), "secret");
    fs::create_dir(t.path().join("d")).unwrap();
    symlink("..", t.path().join("up")).unwrap();
    symlink(outside.path(), t.path().join("out")).unwrap();
    let tree = Tree::open(t.path()).unwrap();
    let root = tree.root();
    for name in ["..", ".", "d/../..", "out/secret", ""] {
        let frames = ask(
            &tree,
            Request::Lookup {
                req: 1,
                dir: root,
                name: name.as_bytes().to_vec(),
            },
        );
        assert_eq!(errno_of(&frames), Some(EINVAL), "lookup of {name:?}");
    }
    let up = node(&tree, root, "up");
    let out = node(&tree, root, "out");
    for link in [up, out] {
        // A symlink is never opened as a directory nor read.
        let frames = ask(
            &tree,
            Request::GetDir {
                req: 1,
                dir: link,
                wanted: None,
                afresh: false,
            },
        );
        assert!(errno_of(&frames).is_some());
        let frames = ask(
            &tree,
            Request::Lookup {
                req: 1,
                dir: link,
                name: b"secret".to_vec(),
            },
        );
        assert!(errno_of(&frames).is_some());
        assert_eq!(read_all(&tree, link), Err(EINVAL));
    }
    // GETATTR gives the link itself, with its target.
    let frames = ask(&tree, Request::GetAttr { req: 1, node: out });
    match decode(&frames[0]) {
        LocalMsg::Attr(a) => {
            assert_eq!(a.attr.kind, Kind::Symlink);
            assert_eq!(a.attr.target, outside.path().as_os_str().as_bytes());
        }
        m => panic!("{m:?}"),
    }
    // A NodeRef never handed out is refused.
    let frames = ask(
        &tree,
        Request::GetAttr {
            req: 1,
            node: NodeRef(u64::MAX >> 2),
        },
    );
    assert_eq!(errno_of(&frames), Some(ESTALE));
}

#[cfg(target_os = "linux")]
#[test]
fn open_beneath_without_openat2() {
    let t = TempDir::new();
    fs::create_dir_all(t.path().join("a/b")).unwrap();
    symlink("a", t.path().join("l")).unwrap();
    let root = platform::open_root(t.path()).unwrap();
    let mount = platform::fstat(root.as_fd()).unwrap().mount;
    let walk = |p: &[&[u8]]| platform::open_beneath_walk(root.as_fd(), p);
    assert!(walk(&[b"a", b"b"]).is_ok());
    assert!(walk(&[b"l", b"b"]).is_err());
    assert!(platform::open_beneath(root.as_fd(), mount, &[b"l", b"b"]).is_err());
    assert!(platform::open_beneath(root.as_fd(), mount, &[b"a", b".."]).is_err());
}

#[test]
fn directory_swapped_for_a_symlink_is_not_followed() {
    let t = TempDir::new();
    let outside = TempDir::new();
    fs::create_dir(t.path().join("a")).unwrap();
    write(&t.path().join("a/f"), "inside");
    write(&outside.path().join("f"), "outside");
    let tree = Tree::open(t.path()).unwrap();
    let a = node(&tree, tree.root(), "a");
    let f = node(&tree, a, "f");
    // `a` becomes a symlink to a directory outside the tree holding a file of the same name.
    fs::rename(t.path().join("a"), t.path().join("a.old")).unwrap();
    symlink(outside.path(), t.path().join("a")).unwrap();
    let got = read_all(&tree, f);
    assert!(got.is_err(), "read through a swapped symlink: {got:?}");
    let frames = ask(
        &tree,
        Request::GetDir {
            req: 1,
            dir: a,
            wanted: None,
            afresh: false,
        },
    );
    assert!(errno_of(&frames).is_some());
}

#[test]
fn reused_name_is_another_object() {
    let t = TempDir::new();
    write(&t.path().join("f"), "one");
    let tree = Tree::open(t.path()).unwrap();
    let f = node(&tree, tree.root(), "f");
    // Keep the old inode alive so the new file gets another number.
    let _old = fs::File::open(t.path().join("f")).unwrap();
    fs::remove_file(t.path().join("f")).unwrap();
    write(&t.path().join("f"), "two");
    let frames = ask(&tree, Request::GetAttr { req: 1, node: f });
    assert_eq!(errno_of(&frames), Some(ESTALE));
    assert_eq!(read_all(&tree, f), Err(ESTALE));
}

#[test]
fn hard_links_are_one_node() {
    let t = TempDir::new();
    write(&t.path().join("a"), "same");
    fs::hard_link(t.path().join("a"), t.path().join("b")).unwrap();
    let tree = Tree::open(t.path()).unwrap();
    let a = node(&tree, tree.root(), "a");
    let b = node(&tree, tree.root(), "b");
    assert_eq!(a, b);
    // Either name finds it.
    fs::remove_file(t.path().join("b")).unwrap();
    assert_eq!(read_all(&tree, a).unwrap(), b"same");
}

/// Mount points show as empty read-only directories with ids of their own. `/dev` is one on
/// macOS and Linux.
#[test]
fn mount_points_are_empty_directories() {
    let tree = Tree::open(Path::new("/")).unwrap();
    let dev = getdir(&tree, tree.root())
        .into_iter()
        .find(|e| e.0 == b"dev")
        .unwrap();
    assert_eq!(dev.2, Kind::Dir);
    assert_ne!(dev.1.0 & (1 << 62), 0, "mount point id");
    let frames = ask(
        &tree,
        Request::GetDir {
            req: 1,
            dir: dev.1,
            wanted: None,
            afresh: false,
        },
    );
    match decode(&frames[0]) {
        LocalMsg::Dir(d) => assert!(d.entries.is_empty() && d.last),
        m => panic!("{m:?}"),
    }
    let frames = ask(
        &tree,
        Request::Lookup {
            req: 1,
            dir: dev.1,
            name: b"null".to_vec(),
        },
    );
    match decode(&frames[0]) {
        LocalMsg::Entry(e) => assert!(e.found.is_none()),
        m => panic!("{m:?}"),
    }
    let frames = ask(
        &tree,
        Request::GetAttr {
            req: 1,
            node: dev.1,
        },
    );
    match decode(&frames[0]) {
        LocalMsg::Attr(a) => assert_eq!((a.attr.kind, a.attr.mode), (Kind::Dir, 0o555)),
        m => panic!("{m:?}"),
    }
    assert_eq!(read_all(&tree, dev.1), Err(EISDIR));
    // A lookup finds the same id.
    let frames = ask(
        &tree,
        Request::Lookup {
            req: 1,
            dir: tree.root(),
            name: b"dev".to_vec(),
        },
    );
    match decode(&frames[0]) {
        LocalMsg::Entry(e) => assert_eq!(e.found.unwrap().node, dev.1),
        m => panic!("{m:?}"),
    }
}

// ---- 4.2 listings ----

const MTIME: i64 = 1_700_000_000_123_456_789;

/// A tree with every kind of entry, fixed modes and times.
fn sample_tree(root: &Path) {
    fs::create_dir(root.join("d")).unwrap();
    write(&root.join("d/e.txt"), "hello\n");
    write(&root.join("exec.sh"), "#!/bin/sh\n");
    write(&root.join("hard1"), "x");
    fs::hard_link(root.join("hard1"), root.join("hard2")).unwrap();
    write(&root.join("ünï cödé.txt"), "u");
    symlink("d/e.txt", root.join("link")).unwrap();
    symlink("/etc/hosts", root.join("abs")).unwrap();
    let fifo = CString::new(root.join("fifo").as_os_str().as_bytes()).unwrap();
    // SAFETY: NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
    for (name, mode) in [
        ("d", 0o755),
        ("exec.sh", 0o755),
        ("hard1", 0o600),
        ("ünï cödé.txt", 0o644),
        ("fifo", 0o644),
    ] {
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(mode)).unwrap();
    }
    let dir = platform::open_root(root).unwrap();
    for name in [
        "d",
        "exec.sh",
        "hard1",
        "ünï cödé.txt",
        "link",
        "abs",
        "fifo",
    ] {
        platform::set_times_at(dir.as_fd(), name.as_bytes(), Some(MTIME), Some(MTIME)).unwrap();
    }
}

/// The parts of a listing that are the same on every platform.
fn canonical(entries: &[platform::RawEntry], dir: &Path) -> String {
    let mut out = String::new();
    for e in entries {
        let s = &e.stat;
        let size = if matches!(s.kind, Kind::File | Kind::Symlink) {
            s.size.to_string()
        } else {
            "-".into()
        };
        let nlink = if s.kind == Kind::File {
            s.nlink.to_string()
        } else {
            "-".into()
        };
        let target = if s.kind == Kind::Symlink {
            fs::read_link(dir.join(std::ffi::OsStr::from_bytes(&e.name)))
                .unwrap()
                .display()
                .to_string()
        } else {
            String::new()
        };
        out.push_str(&format!(
            "{} {:?} {:o} {size} {} {nlink} {target}\n",
            String::from_utf8_lossy(&e.name),
            s.kind,
            s.mode,
            s.mtime
        ));
    }
    out
}

#[test]
fn bulk_listing_matches_readdir_and_stat() {
    let t = TempDir::new();
    sample_tree(t.path());
    for _ in 0..300 {
        // Enough entries for several bulk calls.
        let n = fs::read_dir(t.path()).unwrap().count();
        write(&t.path().join(format!("f{n:04}")), &"y".repeat(n));
    }
    let dir = platform::open_root(t.path()).unwrap();
    let mount = platform::fstat(dir.as_fd()).unwrap().mount;
    let bulk = platform::list(dir.as_fd(), mount).unwrap();
    let portable = platform::list_portable(dir.as_fd(), mount).unwrap();
    assert_eq!(bulk.len(), 308);
    for (b, p) in bulk.iter().zip(&portable) {
        let mut p = p.clone();
        if p.stat.kind == Kind::Dir {
            // Sizes and link counts of directories differ between the two calls on APFS.
            p.stat.size = b.stat.size;
            p.stat.nlink = b.stat.nlink;
        }
        assert_eq!(b, &p);
    }
    assert_eq!(bulk.len(), portable.len());
}

/// The same tree gives the same listing on macOS and Linux: this text is checked on both.
#[test]
fn listing_is_the_same_on_every_platform() {
    let t = TempDir::new();
    sample_tree(t.path());
    let dir = platform::open_root(t.path()).unwrap();
    let mount = platform::fstat(dir.as_fd()).unwrap().mount;
    let got = canonical(&platform::list(dir.as_fd(), mount).unwrap(), t.path());
    let want = "\
abs Symlink 755 10 1700000000123456789 - /etc/hosts
d Dir 755 - 1700000000123456789 - \n\
exec.sh File 755 10 1700000000123456789 1 \n\
fifo Fifo 644 - 1700000000123456789 - \n\
hard1 File 600 1 1700000000123456789 2 \n\
hard2 File 600 1 1700000000123456789 2 \n\
link Symlink 755 7 1700000000123456789 - d/e.txt
ünï cödé.txt File 644 1 1700000000123456789 1 \n";
    let got = got.replace("Symlink 777", "Symlink 755");
    assert_eq!(got, want);
}

#[test]
fn large_directories_are_paged_with_the_wanted_name_first() {
    let t = TempDir::new();
    let n = 2 * PAGE + 100;
    for i in 0..n {
        fs::File::create(t.path().join(format!("n{i:05}"))).unwrap();
    }
    let tree = Tree::open(t.path()).unwrap();
    let wanted = format!("n{:05}", PAGE * 2 + 50).into_bytes();
    let frames = ask(
        &tree,
        Request::GetDir {
            req: 3,
            dir: tree.root(),
            wanted: Some(wanted.clone()),
            afresh: false,
        },
    );
    assert_eq!(frames.len(), 3);
    let mut pages = Vec::new();
    let mut names = Vec::new();
    for f in &frames {
        let LocalMsg::Dir(d) = decode(f) else {
            panic!()
        };
        assert_eq!(d.req, Some(3));
        pages.push((d.page, d.last, d.entries.len()));
        names.extend(d.entries.iter().map(|e| e.name.to_vec()));
    }
    assert_eq!(pages[0], (2, true, 100));
    assert!(names[..100].contains(&wanted));
    assert_eq!(pages[1..], [(0, false, PAGE), (1, false, PAGE)]);
    names.sort();
    names.dedup();
    assert_eq!(names.len(), n);
}

// ---- 4.3 executor ----

#[test]
fn listings_down_to_a_directory_are_pushed() {
    let t = TempDir::new();
    fs::create_dir_all(t.path().join("a/b")).unwrap();
    write(&t.path().join("a/b/f"), "");
    let tree = Tree::open(t.path()).unwrap();
    let rec = Recorder::default();
    let b = push_path(&tree, &rec, Path::new("a/b")).unwrap();
    let listed: Vec<(NodeRef, Vec<Vec<u8>>)> = rec
        .take()
        .iter()
        .map(|f| match decode(f) {
            LocalMsg::Dir(d) => {
                assert_eq!(d.req, None);
                (d.dir, d.entries.iter().map(|e| e.name.to_vec()).collect())
            }
            m => panic!("pushed {m:?}"),
        })
        .collect();
    let a = node(&tree, tree.root(), "a");
    assert_eq!(b, node(&tree, a, "b"));
    assert_eq!(
        listed,
        [
            (tree.root(), vec![b"a".to_vec()]),
            (a, vec![b"b".to_vec()]),
            (b, vec![b"f".to_vec()]),
        ]
    );
    assert!(push_path(&tree, &rec, Path::new("a/b/f")).is_err());
    assert!(push_path(&tree, &rec, Path::new("a/x")).is_err());
}

#[test]
fn lookups_attributes_and_reads() {
    let t = TempDir::new();
    let big: Vec<u8> = (0..(CHUNK * 2 + 1000)).map(|i| (i % 251) as u8).collect();
    fs::write(t.path().join("big"), &big).unwrap();
    write(&t.path().join("small"), "small file");
    let tree = Tree::open(t.path()).unwrap();
    let root = tree.root();

    let frames = ask(
        &tree,
        Request::Lookup {
            req: 4,
            dir: root,
            name: b"missing".to_vec(),
        },
    );
    let LocalMsg::Entry(e) = decode(&frames[0]) else {
        panic!()
    };
    assert_eq!((e.req, e.found), (4, None));

    let frames = ask(
        &tree,
        Request::Lookup {
            req: 5,
            dir: root,
            name: b"big".to_vec(),
        },
    );
    let LocalMsg::Entry(e) = decode(&frames[0]) else {
        panic!()
    };
    let found = e.found.unwrap();
    assert_eq!(
        (found.attr.kind, found.attr.size),
        (Kind::File, big.len() as u64)
    );
    let big_node = found.node;
    let version = found.attr.ctime as u64;

    // Whole file: chunks of CHUNK bytes, eof on the last.
    let frames = ask(
        &tree,
        Request::Read {
            req: 6,
            node: big_node,
            offset: 0,
            length: 0,
            whole: true,
        },
    );
    assert_eq!(frames.len(), 3);
    let mut got = Vec::new();
    for (i, f) in frames.iter().enumerate() {
        let LocalMsg::Data(d) = decode(f) else {
            panic!()
        };
        assert_eq!(
            (d.req, d.version, d.offset, d.eof),
            (Some(6), version, got.len() as u64, i == 2)
        );
        got.extend_from_slice(d.bytes);
    }
    assert_eq!(got, big);

    // A range in the middle, and one past the end.
    let frames = ask(
        &tree,
        Request::Read {
            req: 8,
            node: big_node,
            offset: 1000,
            length: 5000,
            whole: false,
        },
    );
    let LocalMsg::Data(d) = decode(&frames[0]) else {
        panic!()
    };
    assert_eq!((d.offset, d.eof, d.bytes), (1000, false, &big[1000..6000]));
    let frames = ask(
        &tree,
        Request::Read {
            req: 9,
            node: big_node,
            offset: 1 << 40,
            length: 10,
            whole: false,
        },
    );
    let LocalMsg::Data(d) = decode(&frames[0]) else {
        panic!()
    };
    assert_eq!(
        (d.offset, d.eof, d.bytes.len()),
        (big.len() as u64, true, 0)
    );

    // A changed file is sent at its new version; the remote compares.
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::OpenOptions::new()
        .append(true)
        .open(t.path().join("big"))
        .unwrap();
    fs::write(t.path().join("big"), "new").unwrap();
    let frames = ask(
        &tree,
        Request::Read {
            req: 10,
            node: big_node,
            offset: 0,
            length: 0,
            whole: true,
        },
    );
    let LocalMsg::Data(d) = decode(&frames[0]) else {
        panic!()
    };
    assert_ne!(d.version, version);
    assert_eq!((d.bytes, d.eof), (&b"new"[..], true));

    let frames = ask(
        &tree,
        Request::GetAttr {
            req: 11,
            node: root,
        },
    );
    let LocalMsg::Attr(a) = decode(&frames[0]) else {
        panic!()
    };
    assert_eq!((a.req, a.node, a.attr.kind), (11, root, Kind::Dir));

    let frames = ask(
        &tree,
        Request::Read {
            req: 12,
            node: root,
            offset: 0,
            length: 1,
            whole: false,
        },
    );
    assert_eq!(errno_of(&frames), Some(EISDIR));
}

/// A transport that records frames and runs `then` with the number sent so far after each send,
/// and records how many had been sent at each wait for room; `full` fails the waits.
struct Watched {
    rec: Recorder,
    then: Box<dyn Fn(usize) + Send + Sync>,
    waits: Mutex<Vec<usize>>,
    full: bool,
    /// The lengths replies were planned for, and each piece's plan: lane n for the n-th.
    plans: Mutex<Vec<u64>>,
    replies: Mutex<Vec<Reply>>,
}

impl Watched {
    fn new(then: impl Fn(usize) + Send + Sync + 'static) -> Watched {
        Watched {
            rec: Recorder::default(),
            then: Box::new(then),
            waits: Mutex::default(),
            full: false,
            plans: Mutex::default(),
            replies: Mutex::default(),
        }
    }

    fn serve(&self, tree: &Tree, r: Request) -> std::io::Result<Vec<Vec<u8>>> {
        serve(tree, self, &r)?;
        Ok(self.rec.take())
    }
}

impl Transport for Watched {
    fn send(&self, msg: &LocalMsg<'_>) -> std::io::Result<()> {
        self.rec.send(msg)?;
        (self.then)(self.rec.0.lock().unwrap().len());
        Ok(())
    }

    fn reply(&self, length: u64) -> Reply {
        let mut plans = self.plans.lock().unwrap();
        plans.push(length);
        Reply(Some(plans.len() as u32))
    }

    fn send_reply(&self, msg: &LocalMsg<'_>, reply: Reply) -> std::io::Result<()> {
        self.replies.lock().unwrap().push(reply);
        self.send(msg)
    }

    fn wait_room(&self) -> std::io::Result<()> {
        self.waits
            .lock()
            .unwrap()
            .push(self.rec.0.lock().unwrap().len());
        match self.full {
            true => Err(std::io::Error::other("ending")),
            false => Ok(()),
        }
    }
}

/// DATA pieces as (offset, version, eof, bytes); panics at another message.
fn pieces(frames: &[Vec<u8>]) -> Vec<(u64, u64, bool, Vec<u8>)> {
    frames
        .iter()
        .map(|f| match decode(f) {
            LocalMsg::Data(d) => (d.offset, d.version, d.eof, d.bytes.to_vec()),
            m => panic!("READ answered {m:?}"),
        })
        .collect()
}

/// The bytes of DATA pieces, in order.
fn joined(pieces: &[(u64, u64, bool, Vec<u8>)]) -> Vec<u8> {
    pieces.iter().flat_map(|p| p.3.iter().copied()).collect()
}

fn whole(req: u64, node: NodeRef) -> Request {
    Request::Read {
        req,
        node,
        offset: 0,
        length: 0,
        whole: true,
    }
}

#[test]
fn a_large_whole_read_waits_for_room_after_the_first_pieces() {
    let t = TempDir::new();
    let data: Vec<u8> = (0..CHUNK * 6 + 10).map(|i| (i % 253) as u8).collect();
    fs::write(t.path().join("big"), &data).unwrap();
    fs::write(t.path().join("mib"), &data[..CHUNK * 4]).unwrap();
    let tree = Tree::open(t.path()).unwrap();
    let (big, mib) = (
        node(&tree, tree.root(), "big"),
        node(&tree, tree.root(), "mib"),
    );

    let w = Watched::new(|_| {});
    let got = pieces(&w.serve(&tree, whole(1, big)).unwrap());
    assert_eq!(got.len(), 7);
    assert_eq!(joined(&got), data);
    assert_eq!(*w.waits.lock().unwrap(), [4, 5, 6], "before pieces 5 to 7");

    // 1 MiB, and a range of any length, never wait.
    let w = Watched::new(|_| {});
    assert_eq!(pieces(&w.serve(&tree, whole(2, mib)).unwrap()).len(), 4);
    let range = Request::Read {
        req: 3,
        node: big,
        offset: 0,
        length: data.len() as u64,
        whole: false,
    };
    assert_eq!(pieces(&w.serve(&tree, range).unwrap()).len(), 7);
    assert!(w.waits.lock().unwrap().is_empty());

    // A session that ends while the read waits: no more pieces and no reply.
    let mut w = Watched::new(|_| {});
    w.full = true;
    assert!(w.serve(&tree, whole(4, big)).is_err());
    assert_eq!(w.rec.take().len(), 4);
}

#[test]
fn a_file_changing_during_a_whole_read_is_sent_again_at_its_new_version() {
    let t = TempDir::new();
    let path = t.path().join("f");
    let old: Vec<u8> = vec![1; CHUNK * 3];
    let new: Vec<u8> = vec![2; CHUNK * 2 + 5];
    fs::write(&path, &old).unwrap();
    let tree = Tree::open(t.path()).unwrap();
    let f = node(&tree, tree.root(), "f");
    // ctime may have a coarse granularity: a rewrite must change it.
    let rewrite = |p: PathBuf, bytes: Vec<u8>| {
        move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            fs::write(&p, &bytes).unwrap();
        }
    };

    // Changed after the first piece: sent again from offset 0, the old piece first.
    let change = rewrite(path.clone(), new.clone());
    let w = Watched::new(move |sent| {
        if sent == 1 {
            change();
        }
    });
    let got = pieces(&w.serve(&tree, whole(1, f)).unwrap());
    let offsets: Vec<(u64, bool)> = got.iter().map(|p| (p.0, p.2)).collect();
    let c = CHUNK as u64;
    assert_eq!(offsets, [(0, false), (0, false), (c, false), (2 * c, true)]);
    // One plan for the reply, from its first piece; the restart keeps its lane (D7).
    assert_eq!(*w.plans.lock().unwrap(), [old.len() as u64]);
    assert_eq!(*w.replies.lock().unwrap(), [Reply(Some(1)); 4]);
    assert_ne!(got[0].1, got[1].1, "the old version, then the new");
    assert!(got[1..].iter().all(|p| p.1 == got[1].1));
    assert_eq!(got[0].3, old[..CHUNK]);
    assert_eq!(joined(&got[1..]), new);

    // Changed after every piece: it gives up with EAGAIN after three restarts.
    fs::write(&path, &old).unwrap();
    let change = rewrite(path.clone(), old.clone());
    let w = Watched::new(move |_| change());
    let frames = w.serve(&tree, whole(2, f)).unwrap();
    let (data, err) = frames.split_at(frames.len() - 1);
    assert!(pieces(data).iter().all(|p| p.0 == 0), "each from offset 0");
    assert_eq!(data.len(), 4);
    assert_eq!(errno_of(err), Some(EAGAIN));

    // A range goes on at the new version; cut below where it is, it ends with an empty piece.
    fs::write(&path, &old).unwrap();
    let change = rewrite(path.clone(), vec![3; 10]);
    let w = Watched::new(move |sent| {
        if sent == 1 {
            change();
        }
    });
    let range = Request::Read {
        req: 3,
        node: f,
        offset: 0,
        length: 3 * c,
        whole: false,
    };
    let got = pieces(&w.serve(&tree, range).unwrap());
    assert_eq!(got.len(), 2);
    assert_eq!((got[0].0, got[0].2, got[0].3.len()), (0, false, CHUNK));
    assert_eq!((got[1].0, got[1].2, got[1].3.len()), (10, true, 0));
    assert_ne!(got[0].1, got[1].1);
}

#[test]
fn a_whole_read_restarts_only_at_a_new_version() {
    use crate::serve::{Whole, whole_next};
    assert_eq!(whole_next((5, 100), (5, 100)), Whole::Send);
    assert_eq!(whole_next((5, 100), (6, 100)), Whole::Restart);
    assert_eq!(whole_next((5, 100), (6, 300)), Whole::Restart);
    // Appended within one tick of the ctime: a restart the remote could not tell apart.
    assert_eq!(whole_next((5, 100), (5, 300)), Whole::Fail);
}

#[test]
fn messages_become_requests() {
    use acola_proto::{GetDir, Read, RemoteMsg};
    let m = RemoteMsg::GetDir(GetDir {
        req: 1,
        dir: NodeRef(2),
        cached: None,
        wanted: Some(b"x"),
        afresh: None,
    });
    assert_eq!(
        Request::from_msg(&m),
        Some(Request::GetDir {
            req: 1,
            dir: NodeRef(2),
            wanted: Some(b"x".to_vec()),
            afresh: false,
        })
    );
    let m = RemoteMsg::Read(Read {
        req: 3,
        node: NodeRef(4),
        version: 5,
        offset: 6,
        length: 7,
        whole: true,
    });
    assert_eq!(
        Request::from_msg(&m),
        Some(Request::Read {
            req: 3,
            node: NodeRef(4),
            offset: 6,
            length: 7,
            whole: true
        })
    );
    assert_eq!(
        Request::from_msg(&RemoteMsg::Bye(acola_proto::Bye {})),
        None
    );
}

#[test]
fn pool_answers_every_request() {
    let t = TempDir::new();
    for i in 0..50 {
        fs::create_dir(t.path().join(format!("d{i}"))).unwrap();
        write(&t.path().join(format!("d{i}/f")), &format!("file {i}"));
    }
    let tree = Arc::new(Tree::open(t.path()).unwrap());
    let dirs = getdir(&tree, tree.root());
    let rec = Arc::new(Recorder::default());
    let pool = Pool::new(tree.clone(), rec.clone(), 8).unwrap();
    for (i, (_, d, _)) in dirs.iter().enumerate() {
        pool.submit(Request::GetDir {
            req: i as u64,
            dir: *d,
            wanted: None,
            afresh: false,
        });
        pool.submit(Request::Lookup {
            req: 1000 + i as u64,
            dir: *d,
            name: b"f".to_vec(),
        });
        pool.submit(Request::Lookup {
            req: 2000 + i as u64,
            dir: *d,
            name: b"nope".to_vec(),
        });
    }
    drop(pool);
    let frames = rec.take();
    let mut reqs: Vec<u64> = frames
        .iter()
        .map(|f| match decode(f) {
            LocalMsg::Dir(d) => {
                assert_eq!(d.entries.len(), 1);
                d.req.unwrap()
            }
            LocalMsg::Entry(e) => {
                assert_eq!(e.found.is_some(), e.req < 2000);
                e.req
            }
            m => panic!("{m:?}"),
        })
        .collect();
    reqs.sort();
    let want: Vec<u64> = (0..50).chain(1000..1050).chain(2000..2050).collect();
    assert_eq!(reqs, want);
}

#[test]
fn a_failed_spawn_is_an_error_and_stops_the_others() {
    let t = TempDir::new();
    let tree = Arc::new(Tree::open(t.path()).unwrap());
    let rec = Arc::new(Recorder::default());
    let stopped = Arc::new(AtomicUsize::new(0));
    let s = stopped.clone();
    let r = Pool::with_spawner(tree, rec, 4, move |i, work| {
        if i == 2 {
            return Err(std::io::Error::other("no threads left"));
        }
        let s = s.clone();
        Ok(std::thread::spawn(move || {
            work();
            s.fetch_add(1, Ordering::SeqCst);
        }))
    });
    let e = r.err().expect("a failed spawn is an error");
    assert_eq!(e.to_string(), "no threads left");
    // Both workers started were stopped and joined before the error came back.
    assert_eq!(stopped.load(Ordering::SeqCst), 2);
}

// ---- 7.8 metadata breadth ----

/// Every directory of the tree by node, as a path relative to the root ("" for the root).
fn dir_paths(tree: &Tree) -> HashMap<NodeRef, String> {
    let mut out = HashMap::from([(tree.root(), String::new())]);
    let mut todo = vec![(tree.root(), String::new())];
    while let Some((dir, path)) = todo.pop() {
        for (name, node, kind) in getdir(tree, dir) {
            if kind == Kind::Dir {
                let name = String::from_utf8(name).unwrap();
                let p = if path.is_empty() {
                    name
                } else {
                    format!("{path}/{name}")
                };
                out.insert(node, p.clone());
                todo.push((node, p));
            }
        }
    }
    out
}

/// The paths of the directories whose listings were pushed, in order; answers are left out.
fn pushed_paths(rec: &Recorder, paths: &HashMap<NodeRef, String>) -> Vec<String> {
    rec.take()
        .iter()
        .filter_map(|f| match decode(f) {
            LocalMsg::Dir(d) if d.req.is_none() && d.page == 0 => Some(paths[&d.dir].clone()),
            _ => None,
        })
        .collect()
}

/// A tree with a working directory `w`, output directories `out` and `w/w2`, and `.git`.
fn breadth_tree(root: &Path) -> Arc<Tree> {
    for d in [
        "a/a1",
        "a/a2/x",
        "w/w1/w11",
        "w/w2/y",
        ".git/objects/00",
        "out/o1",
        "z",
    ] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    write(&root.join("a/f"), "");
    Arc::new(Tree::open(root).unwrap())
}

/// A walk from `workdir` whose pushes `rec` records, after the listings down to `workdir`; the
/// transport the I/O threads would use.
fn walk(
    tree: &Arc<Tree>,
    workdir: &str,
    cap: u64,
    rec: &Arc<Recorder>,
) -> (Breadth, Arc<dyn Transport>) {
    walk_with(tree, workdir, cap, None, rec)
}

/// [`walk`] with the files `matcher` names pushed.
fn walk_with(
    tree: &Arc<Tree>,
    workdir: &str,
    cap: u64,
    matcher: Option<breadth::Matcher>,
    rec: &Arc<Recorder>,
) -> (Breadth, Arc<dyn Transport>) {
    let outputs = [PathBuf::from("out"), PathBuf::from("w/w2")];
    let b = Breadth::new(tree.clone(), Path::new(workdir), outputs, matcher, cap);
    let tap = b.tap(rec.clone());
    push_path(tree, &*tap, Path::new(workdir)).unwrap();
    rec.take();
    (b, tap)
}

#[test]
fn breadth_pushes_the_workdir_first_then_the_rest_and_git_last() {
    let t = TempDir::new();
    let tree = breadth_tree(t.path());
    let paths = dir_paths(&tree);
    let rec = Arc::new(Recorder::default());
    let (mut b, _) = walk(&tree, "w", breadth::CAP, &rec);
    b.start(rec.clone(), Arc::default(), 1).unwrap();
    let stats = b.join();
    assert_eq!(
        pushed_paths(&rec, &paths),
        [
            "w/w1",
            "w/w1/w11",
            "a",
            "z",
            "a/a1",
            "a/a2",
            "a/a2/x",
            ".git",
            ".git/objects",
            ".git/objects/00",
        ]
    );
    assert_eq!(stats.listings, 10);
    // Down to `w`: 5 + 2; then w1: w11; a: a1, a2, f; a/a2: x; .git: objects; objects: 00.
    assert_eq!(stats.entries, 7 + 1 + 3 + 1 + 1 + 1);
}

#[test]
fn breadth_puts_what_the_build_asks_for_first_and_pauses_for_requests() {
    let t = TempDir::new();
    let tree = breadth_tree(t.path());
    let paths = dir_paths(&tree);
    let rec = Arc::new(Recorder::default());
    let (mut b, tap) = walk(&tree, "w", breadth::CAP, &rec);
    // A request waits: the walk pauses before its first listing.
    let waiting = Arc::new(AtomicUsize::new(1));
    b.start(rec.clone(), waiting.clone(), 1).unwrap();
    let a = *paths.iter().find(|(_, p)| *p == "a").unwrap().0;
    // The build lists `a`, then looks `z` up: their subdirectories go first, the newest first.
    let pool = Pool::new(tree.clone(), tap, 1).unwrap();
    pool.submit(Request::GetDir {
        req: 1,
        dir: a,
        wanted: None,
        afresh: false,
    });
    pool.submit(Request::Lookup {
        req: 2,
        dir: tree.root(),
        name: b"z".to_vec(),
    });
    drop(pool);
    std::thread::sleep(std::time::Duration::from_millis(20));
    assert!(
        pushed_paths(&rec, &paths).is_empty(),
        "pushed while a request waited"
    );
    waiting.store(0, Ordering::SeqCst);
    let stats = b.join();
    // `a` itself went as the answer, not again.
    assert_eq!(
        pushed_paths(&rec, &paths),
        [
            "z",
            "a/a1",
            "a/a2",
            "w/w1",
            "w/w1/w11",
            "a/a2/x",
            ".git",
            ".git/objects",
            ".git/objects/00",
        ]
    );
    assert_eq!(stats.pauses, 1);
}

#[test]
fn breadth_stops_at_its_cap() {
    let t = TempDir::new();
    let tree = breadth_tree(t.path());
    let paths = dir_paths(&tree);
    let rec = Arc::new(Recorder::default());
    // The root's 5 entries, then `a`'s 3 reach the cap.
    let (mut b, _) = walk(&tree, "", 8, &rec);
    b.start(rec.clone(), Arc::default(), 1).unwrap();
    let stats = b.join();
    assert_eq!(stats.listings, 1);
    assert_eq!(pushed_paths(&rec, &paths), ["a"]);
}

#[test]
fn breadth_threads_push_every_listing_once_after_its_parent() {
    let t = TempDir::new();
    for i in 0..8 {
        for j in 0..8 {
            fs::create_dir_all(t.path().join(format!("d{i}/e{j}/f"))).unwrap();
        }
    }
    let tree = Arc::new(Tree::open(t.path()).unwrap());
    let paths = dir_paths(&tree);
    let rec = Arc::new(Recorder::default());
    let (mut b, _) = walk(&tree, "", breadth::CAP, &rec);
    b.start(rec.clone(), Arc::default(), 4).unwrap();
    b.join();
    let order = pushed_paths(&rec, &paths);
    assert_eq!(
        order.len(),
        paths.len() - 1,
        "every directory but the root, once"
    );
    let mut seen = HashSet::from([String::new()]);
    for p in &order {
        let parent = p.rsplit_once('/').map_or("", |(d, _)| d);
        assert!(seen.contains(parent), "{p} before its parent");
        assert!(seen.insert(p.clone()), "{p} twice");
    }
}

// ---- 7.9 file push ----

/// Names `Kconfig*` files at any depth, and everything in the directory `docs`.
fn kconfig() -> breadth::Matcher {
    Arc::new(|p: &Path| {
        p.starts_with("docs")
            || p.file_name()
                .is_some_and(|n| n.as_bytes().starts_with(b"Kconfig"))
    })
}

/// What the walk sent, in order: `D path` for a pushed listing, `F path` for pushed contents.
fn pushed_items(rec: &Recorder, tree: &Tree) -> Vec<String> {
    rec.take()
        .iter()
        .filter_map(|f| match decode(f) {
            LocalMsg::Dir(d) if d.req.is_none() && d.page == 0 => {
                Some(format!("D {}", tree.display(d.dir)))
            }
            LocalMsg::Data(d) if d.req.is_none() => {
                assert!(d.offset == 0 && d.eof);
                Some(format!("F {} {}", tree.display(d.node), d.bytes.len()))
            }
            _ => None,
        })
        .collect()
}

fn file_push_tree(root: &Path) -> Arc<Tree> {
    for d in ["a/b", "docs/sub", "out", "w"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    for (f, s) in [
        ("Kconfig", "k"),
        ("a/Kconfig.debug", "kd"),
        ("a/f", "f"),
        ("a/Kconfig.empty", ""),
        ("a/b/Kconfig", "kb"),
        ("docs/x", "x"),
        ("docs/sub/y", "y"),
        ("out/Kconfig", "o"),
    ] {
        write(&root.join(f), s);
    }
    fs::write(
        root.join("a/Kconfig.big"),
        vec![b'x'; breadth::FILE_MAX as usize + 1],
    )
    .unwrap();
    Arc::new(Tree::open(root).unwrap())
}

#[test]
fn file_push_follows_each_listing() {
    let t = TempDir::new();
    let tree = file_push_tree(t.path());
    let rec = Arc::new(Recorder::default());
    let (mut b, _) = walk_with(&tree, "", breadth::CAP, Some(kconfig()), &rec);
    b.start(rec.clone(), Arc::default(), 1).unwrap();
    let stats = b.join();
    // The root's file before any listing; each listing's files right after it. Not pushed: the
    // empty and the big file, `a/f`, and the output directory's.
    assert_eq!(
        pushed_items(&rec, &tree),
        [
            "F Kconfig 1",
            "D a",
            "F a/Kconfig.debug 2",
            "D docs",
            "F docs/x 1",
            "D w",
            "D a/b",
            "F a/b/Kconfig 2",
            "D docs/sub",
            "F docs/sub/y 1",
        ]
    );
    assert_eq!((stats.files, stats.file_bytes), (5, 7));
}

#[test]
fn file_push_skips_what_the_build_read() {
    let t = TempDir::new();
    let tree = file_push_tree(t.path());
    let rec = Arc::new(Recorder::default());
    let (mut b, tap) = walk_with(&tree, "", breadth::CAP, Some(kconfig()), &rec);
    let a = node(&tree, tree.root(), "a");
    let debug = node(&tree, a, "Kconfig.debug");
    // Read by the build, through the tap, before the walk reaches `a`.
    serve(&tree, &*tap, &whole(9, debug)).unwrap();
    rec.take();
    b.start(rec.clone(), Arc::default(), 1).unwrap();
    let stats = b.join();
    let items = pushed_items(&rec, &tree);
    assert!(
        !items.iter().any(|i| i.contains("Kconfig.debug")),
        "{items:?}"
    );
    assert!(items.contains(&"F a/b/Kconfig 2".to_string()), "{items:?}");
    // `Kconfig`, `a/b/Kconfig`, `docs/x` and `docs/sub/y`.
    assert_eq!(stats.files, 4);
}

#[test]
fn a_file_grown_after_its_listing_sends_one_piece() {
    let t = TempDir::new();
    let tree = file_push_tree(t.path());
    let rec = Arc::new(Recorder::default());
    let (mut b, _) = walk_with(&tree, "", breadth::CAP, Some(kconfig()), &rec);
    // Listed at 1 byte, 3 chunks now.
    fs::write(t.path().join("Kconfig"), vec![b'k'; 3 * CHUNK]).unwrap();
    b.start(rec.clone(), Arc::default(), 1).unwrap();
    b.join();
    let root_file = node(&tree, tree.root(), "Kconfig");
    let pieces: Vec<(u64, bool, usize)> = rec
        .take()
        .iter()
        .filter_map(|f| match decode(f) {
            LocalMsg::Data(d) if d.node == root_file => Some((d.offset, d.eof, d.bytes.len())),
            _ => None,
        })
        .collect();
    assert_eq!(pieces, [(0, false, CHUNK)]);
}

#[test]
fn file_push_needs_patterns() {
    let t = TempDir::new();
    let tree = file_push_tree(t.path());
    let rec = Arc::new(Recorder::default());
    let (mut b, _) = walk(&tree, "", breadth::CAP, &rec);
    b.start(rec.clone(), Arc::default(), 1).unwrap();
    let stats = b.join();
    assert!(!pushed_items(&rec, &tree).iter().any(|i| i.starts_with('F')));
    assert_eq!(stats.files, 0);
}

// ---- 4.4 applier ----

const R: u64 = NodeRef::REMOTE;

fn applier(t: &TempDir) -> (Arc<Tree>, Applier) {
    let tree = Arc::new(Tree::open(t.path()).unwrap());
    let a = Applier::new(tree.clone());
    (tree, a)
}

fn create(seq: u64, parent: NodeRef, name: &str, obj: u64) -> Op {
    Op {
        seq,
        kind: OpKind::Create {
            parent,
            name: name.into(),
            object: NodeRef(R | obj),
            mode: 0o755,
        },
    }
}

fn close(seq: u64, obj: NodeRef, content: u64, size: u64) -> Op {
    Op {
        seq,
        kind: OpKind::CloseWrite {
            object: obj,
            content,
            size,
            hash: None,
            delta: false,
        },
    }
}

/// Entries of `dir` other than temporary files, which must not be there.
fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    assert!(
        !v.iter().any(|n| n.starts_with(".acola-")),
        "temporary files left: {v:?}"
    );
    v
}

/// A client killed between a CLOSE_WRITE and its time leaves no file that the next build would
/// take for one changed here, whichever comes last: content, time or another operation.
#[test]
fn a_file_is_placed_with_its_time() {
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let mtime = |n: &str| fs::metadata(t.path().join(n)).ok().map(|m| m.mtime_nsec());
    a.journal(create(1, root, "empty", 1));
    a.journal(close(2, NodeRef(R | 1), 1, 0));
    assert!(names(t.path()).is_empty());
    assert_eq!(a.report().seq, 1, "not applied yet");
    a.journal(set_mtime(3, NodeRef(R | 1)));
    assert_eq!(mtime("empty"), Some(123_456_789));
    assert_eq!(a.report().outputs.len(), 1);

    a.journal(create(4, root, "early", 2));
    a.data(2, 0, b"abc");
    a.journal(close(5, NodeRef(R | 2), 2, 3));
    assert_eq!(mtime("early"), None);
    a.journal(set_mtime(6, NodeRef(R | 2)));
    assert_eq!(mtime("early"), Some(123_456_789));

    // Its name moves on: placed first, as the journal has it.
    a.journal(create(7, root, "a", 3));
    a.journal(close(8, NodeRef(R | 3), 3, 0));
    a.journal(rename(9, root, "a", root, "b"));
    assert_eq!(names(t.path()), ["b", "early", "empty"]);
    a.journal(create(10, root, "last", 4));
    a.journal(close(11, NodeRef(R | 4), 4, 0));
    assert_eq!(a.finish().len(), 1, "its time never came");
    assert_eq!(names(t.path()), ["b", "early", "empty"]);
}

/// After PLAIN (overlay-mode V5), a refused overlay's results are applied without a sync.
#[test]
fn results_after_plain_are_not_synced() {
    // The file is pending from its CREATE (1); with PLAIN after 1 it is synced.
    for (plain_after, synced) in [(u64::MAX, true), (2, true), (1, true), (0, false)] {
        let t = TempDir::new();
        let data = TempDir::new();
        let (log, _) =
            crate::templog::TempLog::open(&data.path().join("pending"), t.path()).unwrap();
        let tree = Arc::new(Tree::open(t.path()).unwrap());
        let root = tree.root();
        let mut a = Applier::new(tree.clone()).durable(
            Some(log),
            Arc::new(std::sync::atomic::AtomicU64::new(plain_after)),
        );
        a.journal(create(1, root, "out", 1));
        a.journal(close(2, NodeRef(R | 1), 9, 2));
        a.journal(set_mtime(3, NodeRef(R | 1)));
        a.data(9, 0, b"hi");
        assert_eq!(fs::read(t.path().join("out")).unwrap(), b"hi");
        assert_eq!(a.synced(), synced, "plain after {plain_after}");
        // Nor are their temporary files recorded.
        let noted = fs::metadata(data.path().join("pending")).unwrap().len() > 0;
        assert_eq!(noted, synced, "plain after {plain_after}");
        assert!(a.finish().is_empty());
    }
}

/// Overlay-mode task 4.1: the cost of durable applies, 10,000 small results with and without
/// the syncs. A measurement: `cargo test -p acola-local --release -- --ignored apply_cost
/// --nocapture` on the client.
#[test]
#[ignore]
fn apply_cost() {
    const N: u64 = 10_000;
    const PER_DIR: u64 = 100;
    for durable in [false, true, false, true] {
        let t = TempDir::new();
        let data = TempDir::new();
        let tree = Arc::new(Tree::open(t.path()).unwrap());
        let root = tree.root();
        let mut a = Applier::new(tree.clone());
        if durable {
            let (log, _) =
                crate::templog::TempLog::open(&data.path().join("pending"), t.path()).unwrap();
            a = a.durable(
                Some(log),
                Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX)),
            );
        }
        let body = [b'x'; 200];
        let start = std::time::Instant::now();
        let mut seq = 0;
        let mut next = || {
            seq += 1;
            seq
        };
        for d in 0..N / PER_DIR {
            let dir = 1_000_000 + d;
            a.journal(Op {
                seq: next(),
                kind: OpKind::Mkdir {
                    parent: root,
                    name: format!("d{d}").into(),
                    object: NodeRef(R | dir),
                    mode: 0o755,
                },
            });
            for i in 0..PER_DIR {
                let obj = d * PER_DIR + i + 1;
                a.journal(create(next(), NodeRef(R | dir), &format!("f{i}"), obj));
                a.journal(close(next(), NodeRef(R | obj), obj, body.len() as u64));
                a.data(obj, 0, &body);
            }
        }
        assert!(a.finish().is_empty());
        let took = start.elapsed();
        assert_eq!(
            fs::read_dir(t.path().join("d0")).unwrap().count(),
            PER_DIR as usize
        );
        println!(
            "apply_cost: {N} results, durable {durable}: {:.2} s ({:.0} µs each)",
            took.as_secs_f64(),
            took.as_secs_f64() * 1e6 / N as f64
        );
    }
}

#[test]
fn output_appears_whole_with_mode_and_time() {
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    a.journal(create(1, root, "out", 1));
    a.journal(close(2, NodeRef(R | 1), 9, 10));
    a.journal(Op {
        seq: 3,
        kind: OpKind::SetAttr {
            object: NodeRef(R | 1),
            mode: None,
            size: None,
            atime: None,
            mtime: Some(MTIME),
        },
    });
    a.data(9, 0, b"hello");
    assert!(!t.path().join("out").exists(), "partial content visible");
    assert_eq!(a.report().seq, 1);
    a.data(9, 5, b"world");
    let out = t.path().join("out");
    assert_eq!(fs::read(&out).unwrap(), b"helloworld");
    let md = fs::metadata(&out).unwrap();
    assert_eq!(md.permissions().mode() & 0o7777, 0o755);
    let st = platform::stat_at(platform::open_root(t.path()).unwrap().as_fd(), b"out").unwrap();
    assert_eq!(st.mtime, MTIME);
    let r = a.report();
    assert_eq!(r.seq, 3);
    assert!(r.errors.is_empty());
    assert_eq!(r.outputs.len(), 1);
    assert_eq!(
        (
            r.outputs[0].content,
            r.outputs[0].node.0,
            r.outputs[0].version
        ),
        (9, st.ino, st.version())
    );
    assert!(a.finish().is_empty());
    assert_eq!(names(t.path()), ["out"]);
}

#[test]
fn write_then_rename_sends_one_file() {
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    // Data before CLOSE_WRITE, and the journal out of order.
    a.data(5, 0, b"abc");
    a.journal(Op {
        seq: 3,
        kind: OpKind::Rename {
            parent: root,
            name: b"out.tmp".to_vec(),
            new_parent: root,
            new_name: b"out".to_vec(),
            flags: 0,
        },
    });
    a.journal(close(2, NodeRef(R | 1), 5, 3));
    assert!(!t.path().join("out.tmp").exists());
    a.journal(create(1, root, "out.tmp", 1));
    assert_eq!(fs::read(t.path().join("out")).unwrap(), b"abc");
    assert!(a.finish().is_empty());
    assert_eq!(names(t.path()), ["out"]);
}

#[test]
fn removed_before_upload_is_never_written() {
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    a.journal(create(1, root, "tmp", 1));
    a.journal(close(2, NodeRef(R | 1), 5, 3));
    a.journal(Op {
        seq: 3,
        kind: OpKind::Unlink {
            parent: root,
            name: b"tmp".to_vec(),
        },
    });
    a.data(5, 0, b"abc");
    assert_eq!(a.report().seq, 3);
    assert!(a.finish().is_empty());
    assert!(names(t.path()).is_empty());
}

#[test]
fn rewrite_of_an_existing_file_replaces_it() {
    let t = TempDir::new();
    write(&t.path().join("f"), "old content");
    fs::set_permissions(t.path().join("f"), fs::Permissions::from_mode(0o640)).unwrap();
    let (tree, mut a) = applier(&t);
    let f = node(&tree, tree.root(), "f");
    a.journal(close(1, f, 3, 3));
    a.journal(set_mtime(2, f));
    a.data(3, 0, b"new");
    assert_eq!(fs::read(t.path().join("f")).unwrap(), b"new");
    assert_eq!(
        fs::metadata(t.path().join("f"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    assert!(a.finish().is_empty());
}

#[test]
fn rewrite_with_the_same_content_keeps_the_file() {
    let t = TempDir::new();
    write(&t.path().join("same"), "unchanged");
    write(&t.path().join("other"), "old stuff");
    let ino = fs::metadata(t.path().join("same")).unwrap().ino();
    let (tree, mut a) = applier(&t);
    let hashed = |obj, content, text: &str| {
        let mut op = close(content, obj, content, text.len() as u64);
        if let OpKind::CloseWrite { hash, .. } = &mut op.kind {
            *hash = Some(*blake3::hash(text.as_bytes()).as_bytes());
        }
        op
    };
    a.journal(hashed(node(&tree, tree.root(), "same"), 1, "unchanged"));
    let other = node(&tree, tree.root(), "other");
    a.journal(hashed(other, 2, "new stuff"));
    a.journal(set_mtime(3, other));
    let r = a.report();
    let have: Vec<_> = r.hashed.iter().map(|h| (h.content, h.have)).collect();
    assert_eq!(have, [(1, true), (2, false)]);
    a.data(2, 0, b"new stuff");
    assert_eq!(fs::metadata(t.path().join("same")).unwrap().ino(), ino);
    assert_eq!(fs::read(t.path().join("other")).unwrap(), b"new stuff");
    assert!(a.finish().is_empty());
}

#[test]
fn nothing_is_written_after_finish() {
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    a.journal(create(1, root, "out", 1));
    a.journal(close(2, NodeRef(R | 1), 9, 10));
    let failures = a.finish().to_vec();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].detail.contains("content never arrived"));
    // Late results, as after a second Ctrl-C: no temporary file, no new name.
    a.data(9, 0, b"0123456789");
    a.data(10, 0, b"unknown content");
    a.journal(Op {
        seq: 3,
        kind: OpKind::Mkdir {
            parent: root,
            name: b"late".to_vec(),
            object: NodeRef(R | 2),
            mode: 0o755,
        },
    });
    assert!(names(t.path()).is_empty());
    assert_eq!(a.failures().len(), 1);
}

/// Stopping the applier from another thread ends a hash in progress: the file counts as not
/// the same, and the rest of it is not read.
#[test]
fn a_stop_ends_a_hash_in_progress() {
    let t = TempDir::new();
    let text = vec![b'x'; 4 << 20];
    fs::write(t.path().join("big"), &text).unwrap();
    let (tree, mut a) = applier(&t);
    let stop = a.stopper();
    let pieces = Arc::new(AtomicUsize::new(0));
    let p = pieces.clone();
    a.on_hash = Some(Box::new(move || {
        // A second Ctrl-C arrives once the first piece is hashed.
        if p.fetch_add(1, Ordering::SeqCst) == 1 {
            stop.store(true, Ordering::SeqCst);
        }
    }));
    let mut op = close(1, node(&tree, tree.root(), "big"), 1, text.len() as u64);
    if let OpKind::CloseWrite { hash, .. } = &mut op.kind {
        *hash = Some(*blake3::hash(&text).as_bytes());
    }
    a.journal(op);
    let have: Vec<_> = a
        .report()
        .hashed
        .iter()
        .map(|h| (h.content, h.have))
        .collect();
    assert_eq!(have, [(1, false)]);
    assert_eq!(pieces.load(Ordering::SeqCst), 2, "read on after the stop");
    a.finish();
    assert_eq!(fs::read(t.path().join("big")).unwrap(), text);
}

fn link(seq: u64, parent: NodeRef, name: &str, obj: NodeRef) -> Op {
    Op {
        seq,
        kind: OpKind::Link {
            parent,
            name: name.into(),
            object: obj,
        },
    }
}

fn unlink(seq: u64, parent: NodeRef, name: &str) -> Op {
    Op {
        seq,
        kind: OpKind::Unlink {
            parent,
            name: name.into(),
        },
    }
}

fn chmod(seq: u64, obj: NodeRef, mode: u32) -> Op {
    Op {
        seq,
        kind: OpKind::SetAttr {
            object: obj,
            mode: Some(mode),
            size: None,
            atime: None,
            mtime: None,
        },
    }
}

fn rename(seq: u64, parent: NodeRef, name: &str, new_parent: NodeRef, new_name: &str) -> Op {
    Op {
        seq,
        kind: OpKind::Rename {
            parent,
            name: name.into(),
            new_parent,
            new_name: new_name.into(),
            flags: 0,
        },
    }
}

fn mkdir(seq: u64, parent: NodeRef, name: &str, obj: u64, mode: u32) -> Op {
    Op {
        seq,
        kind: OpKind::Mkdir {
            parent,
            name: name.into(),
            object: NodeRef(R | obj),
            mode,
        },
    }
}

fn set_mode(p: &Path, mode: u32) {
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

fn mode_of(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

/// `mkdir d; echo > d/f; chmod 555 d`, and the same in a directory here, with the files'
/// content arriving after the chmod: the files are placed, and the directories get their
/// modes at the end.
#[test]
fn a_directory_made_read_only_gets_its_files_first() {
    let t = TempDir::new();
    let p = t.path();
    fs::create_dir(p.join("e")).unwrap();
    write(&p.join("e/g"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let e = node(&tree, root, "e");
    let g = node(&tree, e, "g");
    let (d, f) = (NodeRef(R | 1), NodeRef(R | 2));
    a.journal(mkdir(1, root, "d", 1, 0o755));
    a.journal(create(2, d, "f", 2));
    a.journal(close(3, f, 1, 3));
    a.journal(chmod(4, d, 0o555));
    a.journal(close(5, g, 2, 3));
    a.journal(chmod(6, e, 0o500));
    a.data(1, 0, b"one");
    a.data(2, 0, b"two");
    assert_eq!(a.report().seq, 6);
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(
        (mode_of(&p.join("d")), mode_of(&p.join("e"))),
        (0o555, 0o500)
    );
    set_mode(&p.join("d"), 0o755);
    set_mode(&p.join("e"), 0o755);
    assert_eq!(fs::read(p.join("d/f")).unwrap(), b"one");
    assert_eq!(fs::read(p.join("e/g")).unwrap(), b"two");
    assert_eq!(names(&p.join("d")), ["f"]);
    assert_eq!(names(&p.join("e")), ["g"]);
}

/// A directory made without the owner's write permission (`mkdir -m 555`), without search
/// permission, or with none, gets its files; nested ones get their modes deepest first. One
/// removed before the end, by the build or here, has no mode to set, and a later mode with all
/// the owner's bits replaces a held one.
#[test]
fn a_read_only_new_directory_gets_its_files() {
    let t = TempDir::new();
    let p = t.path();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let (d, s) = (NodeRef(R | 1), NodeRef(R | 2));
    a.journal(mkdir(1, root, "d", 1, 0o600));
    a.journal(mkdir(2, d, "s", 2, 0o555));
    a.journal(create(3, s, "f", 3));
    a.journal(close(4, NodeRef(R | 3), 1, 3));
    a.journal(mkdir(5, root, "gone", 4, 0o555));
    a.journal(Op {
        seq: 6,
        kind: OpKind::Rmdir {
            parent: root,
            name: b"gone".to_vec(),
        },
    });
    a.journal(mkdir(7, root, "none", 5, 0o000));
    a.journal(create(8, NodeRef(R | 5), "f", 6));
    a.journal(close(9, NodeRef(R | 6), 2, 3));
    a.journal(mkdir(10, root, "later", 7, 0o555));
    a.journal(chmod(11, NodeRef(R | 7), 0o751));
    a.journal(mkdir(12, root, "here", 8, 0o555));
    fs::remove_dir(p.join("here")).unwrap();
    a.data(1, 0, b"abc");
    a.data(2, 0, b"xyz");
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(mode_of(&p.join("later")), 0o751);
    assert_eq!(mode_of(&p.join("none")), 0o000);
    set_mode(&p.join("none"), 0o700);
    assert_eq!(fs::read(p.join("none/f")).unwrap(), b"xyz");
    assert_eq!(mode_of(&p.join("d")), 0o600);
    set_mode(&p.join("d"), 0o700);
    assert_eq!(mode_of(&p.join("d/s")), 0o555);
    set_mode(&p.join("d/s"), 0o755);
    assert_eq!(fs::read(p.join("d/s/f")).unwrap(), b"abc");
    assert_eq!(names(p), ["d", "later", "none"]);
}

/// An applier that panics, as the session's thread may, still gives held directories their
/// modes when it is dropped.
#[test]
fn a_panicking_applier_still_sets_held_modes() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("f"), "abc");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let f = node(&tree, root, "f");
    a.journal(mkdir(1, root, "d", 1, 0o555));
    assert_eq!(mode_of(&p.join("d")), 0o755);
    a.on_hash = Some(Box::new(|| panic!("hashing")));
    let mut op = close(2, f, 1, 3);
    if let OpKind::CloseWrite { hash, .. } = &mut op.kind {
        *hash = Some(*blake3::hash(b"abc").as_bytes());
    }
    // Dropped while the panic unwinds, as on the session's thread.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || a.journal(op)));
    assert!(r.is_err());
    assert_eq!(mode_of(&p.join("d")), 0o555);
}

/// `ln a b; mv b c` over a file c here: c gets the content, as a link of a. Also when the
/// first name goes before the content arrives, so c is the one the content is renamed to.
#[test]
fn a_link_renamed_over_an_existing_file_replaces_it() {
    let t = TempDir::new();
    let p = t.path();
    fs::create_dir(p.join("d")).unwrap();
    write(&p.join("d/c"), "old c");
    write(&p.join("e"), "old e");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let d = node(&tree, root, "d");
    node(&tree, d, "c");
    node(&tree, root, "e");
    let (f, g) = (NodeRef(R | 1), NodeRef(R | 2));
    a.journal(create(1, root, "a", 1));
    a.journal(link(2, root, "b", f));
    a.journal(rename(3, root, "b", d, "c"));
    a.journal(close(4, f, 1, 3));
    a.journal(create(5, root, "x", 2));
    a.journal(link(6, root, "y", g));
    a.journal(rename(7, root, "y", root, "e"));
    a.journal(unlink(8, root, "x"));
    a.journal(close(9, g, 2, 3));
    a.journal(set_mtime(10, g));
    a.data(1, 0, b"one");
    a.data(2, 0, b"two");
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(fs::read(p.join("a")).unwrap(), b"one");
    assert_eq!(fs::read(p.join("d/c")).unwrap(), b"one");
    let ino = |n: &str| fs::metadata(p.join(n)).unwrap().ino();
    assert_eq!(ino("a"), ino("d/c"));
    assert_eq!(fs::read(p.join("e")).unwrap(), b"two");
    assert_eq!(names(p), ["a", "d", "e"]);
    assert_eq!(names(&p.join("d")), ["c"]);
}

/// `ln a b; mv b c; rm a` over a file c here that has another link z, then a written with c's
/// content, then with other content: c gets it, z keeps its own.
#[test]
fn a_link_renamed_over_a_linked_file_does_not_take_its_links() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("c"), "same");
    fs::hard_link(p.join("c"), p.join("z")).unwrap();
    let z_mode = fs::metadata(p.join("z")).unwrap().mode();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    node(&tree, root, "c");
    node(&tree, root, "z");
    let f = NodeRef(R | 1);
    a.journal(create(1, root, "a", 1));
    a.journal(link(2, root, "b", f));
    a.journal(rename(3, root, "b", root, "c"));
    a.journal(unlink(4, root, "a"));
    let mut same = close(5, f, 1, 4);
    if let OpKind::CloseWrite { hash, .. } = &mut same.kind {
        *hash = Some(*blake3::hash(b"same").as_bytes());
    }
    a.journal(same);
    let r = a.report();
    assert_eq!(r.hashed.len(), 1);
    assert!(
        !r.hashed[0].have,
        "the linked c was kept as the build's file"
    );
    a.journal(close(6, f, 2, 3));
    a.journal(set_mtime(7, f));
    a.data(2, 0, b"new");
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(fs::read(p.join("c")).unwrap(), b"new");
    assert_eq!(fs::read(p.join("z")).unwrap(), b"same");
    assert_eq!(fs::metadata(p.join("z")).unwrap().mode(), z_mode);
    assert_ne!(
        fs::metadata(p.join("c")).unwrap().ino(),
        fs::metadata(p.join("z")).unwrap().ino()
    );
    assert_eq!(names(p), ["c", "z"]);
}

/// `ln a b; mv b c; rm c` over a file c here: c is gone, not left with its old content.
#[test]
fn a_link_renamed_over_an_existing_file_and_then_removed() {
    let t = TempDir::new();
    write(&t.path().join("c"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    node(&tree, root, "c");
    let f = NodeRef(R | 1);
    a.journal(create(1, root, "a", 1));
    a.journal(link(2, root, "b", f));
    a.journal(rename(3, root, "b", root, "c"));
    a.journal(unlink(4, root, "c"));
    a.journal(close(5, f, 1, 3));
    a.journal(set_mtime(6, f));
    a.data(1, 0, b"new");
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(fs::read(t.path().join("a")).unwrap(), b"new");
    assert_eq!(names(t.path()), ["a"]);
}

fn set_mtime(seq: u64, obj: NodeRef) -> Op {
    Op {
        seq,
        kind: OpKind::SetAttr {
            object: obj,
            mode: None,
            size: None,
            atime: None,
            mtime: Some(MTIME),
        },
    }
}

/// The one failure of `a`: a file changed here, with its detail.
fn kept_failure(a: &Applier) -> String {
    let (errno, detail) = only_failure(a);
    assert_eq!(errno, ESTALE);
    assert!(
        detail.contains("changed here during the build; kept"),
        "{detail}"
    );
    detail
}

/// Edited here, then `touch f` and a rewrite by the build: the touch is refused, and the rewrite
/// is skipped, so neither the build's mtime nor its content lands on the edit.
#[test]
fn a_touch_of_a_file_changed_here_is_refused() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("f"), "old");
    let (tree, mut a) = applier(&t);
    let f = node(&tree, tree.root(), "f");
    write(&p.join("f"), "mine");
    let before = fs::metadata(p.join("f")).unwrap().modified().unwrap();
    a.journal(set_mtime(1, f));
    assert_eq!(kept_failure(&a), "f: changed here during the build; kept");
    a.journal(close(2, f, 1, 3));
    a.data(1, 0, b"new");
    assert_eq!(a.finish().len(), 1, "{:?}", a.failures());
    assert_eq!(fs::read(p.join("f")).unwrap(), b"mine");
    assert_eq!(
        fs::metadata(p.join("f")).unwrap().modified().unwrap(),
        before
    );
    assert_eq!(names(p), ["f"]);
}

/// Edited here, then `mv a b; rm b` by the build: the rename carries the edit to b, and the
/// unlink of b is refused.
#[test]
fn a_file_changed_here_and_renamed_is_not_removed() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("a"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    node(&tree, root, "a");
    write(&p.join("a"), "mine");
    a.journal(rename(1, root, "a", root, "b"));
    a.journal(unlink(2, root, "b"));
    assert_eq!(kept_failure(&a), "b: changed here during the build; kept");
    a.finish();
    assert_eq!(fs::read(p.join("b")).unwrap(), b"mine");
    assert_eq!(names(p), ["b"]);
}

/// Edited here and given an earlier mtime (`touch -t`, `cp -p`), which on macOS moves the birth
/// time back, then `mv a b; rm b` by the build: the new birth time does not make the edit look
/// seen, and the unlink of b is refused.
#[test]
fn a_file_edited_with_an_old_mtime_and_renamed_is_not_removed() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("a"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    node(&tree, root, "a");
    let before = platform::stat_at(tree.root_fd(), b"a").unwrap();
    write(&p.join("a"), "mine");
    let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    fs::File::options()
        .write(true)
        .open(p.join("a"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let after = platform::stat_at(tree.root_fd(), b"a").unwrap();
    if cfg!(target_os = "macos") {
        assert_ne!(before.birth, after.birth, "the birth time moved back");
    }
    a.journal(rename(1, root, "a", root, "b"));
    a.journal(unlink(2, root, "b"));
    assert_eq!(kept_failure(&a), "b: changed here during the build; kept");
    a.finish();
    assert_eq!(fs::read(p.join("b")).unwrap(), b"mine");
    assert_eq!(names(p), ["b"]);
}

/// The build read f, f was edited here, then the remote looked at f again (a GETATTR, a
/// listing) before the build's content for f arrived: the edit is still a change made here.
#[test]
fn a_file_shown_again_after_it_was_changed_here_is_kept() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("f"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let f = node(&tree, root, "f");
    write(&p.join("f"), "mine");
    ask(&tree, Request::GetAttr { req: 1, node: f });
    node(&tree, root, "f");
    a.journal(close(1, f, 1, 3));
    a.journal(set_mtime(2, f));
    a.data(1, 0, b"new");
    assert_eq!(
        kept_failure(&a),
        "f: changed here during the build; kept; the build's version is in f.acola-build-1"
    );
    a.finish();
    assert_eq!(fs::read(p.join("f")).unwrap(), b"mine");
    assert_eq!(fs::read(p.join("f.acola-build-1")).unwrap(), b"new");
}

/// f was edited here while the session waited for another build, and the remote listed it again
/// before its build began: the build saw the edit, so its content for f is applied.
#[test]
fn a_file_listed_afresh_after_an_edit_is_the_one_the_build_saw() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("f"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let f = node(&tree, root, "f");
    write(&p.join("f"), "edited");
    let again = Request::GetDir {
        req: 1,
        dir: root,
        wanted: None,
        afresh: true,
    };
    ask(&tree, again);
    a.journal(close(1, f, 1, 3));
    a.journal(set_mtime(2, f));
    a.data(1, 0, b"new");
    a.finish();
    assert_eq!(fs::read(p.join("f")).unwrap(), b"new");
    assert_eq!(names(p), ["f"]);
}

/// What the node table keeps of a file, from stats alone: a record shown to the remote is set
/// where none is, and only refreshed while mtime and size stay; a new birth time under the same
/// file id is no exception; only the applier's own object replaces the record.
#[test]
fn the_record_keeps_what_the_build_saw() {
    let t = TempDir::new();
    let (tree, _a) = applier(&t);
    let root = tree.root();
    let st = |mtime: i64, size: u64, ctime: i64, birth: i64| platform::Stat {
        ino: 0x1234,
        mount: 1,
        kind: Kind::File,
        mode: 0o644,
        size,
        mtime,
        ctime,
        nlink: 1,
        birth: Some(birth),
    };
    let entry = |st: platform::Stat| platform::RawEntry {
        name: b"f".to_vec(),
        stat: st,
        mount_point: false,
    };
    let seen = st(10, 3, 10, 1);
    tree.learn_shown(root, &entry(seen.clone())).unwrap();
    assert!(tree.unchanged(&seen));
    // Same mtime and size, a later ctime (a chmod): still what the build saw.
    let chmod = st(10, 3, 11, 1);
    tree.learn_shown(root, &entry(chmod.clone())).unwrap();
    assert!(tree.unchanged(&chmod));
    // Edited here, then shown again: the record stays.
    let edited = st(20, 4, 20, 1);
    tree.learn_shown(root, &entry(edited.clone())).unwrap();
    tree.shown(NodeRef(0x1234), &edited);
    assert!(!tree.unchanged(&edited));
    // Edited here with an earlier mtime, which moved the birth time back, then renamed by the
    // applier, then shown: still changed.
    let back = st(5, 4, 21, 0);
    tree.learn_name(root, &entry(back.clone())).unwrap();
    tree.learn_shown(root, &entry(back.clone())).unwrap();
    assert!(!tree.unchanged(&back));
    // The applier's own object is recorded whatever was there.
    let ours = st(30, 5, 30, 0);
    tree.learn(root, &entry(ours.clone())).unwrap();
    assert!(tree.unchanged(&ours));
}

/// Edited here, then `ln a b; rm a; rm b` by the build: both unlinks are refused.
#[test]
fn a_file_changed_here_and_linked_is_not_removed() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("a"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let f = node(&tree, root, "a");
    write(&p.join("a"), "mine");
    a.journal(link(1, root, "b", f));
    a.journal(unlink(2, root, "a"));
    a.journal(unlink(3, root, "b"));
    let failures = a.finish().to_vec();
    let seqs: Vec<(u64, u32)> = failures.iter().map(|f| (f.seq, f.errno)).collect();
    assert_eq!(seqs, [(2, ESTALE), (3, ESTALE)], "{failures:?}");
    for n in ["a", "b"] {
        assert_eq!(fs::read(p.join(n)).unwrap(), b"mine", "{n}");
    }
}

/// A listing taken before the applier rewrote a file in place, and recorded after it (a request
/// thread racing the applier), does not make the file look changed here.
#[test]
fn a_listing_older_than_the_applier_change_is_not_recorded() {
    let t = TempDir::new();
    let p = t.path();
    fs::create_dir(p.join("d")).unwrap();
    write(&p.join("a"), "old");
    fs::hard_link(p.join("a"), p.join("d/b")).unwrap();
    let (tree, mut a) = applier(&t);
    let f = node(&tree, tree.root(), "a");
    let d = node(&tree, tree.root(), "d");
    let dir = tree.dir_fd(d).unwrap();
    let mount = platform::fstat(dir.as_fd()).unwrap().mount;
    let stale = platform::list(dir.as_fd(), mount).unwrap();
    // Past the coarsest ctime tick, so the rewrite's ctime is later.
    std::thread::sleep(std::time::Duration::from_millis(30));
    a.journal(close(1, f, 1, 3));
    a.data(1, 0, b"one");
    tree.learn_all(d, &stale, false).unwrap();
    a.journal(close(2, f, 2, 3));
    a.journal(set_mtime(3, f));
    a.data(2, 0, b"two");
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(fs::read(p.join("d/b")).unwrap(), b"two");
}

/// A name an earlier run set aside, `f.acola-build-1`, stays; this run's goes beside it.
#[test]
fn a_file_set_aside_before_is_not_replaced() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("f"), "old");
    write(&p.join("f.acola-build-1"), "earlier");
    let (tree, mut a) = applier(&t);
    let f = node(&tree, tree.root(), "f");
    a.journal(close(1, f, 1, 3));
    a.journal(set_mtime(2, f));
    write(&p.join("f"), "mine");
    a.data(1, 0, b"new");
    let detail = kept_failure(&a);
    a.finish();
    let all = names(p);
    assert_eq!(all.len(), 3, "{all:?}");
    let aside = all
        .iter()
        .find(|n| n.starts_with("f.acola-build-1-"))
        .expect("set aside under another name");
    assert!(
        detail.ends_with(&format!("the build's version is in {aside}")),
        "{detail}"
    );
    assert_eq!(fs::read(p.join(aside)).unwrap(), b"new");
    assert_eq!(fs::read(p.join("f.acola-build-1")).unwrap(), b"earlier");
    assert_eq!(fs::read(p.join("f")).unwrap(), b"mine");
}

/// A file the build rewrites, edited here while its content is on the way (f, in place; g,
/// saved as a new file renamed over it): the user's file stays, the build's version goes
/// beside it, and a later SETATTR leaves the user's file alone.
#[test]
fn a_file_changed_here_during_the_build_is_kept() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("f"), "old");
    write(&p.join("g"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let (f, g) = (node(&tree, root, "f"), node(&tree, root, "g"));
    a.journal(close(1, f, 1, 3));
    a.journal(close(2, g, 2, 3));
    write(&p.join("f"), "mine");
    write(&p.join("g.new"), "mine too");
    fs::rename(p.join("g.new"), p.join("g")).unwrap();
    let mtime = |n: &str| fs::metadata(p.join(n)).unwrap().modified().unwrap();
    let (f_time, g_time) = (mtime("f"), mtime("g"));
    a.data(1, 0, b"new");
    let detail = kept_failure(&a);
    assert_eq!(
        detail,
        "f: changed here during the build; kept; the build's version is in f.acola-build-1"
    );
    a.data(2, 0, b"two");
    a.journal(set_mtime(3, f));
    a.journal(set_mtime(4, g));
    let failures = a.finish().to_vec();
    assert_eq!(failures.len(), 2, "{failures:?}");
    assert!(
        failures[1].detail.starts_with("g: changed here"),
        "{failures:?}"
    );
    assert_eq!(fs::read(p.join("f")).unwrap(), b"mine");
    assert_eq!(fs::read(p.join("g")).unwrap(), b"mine too");
    assert_eq!(fs::read(p.join("f.acola-build-1")).unwrap(), b"new");
    assert_eq!(fs::read(p.join("g.acola-build-2")).unwrap(), b"two");
    assert_eq!((mtime("f"), mtime("g")), (f_time, g_time));
    assert_eq!(names(p), ["f", "f.acola-build-1", "g", "g.acola-build-2"]);
}

/// `mv a t` over a file t edited here: refused, both stay.
#[test]
fn a_rename_over_a_file_changed_here_is_refused() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("a"), "a");
    write(&p.join("t"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    node(&tree, root, "a");
    write(&p.join("t"), "mine");
    a.journal(rename(1, root, "a", root, "t"));
    assert_eq!(
        kept_failure(&a),
        "t: changed here during the build; kept; the build's file stays at a"
    );
    a.finish();
    assert_eq!(fs::read(p.join("a")).unwrap(), b"a");
    assert_eq!(fs::read(p.join("t")).unwrap(), b"mine");
}

/// `rm f` and `truncate -s 0 g` of files edited here: refused; a later SETATTR of g is skipped.
#[test]
fn an_unlink_of_a_file_changed_here_is_refused() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("f"), "old");
    write(&p.join("g"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let g = node(&tree, root, "g");
    write(&p.join("f"), "mine");
    write(&p.join("g"), "mine");
    a.journal(unlink(1, root, "f"));
    assert_eq!(kept_failure(&a), "f: changed here during the build; kept");
    a.journal(Op {
        seq: 2,
        kind: OpKind::SetAttr {
            object: g,
            mode: None,
            size: Some(0),
            atime: None,
            mtime: None,
        },
    });
    a.journal(set_mtime(3, g));
    let failures = a.finish().to_vec();
    assert_eq!(failures.len(), 2, "{failures:?}");
    assert_eq!(failures[1].detail, "g: changed here during the build; kept");
    assert_eq!(fs::read(p.join("f")).unwrap(), b"mine");
    assert_eq!(fs::read(p.join("g")).unwrap(), b"mine");
    let st = platform::stat_at(platform::open_root(p).unwrap().as_fd(), b"g").unwrap();
    assert_ne!(st.mtime, MTIME);
}

/// `rm` of a file or symlink that is another symlink here by now: refused; of the symlink the
/// build saw, or made: not.
#[test]
fn an_unlink_of_a_symlink_put_here_is_refused() {
    use std::os::unix::fs::symlink;
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("file"), "old");
    symlink("old", p.join("link")).unwrap();
    symlink("old", p.join("same")).unwrap();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    // Lists them all.
    node(&tree, root, "same");
    for n in ["file", "link"] {
        // Moved, not removed: its file id is not reused.
        fs::rename(p.join(n), p.join(format!("{n}.old"))).unwrap();
        symlink("mine", p.join(n)).unwrap();
    }
    a.journal(unlink(1, root, "file"));
    a.journal(unlink(2, root, "link"));
    a.journal(unlink(3, root, "same"));
    a.journal(Op {
        seq: 4,
        kind: OpKind::Symlink {
            parent: root,
            name: b"made".to_vec(),
            object: NodeRef::remote(1),
            target: b"x".to_vec(),
        },
    });
    a.journal(unlink(5, root, "made"));
    let failures = a.finish().to_vec();
    let got: Vec<_> = failures.iter().map(|f| &f.detail[..]).collect();
    assert_eq!(
        got,
        [
            "file: changed here during the build; kept",
            "link: changed here during the build; kept"
        ]
    );
    for n in ["file", "link"] {
        assert_eq!(fs::read_link(p.join(n)).unwrap(), Path::new("mine"));
    }
    assert!(fs::symlink_metadata(p.join("same")).is_err());
    assert!(fs::symlink_metadata(p.join("made")).is_err());
}

/// A rewrite in place of a hard-linked file edited here: refused before anything is written;
/// the build's version goes beside it.
#[test]
fn an_in_place_rewrite_of_a_changed_linked_file_is_refused() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("a"), "old");
    fs::hard_link(p.join("a"), p.join("b")).unwrap();
    set_mode(&p.join("a"), 0o444);
    let (tree, mut a) = applier(&t);
    let f = node(&tree, tree.root(), "a");
    a.journal(close(1, f, 1, 3));
    a.journal(set_mtime(2, f));
    set_mode(&p.join("a"), 0o644);
    write(&p.join("a"), "mine");
    set_mode(&p.join("a"), 0o444);
    a.data(1, 0, b"new");
    // Named by either of its names.
    let detail = kept_failure(&a);
    let n = &detail[..1];
    assert_eq!(
        detail,
        format!(
            "{n}: changed here during the build; kept; the build's version is in {n}.acola-build-1"
        )
    );
    a.finish();
    for n in ["a", "b"] {
        assert_eq!(fs::read(p.join(n)).unwrap(), b"mine", "{n}");
    }
    assert_eq!(mode_of(&p.join("a")), 0o444);
    let aside = format!("{n}.acola-build-1");
    assert_eq!(fs::read(p.join(&aside)).unwrap(), b"new");
    let mut want = vec!["a".to_string(), "b".to_string(), aside];
    want.sort();
    assert_eq!(names(p), want);
}

/// Both names saved over after a read-only file was made writable, before it is opened: the
/// user's files, read-only or not, keep their mode, and the object, still linked at d/c, gets
/// its own back. Root opens the file for writing as it is, so it is rewritten in place and every
/// name gets the content.
#[test]
fn a_file_replaced_after_it_was_made_writable_keeps_its_mode() {
    // SAFETY: no arguments.
    let root = unsafe { libc::geteuid() } == 0;
    for theirs in [0o400, 0o640] {
        let t = TempDir::new();
        let p = t.path();
        fs::create_dir(p.join("d")).unwrap();
        write(&p.join("a"), "old");
        fs::hard_link(p.join("a"), p.join("b")).unwrap();
        fs::hard_link(p.join("a"), p.join("d/c")).unwrap();
        set_mode(&p.join("a"), 0o444);
        let (tree, mut a) = applier(&t);
        let f = node(&tree, tree.root(), "a");
        a.journal(close(1, f, 1, 3));
        a.journal(set_mtime(2, f));
        let dir = p.to_path_buf();
        a.on_writable = Some(Box::new(move || replace_both(&dir, theirs)));
        a.data(1, 0, b"new");
        if root {
            assert!(a.finish().is_empty(), "{:?}", a.failures());
            for n in ["a", "b", "d/c"] {
                assert_eq!(fs::read(p.join(n)).unwrap(), b"new", "{n}");
                assert_eq!(mode_of(&p.join(n)), 0o444, "{n}");
            }
            continue;
        }
        assert_eq!(a.finish().len(), 1, "{:?}", a.failures());
        for n in ["a", "b"] {
            assert_eq!(fs::read(p.join(n)).unwrap(), b"mine", "{n}");
            assert_eq!(mode_of(&p.join(n)), theirs, "{n}");
        }
        assert_eq!(fs::read(p.join("d/c")).unwrap(), b"old");
        assert_eq!(mode_of(&p.join("d/c")), 0o444);
    }
}

/// A hard-linked file its owner cannot even read is rewritten in place, and gets its mode back.
#[test]
fn an_unreadable_linked_file_is_rewritten_in_place() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("a"), "old");
    fs::hard_link(p.join("a"), p.join("b")).unwrap();
    set_mode(&p.join("a"), 0o000);
    let (tree, mut a) = applier(&t);
    let f = node(&tree, tree.root(), "a");
    a.journal(close(1, f, 1, 3));
    a.journal(set_mtime(2, f));
    a.data(1, 0, b"new");
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(mode_of(&p.join("b")), 0o000);
    set_mode(&p.join("b"), 0o600);
    assert_eq!(fs::read(p.join("a")).unwrap(), b"new");
}

/// Saves "mine" with `mode` over both names, `a` and `b`, as new files renamed into place.
fn replace_both(p: &Path, mode: u32) {
    for n in ["a", "b"] {
        let new = p.join(format!("{n}.new"));
        write(&new, "mine");
        set_mode(&new, mode);
        fs::rename(&new, p.join(n)).unwrap();
    }
}

/// The one failure of `a` is ESTALE, and the files now at `a` and `b` are the user's.
fn replacements_left_alone(a: &mut Applier, p: &Path, mode: u32) {
    let failures = a.finish().to_vec();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0].errno, ESTALE, "{failures:?}");
    for n in ["a", "b"] {
        assert_eq!(fs::read(p.join(n)).unwrap(), b"mine", "{n}");
        assert_eq!(mode_of(&p.join(n)), mode, "{n}");
    }
    assert_eq!(names(p), ["a", "b"]);
}

/// A hard-linked file whose names were both saved over here before its rewrite arrived: the
/// rewrite fails, and the files at the names keep their content and mode.
#[test]
fn a_rewrite_in_place_of_a_file_replaced_here_fails() {
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("a"), "old");
    fs::hard_link(p.join("a"), p.join("b")).unwrap();
    let (tree, mut a) = applier(&t);
    let f = node(&tree, tree.root(), "a");
    a.journal(close(1, f, 1, 3));
    a.journal(set_mtime(2, f));
    replace_both(p, 0o640);
    a.data(1, 0, b"new");
    replacements_left_alone(&mut a, p, 0o640);
}

/// The same, with the names saved over just before the file is opened to be rewritten: the
/// file opened is the user's, writable or read-only, and its mode is left alone.
#[test]
fn a_file_replaced_while_it_is_opened_keeps_its_mode() {
    for (ours, theirs) in [(0o600, 0o640), (0o444, 0o400)] {
        let t = TempDir::new();
        let p = t.path();
        write(&p.join("a"), "old");
        fs::hard_link(p.join("a"), p.join("b")).unwrap();
        set_mode(&p.join("a"), ours);
        let (tree, mut a) = applier(&t);
        let f = node(&tree, tree.root(), "a");
        a.journal(close(1, f, 1, 3));
        a.journal(set_mtime(2, f));
        let dir = p.to_path_buf();
        a.on_open = Some(Box::new(move || replace_both(&dir, theirs)));
        a.data(1, 0, b"new");
        replacements_left_alone(&mut a, p, theirs);
    }
}

/// The only failure so far: its Linux errno and detail.
fn only_failure(a: &Applier) -> (u32, String) {
    let f = a.failures();
    assert_eq!(f.len(), 1, "{f:?}");
    (f[0].errno, f[0].detail.clone())
}

fn rename_with(seq: u64, parent: NodeRef, name: &str, new_name: &str, flags: u32) -> Op {
    let mut op = rename(seq, parent, name, parent, new_name);
    if let OpKind::Rename { flags: f, .. } = &mut op.kind {
        *f = flags;
    }
    op
}

/// RENAME_NOREPLACE onto a file here: refused, by the applier for a file still uploading and
/// by the system for one on disk; nothing changes.
#[test]
fn a_rename_noreplace_onto_an_existing_file_is_refused() {
    use acola_proto::rename_flags::NOREPLACE;
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("t"), "mine");
    write(&p.join("s"), "src");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    node(&tree, root, "t");
    a.journal(create(1, root, "x", 1));
    a.journal(rename_with(2, root, "x", "t", NOREPLACE));
    assert_eq!(only_failure(&a), (EEXIST, "t: exists".into()));
    a.journal(close(3, NodeRef(R | 1), 1, 3));
    a.data(1, 0, b"new");
    a.journal(rename_with(4, root, "s", "t", NOREPLACE));
    let failures = a.finish().to_vec();
    assert_eq!(failures.len(), 2, "{failures:?}");
    assert_eq!(failures[1].errno, EEXIST, "{failures:?}");
    assert!(failures[1].detail.starts_with("t: "), "{failures:?}");
    assert_eq!(fs::read(p.join("t")).unwrap(), b"mine");
    assert_eq!(fs::read(p.join("s")).unwrap(), b"src");
    assert_eq!(fs::read(p.join("x")).unwrap(), b"new");
    assert_eq!(names(p), ["s", "t", "x"]);
}

/// RENAME_EXCHANGE with a file still uploading is refused; two files on disk swap.
#[test]
#[cfg_attr(target_os = "freebsd", ignore = "UFS and ZFS have no RENAME_EXCHANGE")]
fn a_rename_exchange_swaps_files_on_disk_only() {
    use acola_proto::rename_flags::EXCHANGE;
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("a"), "A");
    write(&p.join("b"), "B");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    node(&tree, root, "a");
    a.journal(create(1, root, "up", 1));
    a.journal(rename_with(2, root, "up", "a", EXCHANGE));
    let (errno, detail) = only_failure(&a);
    assert_eq!(errno, EOPNOTSUPP);
    assert!(detail.contains("still uploading"), "{detail}");
    a.journal(rename_with(3, root, "a", "b", EXCHANGE));
    a.journal(close(4, NodeRef(R | 1), 1, 2));
    a.journal(set_mtime(5, NodeRef(R | 1)));
    a.data(1, 0, b"up");
    assert_eq!(a.finish().len(), 1, "{:?}", a.failures());
    assert_eq!(fs::read(p.join("a")).unwrap(), b"B");
    assert_eq!(fs::read(p.join("b")).unwrap(), b"A");
    assert_eq!(names(p), ["a", "b", "up"]);
}

/// A RENAME with flags this protocol does not define, from a newer agent, is refused with
/// EINVAL, not passed to the system.
#[test]
fn unknown_rename_flags_are_refused() {
    use acola_proto::rename_flags::NOREPLACE;
    let t = TempDir::new();
    let p = t.path();
    write(&p.join("a"), "A");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    node(&tree, root, "a");
    // RENAME_WHITEOUT, then an undefined bit with a defined one.
    a.journal(rename_with(1, root, "a", "b", 4));
    a.journal(rename_with(2, root, "a", "b", NOREPLACE | 8));
    let failures = a.finish().to_vec();
    let got: Vec<(u32, &str)> = failures.iter().map(|f| (f.errno, &f.detail[..])).collect();
    assert_eq!(
        got,
        [
            (EINVAL, "b: unknown rename flags 0x4"),
            (EINVAL, "b: unknown rename flags 0x8")
        ]
    );
    assert_eq!(names(p), ["a"]);
}

/// A new file whose name was taken here before its content arrived: refused, the user's file
/// stays, and no temporary file is left.
#[test]
fn a_new_file_does_not_replace_one_made_here() {
    let t = TempDir::new();
    let p = t.path();
    let (tree, mut a) = applier(&t);
    a.journal(create(1, tree.root(), "out", 1));
    a.journal(close(2, NodeRef(R | 1), 1, 3));
    a.journal(set_mtime(3, NodeRef(R | 1)));
    write(&p.join("out"), "mine");
    a.data(1, 0, b"new");
    let (errno, detail) = only_failure(&a);
    assert_eq!(errno, EEXIST);
    assert!(detail.starts_with("out: "), "{detail}");
    a.finish();
    assert_eq!(fs::read(p.join("out")).unwrap(), b"mine");
    assert_eq!(names(p), ["out"]);
}

/// SETATTR failures: a size on a directory (EISDIR, and its mode is not applied), and a time on
/// a file replaced here (ESTALE, the replacement's mtime unchanged).
#[test]
fn set_attr_failures_change_nothing() {
    let t = TempDir::new();
    let p = t.path();
    fs::create_dir(p.join("d")).unwrap();
    set_mode(&p.join("d"), 0o755);
    write(&p.join("f"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let (d, f) = (node(&tree, root, "d"), node(&tree, root, "f"));
    a.journal(Op {
        seq: 1,
        kind: OpKind::SetAttr {
            object: d,
            mode: Some(0o700),
            size: Some(0),
            atime: None,
            mtime: None,
        },
    });
    let (errno, detail) = only_failure(&a);
    assert_eq!(errno, EISDIR);
    assert!(detail.starts_with("d: "), "{detail}");
    assert_eq!(mode_of(&p.join("d")), 0o755);
    write(&p.join("f.new"), "mine");
    fs::rename(p.join("f.new"), p.join("f")).unwrap();
    let before = fs::metadata(p.join("f")).unwrap().modified().unwrap();
    a.journal(set_mtime(2, f));
    let failures = a.finish().to_vec();
    assert_eq!(failures.len(), 2, "{failures:?}");
    assert_eq!(failures[1].errno, ESTALE, "{failures:?}");
    assert!(failures[1].detail.starts_with("f: "), "{failures:?}");
    assert_eq!(
        fs::metadata(p.join("f")).unwrap().modified().unwrap(),
        before
    );
    assert_eq!(fs::read(p.join("f")).unwrap(), b"mine");
}

/// Removals that meet what the user did here: RMDIR of a directory they filled (ENOTEMPTY),
/// UNLINK of a name that is now a directory (EISDIR; EPERM on macOS), RMDIR of a name that is
/// now a file (ENOTDIR). Each leaves the user's object.
#[test]
fn removals_of_objects_changed_here_fail() {
    let t = TempDir::new();
    let p = t.path();
    fs::create_dir(p.join("full")).unwrap();
    write(&p.join("was_file"), "x");
    fs::create_dir(p.join("was_dir")).unwrap();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    for n in ["full", "was_file", "was_dir"] {
        node(&tree, root, n);
    }
    write(&p.join("full/mine"), "mine");
    fs::remove_file(p.join("was_file")).unwrap();
    fs::create_dir(p.join("was_file")).unwrap();
    fs::remove_dir(p.join("was_dir")).unwrap();
    write(&p.join("was_dir"), "mine");
    a.journal(Op {
        seq: 1,
        kind: OpKind::Rmdir {
            parent: root,
            name: b"full".to_vec(),
        },
    });
    a.journal(unlink(2, root, "was_file"));
    a.journal(Op {
        seq: 3,
        kind: OpKind::Rmdir {
            parent: root,
            name: b"was_dir".to_vec(),
        },
    });
    // unlink(2) of a directory: EPERM on the BSDs.
    let unlink_dir = if cfg!(any(target_os = "macos", target_os = "freebsd")) {
        1
    } else {
        EISDIR
    };
    let failures = a.finish().to_vec();
    let got: Vec<(u64, u32, String)> = failures
        .iter()
        .map(|f| {
            (
                f.seq,
                f.errno,
                f.detail.split(':').next().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (1, ENOTEMPTY, "full".into()),
            (2, unlink_dir, "was_file".into()),
            (3, ENOTDIR, "was_dir".into())
        ]
    );
    assert_eq!(fs::read(p.join("full/mine")).unwrap(), b"mine");
    assert!(p.join("was_file").is_dir());
    assert_eq!(fs::read(p.join("was_dir")).unwrap(), b"mine");
}

#[test]
fn a_rewrite_of_a_linked_file_reaches_the_name_written() {
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let f = NodeRef(R | 1);
    // printf one > a; ln a b; printf two >> a; rm b
    a.journal(create(1, root, "a", 1));
    a.journal(close(2, f, 1, 3));
    a.data(1, 0, b"one");
    a.journal(link(3, root, "b", f));
    a.journal(close(4, f, 2, 6));
    a.journal(unlink(5, root, "b"));
    a.data(2, 0, b"onetwo");
    assert_eq!(fs::read(t.path().join("a")).unwrap(), b"onetwo");
    // printf three >> a, now its only name.
    a.journal(close(6, f, 3, 11));
    a.journal(set_mtime(7, f));
    a.data(3, 0, b"onetwothree");
    assert_eq!(fs::read(t.path().join("a")).unwrap(), b"onetwothree");
    assert!(a.finish().is_empty());
    assert_eq!(names(t.path()), ["a"]);
}

#[test]
fn a_rewrite_of_a_hard_linked_file_reaches_every_name() {
    let t = TempDir::new();
    let (d1, d2) = (t.path().join("d1"), t.path().join("d2"));
    fs::create_dir(&d1).unwrap();
    fs::create_dir(&d2).unwrap();
    write(&d1.join("a"), "old");
    fs::hard_link(d1.join("a"), d1.join("b")).unwrap();
    fs::hard_link(d1.join("a"), d2.join("c")).unwrap();
    fs::set_permissions(d1.join("a"), fs::Permissions::from_mode(0o444)).unwrap();
    let ino = fs::metadata(d1.join("a")).unwrap().ino();
    let (tree, mut a) = applier(&t);
    let n1 = node(&tree, tree.root(), "d1");
    let f = node(&tree, n1, "a");
    // printf new >> d1/a; ln d1/a d1/new; rm d1/b
    a.journal(close(1, f, 1, 6));
    a.journal(link(2, n1, "new", f));
    a.journal(unlink(3, n1, "b"));
    a.data(1, 0, b"oldnew");
    assert!(a.finish().is_empty());
    for p in [d1.join("a"), d1.join("new"), d2.join("c")] {
        assert_eq!(fs::read(&p).unwrap(), b"oldnew", "{p:?}");
        let md = fs::metadata(&p).unwrap();
        assert_eq!((md.ino(), md.mode() & 0o7777), (ino, 0o444));
    }
    assert_eq!(names(&d1), ["a", "new"]);
    assert_eq!(names(t.path()), ["d1", "d2"]);
}

#[test]
fn a_rewritten_file_is_found_again_after_it_was_placed() {
    let t = TempDir::new();
    write(&t.path().join("f"), "old");
    let (tree, mut a) = applier(&t);
    let f = node(&tree, tree.root(), "f");
    // Placed as a new file, then changed again under the id the remote knows it by.
    a.journal(close(1, f, 1, 3));
    a.data(1, 0, b"one");
    a.journal(Op {
        seq: 2,
        kind: OpKind::SetAttr {
            object: f,
            mode: None,
            size: None,
            atime: None,
            mtime: Some(MTIME),
        },
    });
    a.journal(close(3, f, 2, 3));
    a.data(2, 0, b"two");
    a.journal(chmod(4, f, 0o600));
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(fs::read(t.path().join("f")).unwrap(), b"two");
    let md = fs::metadata(t.path().join("f")).unwrap();
    assert_eq!(md.permissions().mode() & 0o7777, 0o600);
}

#[test]
fn a_rewrite_in_place_goes_with_the_last_name() {
    let t = TempDir::new();
    write(&t.path().join("a"), "old");
    fs::hard_link(t.path().join("a"), t.path().join("b")).unwrap();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let f = node(&tree, root, "a");
    node(&tree, root, "b");
    a.journal(close(1, f, 1, 3));
    a.journal(unlink(2, root, "a"));
    a.journal(unlink(3, root, "b"));
    a.data(1, 0, b"new");
    assert_eq!(a.report().seq, 3);
    assert!(a.finish().is_empty());
    assert!(names(t.path()).is_empty());
}

#[test]
fn a_change_to_a_removed_file_is_not_a_failure() {
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    // An open file removed before its content arrived, then changed through its descriptor.
    a.journal(create(1, root, "f", 1));
    a.journal(close(2, NodeRef(R | 1), 1, 3));
    a.journal(unlink(3, root, "f"));
    a.journal(chmod(4, NodeRef(R | 1), 0o600));
    a.data(1, 0, b"abc");
    assert!(a.finish().is_empty());
    assert!(names(t.path()).is_empty());
}

#[test]
fn a_change_to_a_removed_file_on_disk_is_not_a_failure() {
    let t = TempDir::new();
    write(&t.path().join("f"), "old");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let f = node(&tree, root, "f");
    a.journal(close(1, f, 1, 3));
    a.journal(unlink(2, root, "f"));
    a.journal(chmod(3, f, 0o600));
    a.data(1, 0, b"new");
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert!(names(t.path()).is_empty());
}

#[test]
fn a_failure_on_a_file_gone_from_disk_names_its_path() {
    let t = TempDir::new();
    fs::create_dir(t.path().join("d")).unwrap();
    write(&t.path().join("d/f"), "x");
    let (tree, mut a) = applier(&t);
    let d = node(&tree, tree.root(), "d");
    let f = node(&tree, d, "f");
    fs::remove_file(t.path().join("d/f")).unwrap();
    a.journal(chmod(1, f, 0o600));
    let failures = a.finish();
    assert_eq!(failures.len(), 1);
    assert!(
        failures[0].detail.starts_with("d/f: "),
        "{}",
        failures[0].detail
    );
}

/// Setuid and setgid from the build are dropped unless kept: on a new file, by a chmod, on a
/// file replaced or rewritten in place (its own bits go with its old content), and on a file
/// kept for its same content that the build made setuid, or truncated. Bits a file already has
/// stay while its content does: kept for its same content, or changed by a chmod that keeps
/// them.
#[test]
fn set_id_bits_are_dropped_unless_kept() {
    let run = |keep: bool, chmod_mode: u32| {
        let t = TempDir::new();
        let p = t.path();
        let old = [
            "chmod",
            "replaced",
            "linked",
            "same",
            "had",
            "x",
            "truncated",
            "cut",
        ];
        for n in old {
            write(&p.join(n), "old");
        }
        fs::hard_link(p.join("linked"), p.join("link2")).unwrap();
        for n in ["replaced", "linked", "had", "truncated", "cut"] {
            set_mode(&p.join(n), 0o4755);
        }
        set_mode(&p.join("x"), 0o4644);
        let (tree, a) = applier(&t);
        let mut a = a.keep_setid(keep);
        let root = tree.root();
        let n = |name| node(&tree, root, name);
        let hashed = |seq, obj, content| {
            let mut op = close(seq, obj, content, 3);
            if let OpKind::CloseWrite { hash, .. } = &mut op.kind {
                *hash = Some(*blake3::hash(b"old").as_bytes());
            }
            op
        };
        a.journal(Op {
            seq: 1,
            kind: OpKind::Create {
                parent: root,
                name: b"new".to_vec(),
                object: NodeRef(R | 1),
                mode: 0o4755,
            },
        });
        a.journal(close(2, NodeRef(R | 1), 1, 3));
        a.data(1, 0, b"new");
        a.journal(chmod(3, n("chmod"), chmod_mode));
        a.journal(close(4, n("replaced"), 2, 3));
        a.data(2, 0, b"new");
        a.journal(close(5, n("linked"), 3, 3));
        a.data(3, 0, b"new");
        // Made setuid while its content was on the way, then written with what it has.
        let same = n("same");
        a.journal(close(6, same, 4, 3));
        a.journal(chmod(7, same, 0o4755));
        a.journal(hashed(8, same, 5));
        a.journal(hashed(9, n("had"), 6));
        // chmod +x keeps the bit; truncated, the content is not the file's own any more.
        a.journal(chmod(10, n("x"), 0o4755));
        a.journal(Op {
            seq: 11,
            kind: OpKind::SetAttr {
                object: n("truncated"),
                mode: Some(0o4755),
                size: Some(1),
                atime: None,
                mtime: None,
            },
        });
        a.journal(Op {
            seq: 12,
            kind: OpKind::SetAttr {
                object: n("cut"),
                mode: None,
                size: Some(1),
                atime: None,
                mtime: None,
            },
        });
        assert!(a.finish().is_empty(), "{:?}", a.failures());
        assert_eq!(fs::read(p.join("link2")).unwrap(), b"new");
        let names = [
            "new",
            "chmod",
            "replaced",
            "linked",
            "link2",
            "same",
            "had",
            "x",
            "truncated",
            "cut",
        ];
        names.map(|n| fs::metadata(p.join(n)).unwrap().mode() & 0o7777)
    };
    assert_eq!(
        run(false, 0o6711),
        [
            0o755, 0o711, 0o755, 0o755, 0o755, 0o755, 0o4755, 0o4755, 0o755, 0o755
        ]
    );
    // Setuid only: setgid on a file sticks only where its group is one of the user's.
    assert_eq!(
        run(true, 0o4711),
        [
            0o4755, 0o4711, 0o4755, 0o4755, 0o4755, 0o4755, 0o4755, 0o4755, 0o4755, 0o4755
        ]
    );
}

/// Setgid on a directory only gives new files its group: it stays, setuid goes.
#[test]
fn setgid_stays_on_a_directory() {
    let t = TempDir::new();
    let mode = |n| mode_of(&t.path().join(n));
    // Setgid sticks only where the directory's group is one of the user's.
    fs::create_dir(t.path().join("probe")).unwrap();
    let sticks = fs::set_permissions(t.path().join("probe"), fs::Permissions::from_mode(0o2755))
        .is_ok()
        && mode("probe") == 0o2755;
    let (tree, mut a) = applier(&t);
    a.journal(Op {
        seq: 1,
        kind: OpKind::Mkdir {
            parent: tree.root(),
            name: b"d".to_vec(),
            object: NodeRef(R | 1),
            mode: 0o6755,
        },
    });
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(mode("d"), if sticks { 0o2755 } else { 0o755 });
}

/// On macOS, set-id bits in a directory whose group is not one of the user's: setgid is
/// dropped, as Linux does, for a new file and an existing one alike. Without `--keep-setid`
/// both bits go anyway.
#[cfg(target_os = "macos")]
#[test]
fn setgid_outside_the_users_groups_is_dropped() {
    // /private/tmp's group is wheel, which new files there get.
    let t = TempDir(
        tempfile::Builder::new()
            .prefix("acola-test-")
            .tempdir_in("/private/tmp")
            .unwrap(),
    );
    write(&t.path().join("pre"), "x");
    let gid = fs::metadata(t.path().join("pre")).unwrap().gid();
    let mut groups = vec![0 as libc::gid_t; 256];
    // SAFETY: a buffer of the length given.
    let n = unsafe { libc::getgroups(groups.len() as i32, groups.as_mut_ptr()) };
    assert!(
        // SAFETY: no arguments.
        unsafe { libc::geteuid() } != 0 && !groups[..n.max(0) as usize].contains(&gid),
        "needs a non-root user outside the group of the temp dir (wheel)"
    );
    let mode = |n| mode_of(&t.path().join(n));
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let pre = node(&tree, root, "pre");
    a.journal(chmod(1, pre, 0o6555));
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(mode("pre"), 0o555);
    drop(a);
    let mut a = Applier::new(tree.clone()).keep_setid(true);
    a.journal(create(1, root, "new", 1));
    a.journal(close(2, NodeRef(R | 1), 1, 1));
    a.journal(chmod(3, NodeRef(R | 1), 0o2755));
    a.data(1, 0, b"y");
    a.journal(chmod(4, pre, 0o6555));
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!((mode("new"), mode("pre")), (0o755, 0o4555));
}

#[test]
fn namespace_operations_apply_in_order() {
    let t = TempDir::new();
    write(&t.path().join("gone"), "");
    fs::create_dir(t.path().join("olddir")).unwrap();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    // Listed, as the remote does before it can remove it.
    node(&tree, root, "gone");
    let ops = vec![
        Op {
            seq: 1,
            kind: OpKind::Mkdir {
                parent: root,
                name: b"sub".to_vec(),
                object: NodeRef(R | 1),
                mode: 0o750,
            },
        },
        create(2, NodeRef(R | 1), "f", 2),
        close(3, NodeRef(R | 2), 1, 0),
        Op {
            seq: 4,
            kind: OpKind::Link {
                parent: root,
                name: b"f-link".to_vec(),
                object: NodeRef(R | 2),
            },
        },
        Op {
            seq: 5,
            kind: OpKind::Symlink {
                parent: NodeRef(R | 1),
                name: b"l".to_vec(),
                object: NodeRef(R | 3),
                target: b"f".to_vec(),
            },
        },
        Op {
            seq: 6,
            kind: OpKind::Unlink {
                parent: root,
                name: b"gone".to_vec(),
            },
        },
        Op {
            seq: 7,
            kind: OpKind::Rmdir {
                parent: root,
                name: b"olddir".to_vec(),
            },
        },
        Op {
            seq: 8,
            kind: OpKind::Rename {
                parent: root,
                name: b"sub".to_vec(),
                new_parent: root,
                new_name: b"dir".to_vec(),
                flags: 0,
            },
        },
        Op {
            seq: 9,
            kind: OpKind::SetAttr {
                object: NodeRef(R | 1),
                mode: Some(0o700),
                size: None,
                atime: None,
                mtime: None,
            },
        },
    ];
    for op in ops.into_iter().rev() {
        a.journal(op);
    }
    assert!(a.finish().is_empty(), "{:?}", a.failures());
    assert_eq!(names(t.path()), ["dir", "f-link"]);
    assert_eq!(names(&t.path().join("dir")), ["f", "l"]);
    assert_eq!(
        fs::read_link(t.path().join("dir/l")).unwrap(),
        Path::new("f")
    );
    assert_eq!(
        fs::metadata(t.path().join("dir"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(t.path().join("dir/f")).unwrap().ino(),
        fs::metadata(t.path().join("f-link")).unwrap().ino()
    );
}

#[test]
fn case_collisions_are_reported_with_both_paths() {
    let t = TempDir::new();
    let insensitive = case_insensitive(t.path());
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    a.journal(create(1, root, "Out.txt", 1));
    a.journal(close(2, NodeRef(R | 1), 1, 1));
    a.journal(create(3, root, "out.txt", 2));
    a.journal(close(4, NodeRef(R | 2), 2, 1));
    a.data(1, 0, b"A");
    a.data(2, 0, b"b");
    write(&t.path().join("b"), "keep");
    a.journal(create(5, root, "a", 3));
    a.journal(close(6, NodeRef(R | 3), 3, 0));
    a.journal(Op {
        seq: 7,
        kind: OpKind::Rename {
            parent: root,
            name: b"a".to_vec(),
            new_parent: root,
            new_name: b"B".to_vec(),
            flags: 0,
        },
    });
    let failures = a.finish().to_vec();
    if insensitive {
        assert_eq!(failures.len(), 2, "{failures:?}");
        assert!(
            failures[0].detail.contains("out.txt") && failures[0].detail.contains("Out.txt"),
            "{failures:?}"
        );
        assert!(failures[1].detail.contains("B and b"), "{failures:?}");
        assert_eq!(fs::read(t.path().join("Out.txt")).unwrap(), b"A");
        assert_eq!(fs::read(t.path().join("b")).unwrap(), b"keep");
        assert_eq!(names(t.path()), ["Out.txt", "a", "b"]);
    } else {
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(names(t.path()), ["B", "Out.txt", "b", "out.txt"]);
    }
}

#[test]
fn missing_content_is_a_failure_and_leaves_nothing() {
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    a.journal(create(1, root, "big", 1));
    a.journal(close(2, NodeRef(R | 1), 1, 100));
    a.data(1, 0, &[7; 50]);
    let failures = a.finish().to_vec();
    assert_eq!(failures.len(), 1);
    assert!(failures[0].detail.contains("big"));
    assert!(names(t.path()).is_empty());
    // A lost connection: the applier goes away mid-upload.
    let (tree, mut a) = applier(&t);
    a.journal(create(1, tree.root(), "half", 1));
    a.journal(close(2, NodeRef(R | 1), 1, 100));
    a.data(1, 0, &[7; 50]);
    drop(a);
    assert!(names(t.path()).is_empty());
}

#[test]
fn failed_objects_do_not_cascade() {
    let t = TempDir::new();
    write(&t.path().join("x"), "");
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    a.journal(Op {
        seq: 1,
        kind: OpKind::Mkdir {
            parent: root,
            name: b"x".to_vec(),
            object: NodeRef(R | 1),
            mode: 0o755,
        },
    });
    a.journal(create(2, NodeRef(R | 1), "f", 2));
    a.journal(close(3, NodeRef(R | 2), 1, 0));
    let failures = a.finish().to_vec();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!((failures[0].seq, failures[0].errno), (1, 17));
}

#[test]
fn upload_follows_its_file_and_is_never_listed() {
    let t = TempDir::new();
    fs::create_dir(t.path().join("tmp")).unwrap();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let tmp = node(&tree, root, "tmp");
    a.journal(create(1, tmp, "x.o", 1));
    a.journal(close(2, NodeRef(R | 1), 4, 6));
    a.data(4, 0, b"abc");
    assert_eq!(fs::read_dir(t.path().join("tmp")).unwrap().count(), 1);
    assert!(getdir(&tree, tmp).is_empty(), "temporary file listed");
    a.journal(Op {
        seq: 3,
        kind: OpKind::Rename {
            parent: tmp,
            name: b"x.o".to_vec(),
            new_parent: root,
            new_name: b"x.o".to_vec(),
            flags: 0,
        },
    });
    a.journal(Op {
        seq: 4,
        kind: OpKind::Rmdir {
            parent: root,
            name: b"tmp".to_vec(),
        },
    });
    assert!(a.failures().is_empty(), "{:?}", a.failures());
    a.data(4, 3, b"def");
    assert_eq!(fs::read(t.path().join("x.o")).unwrap(), b"abcdef");
    assert!(a.finish().is_empty());
    assert_eq!(names(t.path()), ["x.o"]);
}

#[test]
fn failed_upload_is_reported_with_its_close_write() {
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    // No temporary file can be made, even by root: the tree's root directory is gone. The early
    // data fails before the CLOSE_WRITE, the late data after it.
    fs::remove_dir(t.path()).unwrap();
    a.data(5, 0, b"abc");
    a.journal(create(1, root, "early", 1));
    a.journal(close(2, NodeRef(R | 1), 5, 3));
    a.journal(create(3, root, "late", 2));
    a.journal(close(4, NodeRef(R | 2), 6, 3));
    a.data(6, 0, b"abc");
    let seqs: Vec<u64> = a.failures().iter().map(|f| f.seq).collect();
    assert_eq!(seqs, [2, 4]);
    assert_eq!(a.report().seq, 4);
    assert_eq!(a.finish().len(), 2);
}

#[test]
fn data_of_a_file_that_cannot_be_applied_is_not_kept() {
    let t = TempDir::new();
    let (_, mut a) = applier(&t);
    // Its directory was never made: the CLOSE_WRITE fails. Data before and after it leaves no
    // temporary file open until the session ends.
    a.data(5, 0, b"ab");
    a.journal(create(1, NodeRef(R | 9), "f", 1));
    a.journal(close(2, NodeRef(R | 1), 5, 4));
    a.data(5, 2, b"cd");
    a.data(6, 0, b"x");
    a.journal(create(3, NodeRef(R | 9), "g", 2));
    a.journal(close(4, NodeRef(R | 2), 6, 1));
    assert_eq!(names(t.path()), Vec::<String>::new());
    assert!(!a.failures().is_empty());
    a.finish();
}

#[test]
fn a_hashed_output_that_cannot_be_applied_is_answered() {
    let t = TempDir::new();
    let (_, mut a) = applier(&t);
    // Its directory was never made: the file fails, and its upload is not wanted.
    a.journal(create(1, NodeRef(R | 9), "big", 1));
    a.journal(Op {
        seq: 2,
        kind: OpKind::CloseWrite {
            object: NodeRef(R | 1),
            content: 5,
            size: 2 << 20,
            hash: Some([1; 32]),
            delta: false,
        },
    });
    let r = a.report();
    assert_eq!(r.hashed.len(), 1);
    assert_eq!((r.hashed[0].content, r.hashed[0].have), (5, true));
}

#[test]
fn created_file_never_closed_is_a_failure() {
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    a.journal(create(1, tree.root(), "f", 1));
    let failures = a.finish().to_vec();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0].seq, 1);
}

#[test]
fn temporary_names() {
    assert!(is_temp(b".acola-1f-0123456789ab.tmp"));
    for n in [
        ".acola-1f.tmp",
        ".acola--0123456789ab.tmp",
        ".acola-1f-0123456789ab",
        "a.tmp",
    ] {
        assert!(!is_temp(n.as_bytes()), "{n}");
    }
}

// ---- 4.5 tree identity ----

#[test]
fn tree_root_rule() {
    let t = TempDir::new();
    let p = t.path();
    fs::create_dir_all(p.join("repo/src/lib/deep")).unwrap();
    fs::create_dir(p.join("repo/.git")).unwrap();
    assert_eq!(tree_root(&p.join("repo/src/lib")), p.join("repo"));
    write(&p.join("repo/src/.acola"), "");
    assert_eq!(tree_root(&p.join("repo/src/lib/deep")), p.join("repo/src"));
    fs::create_dir(p.join("plain")).unwrap();
    assert_eq!(tree_root(&p.join("plain")), p.join("plain"));
    // A home's `.acola` directory is no marker.
    fs::create_dir_all(p.join("home/.acola")).unwrap();
    fs::create_dir(p.join("home/proj")).unwrap();
    assert_eq!(tree_root(&p.join("home/proj")), p.join("home/proj"));
    // Without git, the nearest marker up.
    write(&p.join("plain/.acola"), "");
    fs::create_dir_all(p.join("plain/a/b")).unwrap();
    assert_eq!(tree_root(&p.join("plain/a/b")), p.join("plain"));
}

#[test]
fn a_nested_work_tree_is_its_own_tree() {
    let t = TempDir::new();
    let p = t.path();
    // A main checkout with an untracked marker and a git worktree inside it: its `.git` is a
    // file, and it has no marker of its own.
    fs::create_dir_all(p.join("main/.git")).unwrap();
    write(&p.join("main/.acola"), "");
    fs::create_dir_all(p.join("main/wt/one/src")).unwrap();
    write(
        &p.join("main/wt/one/.git"),
        "gitdir: ../../.git/worktrees/one\n",
    );
    assert_eq!(tree_root(&p.join("main/wt/one/src")), p.join("main/wt/one"));
    // Its own marker still marks a subtree.
    write(&p.join("main/wt/one/src/.acola"), "");
    assert_eq!(
        tree_root(&p.join("main/wt/one/src")),
        p.join("main/wt/one/src")
    );
    // Outside the worktree the main checkout's marker counts.
    fs::create_dir_all(p.join("main/docs")).unwrap();
    assert_eq!(tree_root(&p.join("main/docs")), p.join("main"));
}

#[test]
fn tree_ids_follow_the_tree_not_the_path() {
    let t = TempDir::new();
    let p = t.path();
    let reg = Registry::at(p.join("data"));
    let other_machine = Registry::at(p.join("data2"));
    fs::create_dir(p.join("tree")).unwrap();
    let first = reg.identify(&p.join("tree"), 100).unwrap();
    assert_eq!(reg.identify(&p.join("tree"), 101).unwrap().id, first.id);

    // Moved within its volume: same id and key, new path.
    fs::rename(p.join("tree"), p.join("moved")).unwrap();
    let moved = reg.identify(&p.join("moved"), 102).unwrap();
    assert_eq!((moved.id, moved.key), (first.id, first.key));
    assert_eq!(
        (moved.path.as_path(), moved.used),
        (p.join("moved").as_path(), 102)
    );

    // Another tree at the old path, while the first still exists: a new id.
    fs::create_dir(p.join("tree")).unwrap();
    let second = reg.identify(&p.join("tree"), 103).unwrap();
    assert_ne!(second.id, first.id);
    assert_eq!(reg.entries().unwrap().len(), 2);

    // Another machine, same path: another id.
    assert_ne!(
        other_machine.identify(&p.join("tree"), 104).unwrap().id,
        second.id
    );

    // A tree restored at its path after its root is gone (here: replaced) takes the entry over.
    fs::remove_dir(p.join("tree")).unwrap();
    fs::create_dir(p.join("tree")).unwrap();
    assert_eq!(reg.identify(&p.join("tree"), 105).unwrap().id, second.id);

    let forgotten = reg.forget(&p.join("moved")).unwrap().unwrap();
    assert_eq!(forgotten.id, first.id);
    assert_eq!(reg.entries().unwrap().len(), 1);
    let mode = fs::metadata(p.join("data/trees"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn a_malformed_registry_line_is_named_without_its_text() {
    let t = TempDir::new();
    let data = t.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let key = "ab".repeat(32);
    std::fs::write(
        data.join("trees"),
        format!(
            "acola-trees 1\n{}\t{}\t1\t{key}\n",
            "00".repeat(16),
            "11".repeat(16)
        ),
    )
    .unwrap();
    let e = Registry::at(&data).identify(t.path(), 0).unwrap_err();
    let text = e.to_string();
    assert!(text.contains("line 2"), "{text}");
    assert!(!text.contains(&key) && !text.contains("abab"), "{text}");
}

#[test]
fn registry_paths_round_trip() {
    for p in [
        &b"plain"[..],
        b"tab\there\nnew\\line",
        b"\xff\xfe not utf-8",
        "ünï".as_bytes(),
    ] {
        assert_eq!(crate::identity::escape_round_trip(p).unwrap(), p);
    }
}

#[test]
fn an_earlier_mtime_keeps_a_placed_file_known() {
    // macOS moves a file's birth time back to an earlier mtime: later operations on the file
    // still find it (git's hard links to `git`, a lock file touched and rewritten).
    let t = TempDir::new();
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    let touch = |seq, obj| Op {
        seq,
        kind: OpKind::SetAttr {
            object: NodeRef(R | obj),
            mode: None,
            size: None,
            atime: None,
            mtime: Some(MTIME),
        },
    };
    a.journal(create(1, root, "git", 1));
    a.journal(close(2, NodeRef(R | 1), 1, 3));
    a.data(1, 0, b"elf");
    a.journal(touch(3, 1));
    a.journal(Op {
        seq: 4,
        kind: OpKind::Link {
            parent: root,
            name: b"git-add".to_vec(),
            object: NodeRef(R | 1),
        },
    });
    a.journal(touch(5, 1));
    a.journal(create(6, root, "lock", 2));
    a.journal(close(7, NodeRef(R | 2), 2, 1));
    a.data(2, 0, b"1");
    a.journal(touch(8, 2));
    a.journal(touch(9, 2));
    a.journal(close(10, NodeRef(R | 2), 3, 1));
    a.journal(set_mtime(11, NodeRef(R | 2)));
    a.data(3, 0, b"2");
    assert!(a.finish().is_empty(), "{:?}", a.finish());
    let ino = |n| fs::metadata(t.path().join(n)).unwrap().ino();
    assert_eq!(ino("git"), ino("git-add"));
    assert_eq!(fs::read(t.path().join("lock")).unwrap(), b"2");
    assert_eq!(names(t.path()), ["git", "git-add", "lock"]);
}

/// The node table's files are those listings showed, with their sizes and paths.
#[test]
fn the_node_table_lists_the_files_shown() {
    let t = TempDir::new();
    let p = t.path();
    fs::create_dir_all(p.join("d/e")).unwrap();
    write(&p.join("top"), "1");
    write(&p.join("d/e/f"), "four");
    write(&p.join("d/g"), "x");
    let tree = Tree::open(p).unwrap();
    let d = node(&tree, tree.root(), "d");
    let e = node(&tree, d, "e");
    let f = node(&tree, e, "f");
    let mut files = tree.files();
    files.sort();
    let want = [("d/e/f", 4), ("d/g", 1), ("top", 1)].map(|(p, n)| (PathBuf::from(p), n));
    assert_eq!(files, want);
    assert_eq!(tree.path_of(f), Some(PathBuf::from("d/e/f")));
    assert_eq!(tree.path_of(tree.root()), Some(PathBuf::new()));
    assert_eq!(tree.path_of(NodeRef::remote(1)), None);
}

// ---- delta copy-back (delta-copy-back D3) ----

fn random(n: usize, seed: u64) -> Vec<u8> {
    acola_proto::fuzz::Rng(seed).bytes(n)
}

/// CLOSE_WRITE of `new` with its hash, asking for a delta.
fn close_delta(seq: u64, obj: NodeRef, content: u64, new: &[u8]) -> Op {
    let mut op = close(seq, obj, content, new.len() as u64);
    if let OpKind::CloseWrite { hash, delta, .. } = &mut op.kind {
        *hash = Some(*blake3::hash(new).as_bytes());
        *delta = true;
    }
    op
}

/// The parts of `new` against signature `s`, as the agent finds them.
fn parts(s: &crate::Sums, new: &[u8]) -> Vec<delta::Part> {
    use std::io::Write;
    let ix = delta::Index::new(s.size, s.block, &s.sums).unwrap();
    let mut f = tempfile::tempfile().unwrap();
    f.write_all(new).unwrap();
    let mut parts = Vec::new();
    delta::scan(&ix, &f, new.len() as u64, &mut |p| {
        delta::add(&mut parts, p);
        true
    })
    .unwrap();
    parts
}

fn ends(r: &crate::Report) -> Vec<(u64, bool)> {
    r.delta_ends
        .iter()
        .map(|e| (e.content, e.refetch))
        .collect()
}

/// A 2 MiB `big` in a tree, an applier, and the build's new content of it with 4 KiB inserted
/// in the middle and 5000 bytes removed near the start: the signature it answered with.
fn delta_setup(t: &TempDir) -> (Arc<Tree>, Applier, Vec<u8>, crate::Sums) {
    let old = random(2 << 20, 1);
    fs::write(t.path().join("big"), &old).unwrap();
    let mut new = old.clone();
    new.splice(1 << 20..1 << 20, random(4096, 2));
    new.drain(300_000..305_000);
    let (tree, mut a) = applier(t);
    let big = node(&tree, tree.root(), "big");
    a.journal(close_delta(1, big, 7, &new));
    a.journal(set_mtime(2, big));
    let mut r = a.report();
    assert!(r.hashed.is_empty(), "answered by the signature");
    assert_eq!(r.signatures.len(), 1);
    let s = r.signatures.pop().unwrap();
    assert_eq!((s.content, s.size), (7, old.len() as u64));
    (tree, a, new, s)
}

use crate::delta;

#[test]
fn delta_with_a_block_inserted_and_removed() {
    let t = TempDir::new();
    let (_tree, mut a, new, s) = delta_setup(&t);
    let p = parts(&s, &new);
    let literal: usize = p.iter().map(|p| p.literal.len()).sum();
    assert!(literal < 64 << 10, "{literal}");
    // In two frames, the second first.
    let half = p.len() / 2;
    let first: u64 = p[..half]
        .iter()
        .map(|x| {
            let blocks = (x.block..x.block + x.blocks)
                .map(|b| delta::block_at(s.size, s.block, b).unwrap().1)
                .sum::<u64>();
            x.literal.len() as u64 + blocks
        })
        .sum();
    a.delta(7, first, &p[half..]);
    assert!(fs::read(t.path().join("big")).unwrap() != new);
    a.delta(7, 0, &p[..half]);
    assert!(fs::read(t.path().join("big")).unwrap() == new);
    let r = a.report();
    assert_eq!(ends(&r), [(7, false)]);
    assert_eq!(r.outputs.len(), 1);
    assert!(a.finish().is_empty());
    assert_eq!(names(t.path()), ["big"]);
}

#[test]
fn delta_with_a_corrupted_literal_is_refetched() {
    let t = TempDir::new();
    let (_tree, mut a, new, s) = delta_setup(&t);
    let old = fs::read(t.path().join("big")).unwrap();
    let mut p = parts(&s, &new);
    let l = p.iter_mut().find(|p| !p.literal.is_empty()).unwrap();
    l.literal[0] ^= 1;
    a.delta(7, 0, &p);
    // Nothing with the wrong content is placed; the agent is asked for the whole file.
    assert!(fs::read(t.path().join("big")).unwrap() == old);
    let r = a.report();
    assert_eq!(ends(&r), [(7, true)]);
    assert!(r.outputs.is_empty());
    // Late DELTA frames are ignored; the whole file comes as WDATA.
    a.delta(7, 0, &parts(&s, &new));
    a.data(7, 0, &new[..1000]);
    a.data(7, 1000, &new[1000..]);
    assert!(fs::read(t.path().join("big")).unwrap() == new);
    let r = a.report();
    assert!(r.delta_ends.is_empty());
    assert_eq!(r.outputs.len(), 1);
    assert!(a.finish().is_empty());
}

#[test]
fn delta_against_a_changed_base_is_refetched() {
    let t = TempDir::new();
    let (_tree, mut a, new, s) = delta_setup(&t);
    // Changed here after its signature, in place.
    let f = fs::OpenOptions::new()
        .write(true)
        .open(t.path().join("big"))
        .unwrap();
    std::os::unix::fs::FileExt::write_at(&f, b"x", 0).unwrap();
    a.delta(7, 0, &parts(&s, &new));
    assert_eq!(ends(&a.report()), [(7, true)]);
    // The whole file comes; the file changed here is kept, the build's goes beside it.
    a.data(7, 0, &new);
    assert!(a.failures()[0].kept);
    assert_eq!(fs::read(t.path().join("big")).unwrap()[0], b'x');
    assert!(fs::read(t.path().join("big.acola-build-7")).unwrap() == new);
}

#[test]
fn delta_parts_that_do_not_fit_are_refetched() {
    let t = TempDir::new();
    for bad in [
        // Past the base's last block.
        delta::Part {
            literal: Vec::new(),
            block: u64::MAX - 1,
            blocks: 3,
        },
        // Past the content's end.
        delta::Part {
            literal: vec![0; 5 << 20],
            block: 0,
            blocks: 0,
        },
    ] {
        let (_tree, mut a, new, _s) = delta_setup(&t);
        a.delta(7, 0, &[bad]);
        assert_eq!(ends(&a.report()), [(7, true)]);
        a.data(7, 0, &new);
        assert!(fs::read(t.path().join("big")).unwrap() == new);
        a.finish();
    }
}

#[test]
fn delta_of_a_removed_file_ends() {
    let t = TempDir::new();
    let (tree, mut a, new, s) = delta_setup(&t);
    a.journal(unlink(3, tree.root(), "big"));
    assert_eq!(ends(&a.report()), [(7, false)]);
    a.delta(7, 0, &parts(&s, &new));
    assert!(a.finish().is_empty());
    assert!(names(t.path()).is_empty());
}

#[test]
fn delta_only_when_asked_and_with_a_base() {
    let t = TempDir::new();
    let old = random(2 << 20, 1);
    fs::write(t.path().join("big"), &old).unwrap();
    fs::write(t.path().join("small"), &old[..1000]).unwrap();
    let new = random(2 << 20, 3);
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    // Not asked.
    let mut op = close_delta(1, node(&tree, root, "big"), 1, &new);
    if let OpKind::CloseWrite { delta, .. } = &mut op.kind {
        *delta = false;
    }
    a.journal(op);
    // A new file: nothing to build on.
    a.journal(create(2, root, "fresh", 1));
    a.journal(close_delta(3, NodeRef(R | 1), 2, &new));
    // A base below 1 MiB.
    a.journal(close_delta(4, node(&tree, root, "small"), 3, &new));
    let r = a.report();
    assert!(r.signatures.is_empty());
    let have: Vec<_> = r.hashed.iter().map(|h| (h.content, h.have)).collect();
    assert_eq!(have, [(1, false), (2, false), (3, false)]);
}

#[test]
fn delta_over_a_file_renamed_onto_the_base() {
    // A linker's temporary file, renamed over its output before CLOSE_WRITE arrives.
    let t = TempDir::new();
    let old = random(2 << 20, 1);
    fs::write(t.path().join("out"), &old).unwrap();
    let mut new = old.clone();
    new[0] ^= 1;
    let (tree, mut a) = applier(&t);
    let root = tree.root();
    node(&tree, root, "out");
    a.journal(create(1, root, "out.tmp", 1));
    a.journal(rename(2, root, "out.tmp", root, "out"));
    a.journal(close_delta(3, NodeRef(R | 1), 9, &new));
    a.journal(set_mtime(4, NodeRef(R | 1)));
    let s = a.report().signatures.pop().expect("a signature");
    let p = parts(&s, &new);
    let literal: usize = p.iter().map(|p| p.literal.len()).sum();
    assert_eq!(literal, s.block as usize);
    a.delta(9, 0, &p);
    assert!(fs::read(t.path().join("out")).unwrap() == new);
    assert_eq!(ends(&a.report()), [(9, false)]);
    assert!(a.finish().is_empty());
    assert_eq!(names(t.path()), ["out"]);
}
