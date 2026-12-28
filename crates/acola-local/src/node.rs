//! The node table: NodeRef ↔ path within the tree (design.md D3, D22).
//!
//! A NodeRef is the object's file id. The table remembers each object's names (parent NodeRef and
//! name) as listings and lookups reveal them, and resolves a NodeRef by opening its parent
//! directory below the root, following no link and crossing no mount, then checking the object's
//! (file id, birth time). Mount points get ids of their own and show as empty directories.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use acola_proto::{Kind, NodeRef};

use crate::platform::{self, RawEntry, Stat, err};

/// Names remembered per hard-linked file.
const MAX_LINKS: usize = 4;
/// Deepest path resolved.
const MAX_DEPTH: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Link {
    parent: NodeRef,
    name: Box<[u8]>,
}

#[derive(Debug)]
struct Node {
    /// Most recent first; one for a directory.
    links: Vec<Link>,
    /// The name last forgotten, for messages about an object that has none left.
    former: Option<Link>,
    birth: Option<i64>,
    /// Set for a mount point: the attributes it shows.
    mount: Option<Stat>,
    /// A regular file's attributes as last shown to the remote or left by the applier: the file
    /// the build saw. Others differ when the file was changed here during the build.
    seen: Option<Seen>,
}

/// What [`Node::seen`] records of a regular file: the mtime and size compared, and the ctime
/// that orders the records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    mtime: i64,
    size: u64,
    ctime: i64,
}

fn seen_of(st: &Stat) -> Option<Seen> {
    (st.kind == Kind::File).then_some(Seen {
        mtime: st.mtime,
        size: st.size,
        ctime: st.ctime,
    })
}

/// How a record of an object changes [`Node::seen`].
#[derive(Clone, Copy)]
enum Record {
    /// The applier's own content or change: always recorded.
    Applied,
    /// Shown to the remote by a request thread: recorded only where nothing is, or to refresh the
    /// ctime of a record with the same mtime and size. A file changed here keeps its old record,
    /// so it counts as changed even when the remote looked at it after the change; a stat taken
    /// before the applier's change and stored after it changes nothing either.
    Shown,
    /// Shown again before the build saw anything: replaces what an older stat recorded.
    Afresh,
    /// A new name of an object the applier renamed or linked: the record stays as it is, so a
    /// change made here before is still seen.
    Moved,
}

impl Seen {
    fn same_content(&self, o: &Seen) -> bool {
        (self.mtime, self.size) == (o.mtime, o.size)
    }
}

impl Record {
    /// `seen` after a record of `st`.
    fn updated(self, seen: Option<Seen>, st: &Stat) -> Option<Seen> {
        let new = seen_of(st);
        match (self, seen, new) {
            (Record::Applied, _, _) | (Record::Shown, None, _) => new,
            (Record::Shown, Some(old), Some(n)) if n.same_content(&old) && n.ctime >= old.ctime => {
                new
            }
            (Record::Afresh, old, Some(n)) if old.is_none_or(|o| n.ctime >= o.ctime) => new,
            (Record::Shown | Record::Afresh | Record::Moved, _, _) => seen,
        }
    }

    fn update(self, seen: &mut Option<Seen>, st: &Stat) {
        *seen = self.updated(*seen, st);
    }
}

#[derive(Default)]
struct Nodes {
    map: HashMap<NodeRef, Node>,
    mounts: HashMap<Link, NodeRef>,
}

impl Nodes {
    /// The record of the object `st` (file id and birth time, D3).
    fn object(&self, st: &Stat) -> Option<&Node> {
        (self.map.get(&NodeRef(st.ino))).filter(|n| same_birth(n.birth, st.birth))
    }
}

/// The local tree: its root and the node table.
pub struct Tree {
    root: OwnedFd,
    root_stat: Stat,
    nodes: RwLock<Nodes>,
}

/// An object found by its NodeRef: its parent directory, its name there and its attributes.
pub struct Located {
    pub parent: NodeRef,
    pub dir: OwnedFd,
    pub name: Box<[u8]>,
    pub stat: Stat,
}

