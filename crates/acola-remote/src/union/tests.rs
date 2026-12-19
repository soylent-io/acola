use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use super::*;
use crate::overlay::{Disk, Kind as UpKind, RealDisk};

/// A lower layer in memory that counts the lookups it gave out.
#[derive(Default)]
struct FakeLower {
    nodes: Mutex<HashMap<Ino, FakeNode>>,
    refs: Mutex<HashMap<Ino, i64>>,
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

impl Lower for FakeLower {
    fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Option<Attr>, Errno> {
        let nodes = self.nodes.lock().unwrap();
        let Some(&ino) = nodes.get(&parent).ok_or(libc::ESTALE)?.children.get(name) else {
            return Ok(None);
        };
        *self.refs.lock().unwrap().entry(ino).or_default() += 1;
        Ok(Some(FakeLower::attr_of(ino, &nodes[&ino])))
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

    fn list(&self, ino: Ino) -> Result<Arc<Vec<DirItem>>, Errno> {
        let nodes = self.nodes.lock().unwrap();
        Ok(Arc::new(
            nodes[&ino]
                .children
                .iter()
                .map(|(name, &c)| DirItem {
                    name: name.clone().into(),
                    attr: FakeLower::attr_of(c, &nodes[&c]),
                })
                .collect(),
        ))
    }

    fn read(&self, ino: Ino, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
        let nodes = self.nodes.lock().unwrap();
        let d = &nodes[&ino].data;
        let at = (offset as usize).min(d.len());
        Ok(d[at..(at + size as usize).min(d.len())].to_vec())
    }
}

fn setup(paths: &[&str]) -> (tempfile::TempDir, Arc<FakeLower>, Union) {
    let t = tempfile::tempdir().unwrap();
    let lower = FakeLower::new(paths);
    let u = Union::new(lower.clone(), &t.path().join("upper")).unwrap();
    (t, lower, u)
}

/// The node at `path`, looked up from the root.
fn walk(u: &Union, path: &str) -> Option<Attr> {
    let mut a = u.getattr(ROOT, None).unwrap();
    for part in path.split('/') {
        a = u.lookup(a.ino, part.as_bytes()).unwrap()?;
    }
    Some(a)
}

fn names(u: &Union, ino: Ino) -> Vec<String> {
    let fh = u.opendir(ino).unwrap();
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
    let fh = u.open(ino, libc::O_RDONLY).unwrap();
    let b = u.read(fh, 0, 1 << 16).unwrap();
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

    let fh = u.open(f.ino, libc::O_WRONLY).unwrap();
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
    let lower_file = lower.lookup(2, b"a.c").unwrap().unwrap().ino;
    assert_eq!(
        lower.read(lower_file, 0, 10).unwrap(),
        b"hello",
        "the client's file stays"
    );
    assert_eq!(names(&u, src.ino), ["a.c", "l"]);
}

#[test]
fn removals_leave_whiteouts_and_a_new_directory_over_one_is_opaque() {
    let (t, _lower, u) = setup(&["d/x=1", "d/y=2", "e/"]);
    let d = walk(&u, "d").unwrap();
    assert_eq!(u.unlink(ROOT, b"d", true), Err(libc::ENOTEMPTY));
    u.unlink(d.ino, b"x", false).unwrap();
    assert_eq!(up_kind(&t, "d/x"), Some(UpKind::Whiteout));
    assert_eq!(u.lookup(d.ino, b"x").unwrap(), None);
    assert_eq!(names(&u, d.ino), ["y"]);
    assert_eq!(u.unlink(d.ino, b"x", false), Err(libc::ENOENT));
    assert_eq!(u.unlink(ROOT, b"d", true), Err(libc::ENOTEMPTY));
    u.unlink(d.ino, b"y", false).unwrap();
    u.unlink(ROOT, b"d", true).unwrap();
    assert_eq!(up_kind(&t, "d"), Some(UpKind::Whiteout));
    assert_eq!(names(&u, ROOT), ["e"]);

    let d2 = u.mkdir(ROOT, b"d", 0o750).unwrap();
    let m = RealDisk.meta(&t.path().join("upper/d")).unwrap().unwrap();
    assert!(m.opaque && m.kind == UpKind::Dir);
    assert!(
        names(&u, d2.ino).is_empty(),
        "the client's entries stay hidden"
    );
    assert_eq!(u.lookup(d2.ino, b"y").unwrap(), None);

    // A new file over a whiteout is a file.
    let e = walk(&u, "e").unwrap();
    let (_, fh) = u.create(e.ino, b"n", 0o600).unwrap();
    u.release(fh);
    assert_eq!(u.create(e.ino, b"n", 0o600).map(|_| ()), Err(libc::EEXIST));
    u.unlink(e.ino, b"n", false).unwrap();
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
    assert_eq!(u.rename(ROOT, b"d", ROOT, b"d2", 0), Err(libc::EXDEV));
    u.rename(d.ino, b"f", g.ino, b"f2", 0).unwrap();
    assert_eq!(up_kind(&t, "d/f"), Some(UpKind::Whiteout));
    assert_eq!(std::fs::read(t.path().join("upper/g/f2")).unwrap(), b"abc");
    assert_eq!(names(&u, d.ino), Vec::<String>::new());
    assert_eq!(names(&u, g.ino), ["f2"]);

    // An upper-only directory moves with its entries.
    let n = u.mkdir(ROOT, b"n", 0o755).unwrap();
    u.symlink(n.ino, b"s", b"t").unwrap();
    u.rename(ROOT, b"n", g.ino, b"n", 0).unwrap();
    assert_eq!(names(&u, n.ino), ["s"]);
    assert_eq!(
        u.rename(g.ino, b"n", ROOT, b"d", rename_flags::NOREPLACE),
        Err(libc::EEXIST)
    );
    assert_eq!(
        u.rename(g.ino, b"n", ROOT, b"x", rename_flags::EXCHANGE),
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
    u.unlink(ROOT, b"b", false).unwrap();
    assert_eq!(names(&u, ROOT), ["a", "c", "d"]);
    let c = walk(&u, "c").unwrap();
    assert_eq!(read_all(&u, c.ino), b"3");
}

#[test]
fn lookups_of_the_lower_layer_are_given_back() {
    let (_t, lower, u) = setup(&["d/f=1"]);
    let d = walk(&u, "d").unwrap();
    let f = u.lookup(d.ino, b"f").unwrap().unwrap();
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
    let a = u
        .setattr(
            f.ino,
            None,
            &SetAttrs {
                mode: Some(0o600),
                size: Some(2),
                atime: None,
                mtime: None,
            },
        )
        .unwrap();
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
    let fh = u.open(f.ino, libc::O_WRONLY).unwrap();
    u.release(fh);
    assert!(t.path().join("upper/a/b/f").exists());
    u.forget(f.ino, 1);
    assert_eq!(lower.held(), 0, "the copy-up's lookups are given back");
}