/// What a NodeRef stands for.
pub enum Resolved {
    Root(Stat),
    /// Shown as an empty, read-only directory.
    MountPoint(Stat),
    Object(Located),
}

/// A directory opened by its NodeRef.
pub enum Opened {
    Dir(OwnedFd, Stat),
    MountPoint(Stat),
}

impl Tree {
    /// Opens the tree rooted at `path`.
    pub fn open(path: &Path) -> io::Result<Tree> {
        let root = platform::open_root(path)?;
        let root_stat = platform::fstat(root.as_fd())?;
        if NodeRef::local(root_stat.ino).is_none() {
            return Err(err(libc::EOVERFLOW));
        }
        Ok(Tree {
            root,
            root_stat,
            nodes: RwLock::default(),
        })
    }

    pub fn root(&self) -> NodeRef {
        NodeRef(self.root_stat.ino)
    }

    /// Whether a thread panicked holding the node table's lock: every other method would panic.
    pub fn poisoned(&self) -> bool {
        self.nodes.is_poisoned()
    }

    pub fn root_fd(&self) -> BorrowedFd<'_> {
        self.root.as_fd()
    }

    /// Records the entries of directory `parent`, as shown to the remote, and returns their
    /// NodeRefs, in order. One entry whose inode cannot be a local id (bit 62 or 63 set) fails the
    /// whole listing with EOVERFLOW. `afresh`: the build saw nothing of them before.
    pub fn learn_all(
        &self,
        parent: NodeRef,
        entries: &[RawEntry],
        afresh: bool,
    ) -> io::Result<Vec<NodeRef>> {
        let record = if afresh {
            Record::Afresh
        } else {
            Record::Shown
        };
        let mut nodes = self.nodes.write().unwrap();
        entries
            .iter()
            .map(|e| self.learn_one(&mut nodes, parent, e, record))
            .collect()
    }

    /// Records one entry of directory `parent`, shown to the remote, and returns its NodeRef.
    pub fn learn_shown(&self, parent: NodeRef, e: &RawEntry) -> io::Result<NodeRef> {
        self.learn_one(&mut self.nodes.write().unwrap(), parent, e, Record::Shown)
    }

    /// Records one entry of directory `parent` that the applier made or wrote.
    pub fn learn(&self, parent: NodeRef, e: &RawEntry) -> io::Result<NodeRef> {
        self.learn_one(&mut self.nodes.write().unwrap(), parent, e, Record::Applied)
    }

    /// Records a name the applier gave an object by a rename or a link; what the build saw of the
    /// object stays as it was.
    pub fn learn_name(&self, parent: NodeRef, e: &RawEntry) -> io::Result<NodeRef> {
        self.learn_one(&mut self.nodes.write().unwrap(), parent, e, Record::Moved)
    }

    fn learn_one(
        &self,
        nodes: &mut Nodes,
        parent: NodeRef,
        e: &RawEntry,
        record: Record,
    ) -> io::Result<NodeRef> {
        if e.mount_point {
            let link = Link {
                parent,
                name: e.name.as_slice().into(),
            };
            let next = NodeRef::mount(nodes.mounts.len() as u64 + 1);
            let id = *nodes.mounts.entry(link.clone()).or_insert(next);
            let stat = Stat {
                ino: id.0,
                ..e.stat.clone()
            };
            match nodes.map.get_mut(&id) {
                Some(n) => n.mount = Some(stat),
                None => {
                    nodes.map.insert(
                        id,
                        Node {
                            links: vec![link],
                            former: None,
                            birth: None,
                            mount: Some(stat),
                            seen: None,
                        },
                    );
                }
            }
            return Ok(id);
        }
        let id = NodeRef::local(e.stat.ino).ok_or_else(|| err(libc::EOVERFLOW))?;
        if id == self.root() {
            return Ok(id);
        }
        let node = nodes.map.entry(id).or_insert_with(|| Node {
            links: Vec::new(),
            former: None,
            birth: e.stat.birth,
            mount: None,
            seen: None,
        });
        // A new birth time under the same file id (a reused id, or a birth moved back by an
        // earlier mtime on macOS) is recorded the same way: only the applier's own object
        // replaces the record, so a file replaced or changed here counts as changed.
        record.update(&mut node.seen, &e.stat);
        let first = node.links.first();
        if node.birth == e.stat.birth
            && first.is_some_and(|l| l.parent == parent && *l.name == *e.name)
        {
            return Ok(id);
        }
        if node.birth != e.stat.birth {
            // The file id was reused: a new object.
            node.links.clear();
            node.birth = e.stat.birth;
        }
        if e.stat.kind == Kind::Dir {
            node.links.clear();
        } else {
            node.links
                .retain(|l| l.parent != parent || *l.name != *e.name);
            node.links.truncate(MAX_LINKS - 1);
        }
        node.links.insert(
            0,
            Link {
                parent,
                name: e.name.as_slice().into(),
            },
        );
        Ok(id)
    }

    /// Records the birth time `node` has now, after setting its times moved it.
    pub fn set_birth(&self, node: NodeRef, birth: Option<i64>) {
        if let Some(n) = self.nodes.write().unwrap().map.get_mut(&node) {
            n.birth = birth;
        }
    }

    /// Records the attributes the applier left `node` with, after changing a file the build saw.
    pub fn saw(&self, node: NodeRef, st: &Stat) {
        self.record(node, st, Record::Applied);
    }

    /// Records the attributes `node` was shown to the remote with.
    pub fn shown(&self, node: NodeRef, st: &Stat) {
        self.record(node, st, Record::Shown);
    }

    fn record(&self, node: NodeRef, st: &Stat, record: Record) {
        if st.ino != node.0 {
            return;
        }
        // Request threads show unchanged files most of the time: no write lock then.
        let changes = |n: &Node| record.updated(n.seen, st) != n.seen;
        if !self
            .nodes
            .read()
            .unwrap()
            .map
            .get(&node)
            .is_some_and(changes)
        {
            return;
        }
        if let Some(n) = self.nodes.write().unwrap().map.get_mut(&node) {
            record.update(&mut n.seen, st);
        }
    }

    /// Whether the regular file `st` is as last recorded by a listing, a lookup or
    /// [`Tree::saw`]: the same object (file id and birth time, D3) with the same mtime and size.
    /// False for an object never recorded: the build cannot have seen it.
    pub fn unchanged(&self, st: &Stat) -> bool {
        let nodes = self.nodes.read().unwrap();
        let seen = nodes.object(st).and_then(|n| n.seen);
        seen.zip(seen_of(st))
            .is_some_and(|(a, b)| a.same_content(&b))
    }

    /// Whether a listing, a lookup or the applier recorded the object `st` (D3's identity).
    pub fn known(&self, st: &Stat) -> bool {
        self.nodes.read().unwrap().object(st).is_some()
    }

    /// Forgets that `name` in `parent` names `node`, after an unlink or a rename.
    pub fn unlearn(&self, node: NodeRef, parent: NodeRef, name: &[u8]) {
        if let Some(n) = self.nodes.write().unwrap().map.get_mut(&node)
            && let Some(i) = n
                .links
                .iter()
                .position(|l| l.parent == parent && *l.name == *name)
        {
            let link = n.links.remove(i);
            if n.links.is_empty() {
                n.former = Some(link);
            }
        }
    }

    /// The attributes a mount point shows: an empty, read-only directory.
    fn mount_point(&self, node: NodeRef) -> Option<Stat> {
        if !node.is_mount_point() {
            return None;
        }
        let nodes = self.nodes.read().unwrap();
        nodes.map.get(&node)?.mount.clone().map(mount_shown)
    }

    /// The names from the root to `node`, through each object's most recent name.
    /// How many names lead from the root to `node`; 0 for one not reachable.
    pub fn depth(&self, node: NodeRef) -> usize {
        self.path(node).map_or(0, |p| p.len())
    }

    fn path(&self, node: NodeRef) -> io::Result<Vec<Box<[u8]>>> {
        self.path_in(&self.nodes.read().unwrap(), node)
    }

    fn path_in(&self, nodes: &Nodes, node: NodeRef) -> io::Result<Vec<Box<[u8]>>> {
        let mut path = Vec::new();
        let mut cur = node;
        while cur != self.root() {
            let n = nodes.map.get(&cur).ok_or_else(|| err(libc::ESTALE))?;
            let link = n.links.first().ok_or_else(|| err(libc::ENOENT))?;
            // A mount point has a path but nothing below it does.
            if (n.mount.is_some() && cur != node) || path.len() >= MAX_DEPTH {
                return Err(err(libc::ENOENT));
            }
            path.push(link.name.clone());
            cur = link.parent;
        }
        path.reverse();
        Ok(path)
    }

    /// The path of directory or file `node` below the root, `/`-separated; empty for the root.
    pub fn path_bytes(&self, node: NodeRef) -> io::Result<Vec<u8>> {
        Ok(self.path(node)?.join(&b'/'))
    }

    /// The path of `node` relative to the root, through each object's most recent name; none for
    /// one not reachable.
    pub fn path_of(&self, node: NodeRef) -> Option<PathBuf> {
        self.path(node).ok().map(|p| joined(&p))
    }

    /// Every regular file shown to the remote or applied, with its size as then: the tree as far
    /// as listings showed it. A hard-linked file is listed once, under its most recent name.
    pub fn files(&self) -> Vec<(PathBuf, u64)> {
        let nodes = self.nodes.read().unwrap();
        // Each directory's path, resolved once.
        let mut dirs: HashMap<NodeRef, Option<PathBuf>> = HashMap::new();
        let mut files = nodes
            .map
            .values()
            .filter_map(|n| {
                let seen = n.seen?;
                let link = n.links.first()?;
                let dir = dirs.entry(link.parent).or_insert_with(|| {
                    // Nothing below a mount point has a path.
                    let mount = nodes
                        .map
                        .get(&link.parent)
                        .is_some_and(|d| d.mount.is_some());
                    let path = self.path_in(&nodes, link.parent).ok();
                    path.filter(|_| !mount).map(|p| joined(&p))
                });
                let path = dir.as_ref()?.join(OsStr::from_bytes(&link.name));
                Some((path, std::cmp::Reverse(seen.ctime), seen.size))
            })
            .collect::<Vec<_>>();
        // A stale node may still hold a name a newer one took: the newest per path.
        files.sort_unstable();
        files.dedup_by(|a, b| a.0 == b.0);
        files.into_iter().map(|(p, _, size)| (p, size)).collect()
    }

    /// A real object's names and birth time.
    fn links(&self, node: NodeRef) -> io::Result<(Vec<Link>, Option<i64>)> {
        let nodes = self.nodes.read().unwrap();
        let n = nodes.map.get(&node).ok_or_else(|| err(libc::ESTALE))?;
        if n.mount.is_some() {
            return Err(err(libc::EXDEV));
        }
        Ok((n.links.clone(), n.birth))
    }

    /// The path of `node` relative to the root, for messages: by the name it had last if it has
    /// none left; `?` and its id for an unknown one.
    pub fn display(&self, node: NodeRef) -> String {
        match self.path(node) {
            Ok(p) if p.is_empty() => ".".into(),
            Ok(p) => joined(&p).to_string_lossy().into_owned(),
            Err(_) => {
                let nodes = self.nodes.read().unwrap();
                let former = nodes.map.get(&node).and_then(|n| n.former.clone());
                drop(nodes);
                match former {
                    Some(l) => self.display_in(l.parent, &l.name),
                    None => format!("?{:x}", node.0),
                }
            }
        }
    }

    /// The path of `name` in directory `dir`, for messages.
    pub fn display_in(&self, dir: NodeRef, name: &[u8]) -> String {
        let name = String::from_utf8_lossy(name);
        match self.display(dir) {
            d if d == "." => name.into_owned(),
            d => format!("{d}/{name}"),
        }
    }

    /// Opens a directory of the tree below the root.
    fn open_path(&self, path: &[Box<[u8]>]) -> io::Result<(OwnedFd, Stat)> {
        let names: Vec<&[u8]> = path.iter().map(|n| &n[..]).collect();
        platform::open_beneath(self.root.as_fd(), self.root_stat.mount, &names)
    }

    /// Opens the directory `node`, or gives the attributes of a mount point.
    pub fn open_dir(&self, node: NodeRef) -> io::Result<Opened> {
        if node == self.root() {
            let (fd, st) = self.open_path(&[])?;
            return Ok(Opened::Dir(fd, st));
        }
        if let Some(st) = self.mount_point(node) {
            return Ok(Opened::MountPoint(st));
        }
        let (links, birth) = self.links(node)?;
        let mut last = err(libc::ENOENT);
        for link in links {
            let opened = self.path(link.parent).and_then(|mut path| {
                path.push(link.name);
                let (fd, st) = self.open_path(&path)?;
                check(node, birth, &st)?;
                Ok(Opened::Dir(fd, st))
            });
            match opened {
                Ok(o) => return Ok(o),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// Opens a directory to change it: a mount point cannot be.
    pub fn dir_fd(&self, node: NodeRef) -> io::Result<OwnedFd> {
        match self.open_dir(node)? {
            Opened::Dir(fd, _) => Ok(fd),
            Opened::MountPoint(_) => Err(err(libc::EXDEV)),
        }
    }

    /// Finds an object other than the root or a mount point: its parent directory, name and
    /// attributes.
    pub fn locate(&self, node: NodeRef) -> io::Result<Located> {
        if node == self.root() {
            return Err(err(libc::EINVAL));
        }
        let (links, birth) = self.links(node)?;
        let mut last = err(libc::ENOENT);
        for link in links {
            let found = self.dir_fd(link.parent).and_then(|dir| {
                let stat = platform::stat_at(dir.as_fd(), &link.name)?;
                check(node, birth, &stat)?;
                Ok(Located {
                    parent: link.parent,
                    dir,
                    name: link.name.clone(),
                    stat,
                })
            });
            match found {
                Ok(l) => return Ok(l),
                Err(e) => {
                    if e.raw_os_error() == Some(libc::ENOENT) {
                        self.unlearn(node, link.parent, &link.name);
                    }
                    last = e;
                }
            }
        }
        Err(last)
    }

    /// What `node` stands for.
    pub fn resolve(&self, node: NodeRef) -> io::Result<Resolved> {
        if node == self.root() {
            return Ok(Resolved::Root(platform::fstat(self.root.as_fd())?));
        }
        if let Some(st) = self.mount_point(node) {
            return Ok(Resolved::MountPoint(st));
        }
        self.locate(node).map(Resolved::Object)
    }
}

/// Names joined into a relative path.
fn joined(names: &[Box<[u8]>]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(&names.join(&b'/')))
}

/// A mount point shows as an empty, read-only directory.
pub fn mount_shown(st: Stat) -> Stat {
    Stat {
        kind: Kind::Dir,
        mode: 0o555,
        size: 0,
        nlink: 2,
        ..st
    }
}

/// Whether two birth times are the same, where both are known.
fn same_birth(a: Option<i64>, b: Option<i64>) -> bool {
    a.zip(b).is_none_or(|(a, b)| a == b)
}

/// (file id, birth time) identity (D3): a reused file id is another object.
pub fn check(node: NodeRef, birth: Option<i64>, st: &Stat) -> io::Result<()> {
    if st.ino != node.0 || !same_birth(birth, st.birth) {
        return Err(err(libc::ESTALE));
    }
    Ok(())
}
