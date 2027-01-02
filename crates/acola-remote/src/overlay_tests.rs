//! The overlay mode's host state against a fake disk that loses what was not synced, and a
//! fake client that applies whole files and loses what it had not confirmed (change
//! overlay-mode, task 5.1).

use std::collections::BTreeMap;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use acola_proto::Kind as K;

use crate::hostfile::HostFile;
use crate::overlay::*;
use crate::stream::{Offer, Stamp};
use std::sync::atomic::Ordering::Relaxed;

#[derive(Debug, Clone, PartialEq)]
struct Node {
    kind: Kind,
    data: Vec<u8>,
    mode: u32,
    mtime: i64,
    ctime: i64,
    opaque: bool,
    ino: u64,
}

#[derive(Default)]
struct State {
    cur: BTreeMap<PathBuf, Node>,
    durable: BTreeMap<PathBuf, Node>,
    boot: u32,
    next_ino: u64,
    /// Mutating operations so far, and the one at which the process dies.
    ops: usize,
    crash_at: Option<usize>,
    dead: bool,
}

/// A disk in memory: `cur` is what the running system sees, `durable` what a power loss keeps.
#[derive(Clone, Default)]
pub(crate) struct FakeDisk(Arc<Mutex<State>>);

fn dead() -> io::Error {
    io::Error::other("the process died (test)")
}

impl FakeDisk {
    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Counts a mutating operation; the process dies at `crash_at`.
    fn op(&self) -> io::Result<std::sync::MutexGuard<'_, State>> {
        let mut s = self.st();
        if s.dead {
            return Err(dead());
        }
        s.ops += 1;
        if s.crash_at == Some(s.ops) {
            s.dead = true;
            return Err(dead());
        }
        Ok(s)
    }

    fn node(s: &mut State, kind: Kind, data: &[u8]) -> Node {
        s.next_ino += 1;
        Node {
            kind,
            data: data.to_vec(),
            mode: if kind == Kind::Dir { 0o755 } else { 0o644 },
            mtime: s.next_ino as i64 * 1000,
            ctime: s.next_ino as i64 * 1000,
            opaque: false,
            ino: s.next_ino,
        }
    }

    /// The build writes a file through the overlay: its name reaches the disk, its content
    /// only once synced, so a power loss leaves it empty.
    pub(crate) fn build_write(&self, p: &str, data: &[u8]) {
        let mut s = self.st();
        mkdirs(&mut s.cur, Path::new(p).parent().unwrap());
        mkdirs(&mut s.durable, Path::new(p).parent().unwrap());
        let n = Self::node(&mut s, Kind::File, data);
        let torn = Node {
            data: Vec::new(),
            ..n.clone()
        };
        s.cur.insert(p.into(), n);
        s.durable.insert(p.into(), torn);
    }

    fn build_entry(&self, p: &str, kind: Kind, opaque: bool) {
        let mut s = self.st();
        mkdirs(&mut s.cur, Path::new(p).parent().unwrap());
        let mut n = Self::node(&mut s, kind, b"");
        n.opaque = opaque;
        s.cur.insert(p.into(), n);
    }

    pub(crate) fn build_link(&self, p: &str, target: &[u8]) {
        self.build_entry(p, Kind::Symlink, false);
        self.st().cur.get_mut(Path::new(p)).unwrap().data = target.to_vec();
    }

    /// The host loses power and boots again.
    fn power_loss(&self) {
        let mut s = self.st();
        s.cur = s.durable.clone();
        s.boot += 1;
        s.dead = false;
        s.crash_at = None;
    }

    /// The process is started again after it died, on the same boot.
    fn restart(&self) {
        let mut s = self.st();
        s.dead = false;
        s.crash_at = None;
    }

    fn data(&self, p: &Path) -> Option<Vec<u8>> {
        let s = self.st();
        s.cur.get(&follow(&s.cur, p)).map(|n| n.data.clone())
    }

    /// The build writes `data` over a file and gives it its old mtime.
    pub(crate) fn rewrite_same_mtime(&self, p: &str, data: &[u8]) {
        let mtime = self.st().cur[Path::new(p)].mtime;
        self.build_write(p, data);
        self.st().cur.get_mut(Path::new(p)).unwrap().mtime = mtime;
    }

    /// The build removes `p` with everything below it, which leaves no whiteout where the client
    /// had nothing.
    pub(crate) fn build_remove(&self, p: &str) {
        let mut s = self.st();
        s.cur.retain(|k, _| !k.starts_with(p));
        s.durable.retain(|k, _| !k.starts_with(p));
    }

    fn exists(&self, p: &str) -> bool {
        self.st().cur.contains_key(Path::new(p))
    }
}

/// A directory's mtime changes with its entries, as on a real disk.
fn touch_parent(s: &mut State, p: &Path) {
    s.next_ino += 1;
    let t = s.next_ino as i64;
    if let Some(n) = p.parent().and_then(|d| s.cur.get_mut(d)) {
        n.mtime = t;
    }
}

fn mkdirs(m: &mut BTreeMap<PathBuf, Node>, p: &Path) {
    for a in p.ancestors() {
        if a.as_os_str().is_empty() || a == Path::new("/") {
            continue;
        }
        m.entry(a.into()).or_insert(Node {
            kind: Kind::Dir,
            data: Vec::new(),
            mode: 0o755,
            mtime: 0,
            ctime: 0,
            opaque: false,
            ino: 0,
        });
    }
}

/// `p` with the symlinks above its last name followed, as the kernel does.
fn follow(m: &BTreeMap<PathBuf, Node>, p: &Path) -> PathBuf {
    let Some((dir, name)) = p.parent().zip(p.file_name()) else {
        return p.into();
    };
    let dir = follow(m, dir);
    match m.get(&dir).filter(|n| n.kind == Kind::Symlink) {
        Some(n) => follow(
            m,
            &dir.with_file_name(std::ffi::OsStr::from_bytes(&n.data))
                .join(name),
        ),
        None => dir.join(name),
    }
}

fn children<'a>(
    m: &'a BTreeMap<PathBuf, Node>,
    dir: &'a Path,
) -> impl Iterator<Item = &'a PathBuf> {
    m.keys().filter(move |k| k.parent() == Some(dir))
}

impl Disk for FakeDisk {
    fn boot_id(&self) -> io::Result<String> {
        Ok(format!("boot-{}", self.st().boot))
    }

    fn read(&self, p: &Path) -> io::Result<Option<Vec<u8>>> {
        if self.st().dead {
            return Err(dead());
        }
        Ok(self.data(p))
    }

    fn put(&self, p: &Path, data: &[u8]) -> io::Result<()> {
        let mut s = self.op()?;
        let n = Self::node(&mut s, Kind::File, data);
        s.cur.insert(p.into(), n.clone());
        mkdirs(&mut s.durable, p.parent().unwrap());
        s.durable.insert(p.into(), n);
        Ok(())
    }

    fn append(&self, p: &Path, data: &[u8]) -> io::Result<()> {
        let mut s = self.op()?;
        let fresh = Self::node(&mut s, Kind::File, b"");
        let n = s.cur.entry(p.into()).or_insert(fresh);
        n.data.extend_from_slice(data);
        let n = n.clone();
        mkdirs(&mut s.durable, p.parent().unwrap());
        s.durable.insert(p.into(), n);
        Ok(())
    }

    fn remove(&self, p: &Path) -> io::Result<()> {
        let mut s = self.op()?;
        touch_parent(&mut s, p);
        assert!(
            children(&s.cur, p).next().is_none(),
            "removing a directory with entries: {}",
            p.display()
        );
        s.cur.remove(p);
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let mut s = self.op()?;
        touch_parent(&mut s, from);
        if !s.cur.contains_key(from) {
            return Err(io::ErrorKind::NotFound.into());
        }
        let moved: Vec<_> = s.cur.extract_if(.., |k, _| k.starts_with(from)).collect();
        for (k, n) in moved {
            let rest = k.strip_prefix(from).unwrap();
            // Joining an empty path would add a slash.
            let k = match rest.as_os_str().is_empty() {
                true => to.to_path_buf(),
                false => to.join(rest),
            };
            s.cur.insert(k, n);
        }
        Ok(())
    }

    fn mkdir_all(&self, p: &Path) -> io::Result<()> {
        let mut s = self.op()?;
        mkdirs(&mut s.cur, p);
        Ok(())
    }

    fn read_link(&self, p: &Path) -> io::Result<Vec<u8>> {
        self.data(p)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn remove_all(&self, p: &Path) -> io::Result<()> {
        let mut s = self.op()?;
        s.cur.retain(|k, _| !k.starts_with(p));
        Ok(())
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<Entry>> {
        let s = self.st();
        if s.dead {
            return Err(dead());
        }
        // A whiteout is named as one in the listing, as on unionfs.
        Ok(children(&s.cur, dir)
            .map(|k| Entry {
                name: k.file_name().unwrap().as_bytes().to_vec(),
                whiteout: s.cur[k].kind == Kind::Whiteout,
            })
            .collect())
    }

    fn meta(&self, p: &Path) -> io::Result<Option<Meta>> {
        let s = self.st();
        let p = follow(&s.cur, p);
        Ok(s.cur.get(&p).map(|n| Meta {
            kind: n.kind,
            mode: n.mode,
            size: n.data.len() as u64,
            mtime: n.mtime,
            ctime: n.ctime,
            id: (1, n.ino),
            nlink: s
                .cur
                .values()
                .filter(|m| m.ino == n.ino && n.ino != 0)
                .count() as u64,
            opaque: n.opaque,
        }))
    }

    fn set_opaque(&self, dir: &Path, on: bool) -> io::Result<()> {
        let mut s = self.op()?;
        if let Some(n) = s.cur.get_mut(dir) {
            n.opaque = on;
        }
        Ok(())
    }

    fn sync(&self, _p: &Path) -> io::Result<()> {
        let mut s = self.op()?;
        s.durable = s.cur.clone();
        Ok(())
    }

    fn clear_whiteouts(&self, dir: &Path) -> io::Result<()> {
        let mut s = self.op()?;
        s.cur
            .retain(|k, n| !(n.kind == Kind::Whiteout && k.starts_with(dir) && k != dir));
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
struct File {
    seen: Seen,
    data: Vec<u8>,
}

/// The client's tree: files applied whole; `durable` is what it confirmed, which a power loss
/// keeps.
#[derive(Default)]
pub(crate) struct FakeClient {
    disk: FakeDisk,
    files: BTreeMap<Vec<u8>, File>,
    /// Directories made by copy-backs; others exist while a file is below them.
    dirs: std::collections::BTreeSet<Vec<u8>>,
    durable: BTreeMap<Vec<u8>, File>,
    /// Puts before the client dies.
    puts_left: Option<usize>,
    puts: usize,
    chmods: usize,
    /// What the client says of files streamed to it; taken where nothing is set.
    pub(crate) answers: BTreeMap<Vec<u8>, Option<bool>>,
    /// Files a process of the build may be reading.
    held: std::collections::BTreeSet<Vec<u8>>,
    /// Files the build writes to while they are read, once.
    pub(crate) changing: std::collections::BTreeSet<Vec<u8>>,
}

impl FakeClient {
    pub(crate) fn with(disk: &FakeDisk, files: &[(&str, &[u8])]) -> FakeClient {
        let mut c = FakeClient {
            disk: disk.clone(),
            ..FakeClient::default()
        };
        for (i, (p, d)) in files.iter().enumerate() {
            c.files.insert(p.as_bytes().to_vec(), file(d, 1 + i as i64));
        }
        c.durable = c.files.clone();
        c
    }

    /// BYE: everything applied is on disk.
    fn bye(&mut self) {
        self.durable = self.files.clone();
    }

    fn power_loss(&mut self) {
        self.files = self.durable.clone();
        self.puts_left = None;
    }

    pub(crate) fn get(&self, p: &str) -> Option<&[u8]> {
        self.files.get(p.as_bytes()).map(|f| &f.data[..])
    }

    fn edit(&mut self, p: &str, data: &[u8]) {
        let f = file(data, 999_999);
        self.files.insert(p.as_bytes().to_vec(), f.clone());
        self.durable.insert(p.as_bytes().to_vec(), f);
    }

    /// Removes `rel` with everything below it.
    fn remove_tree(&mut self, rel: &[u8]) {
        let prefix = [rel, b"/"].concat();
        let gone = |k: &Vec<u8>| k == rel || k.starts_with(&prefix);
        self.files.retain(|k, _| !gone(k));
        self.dirs.retain(|k| !gone(k));
    }

    pub(crate) fn base(&self, p: &str) -> Base {
        tree_base(&self.files, p.as_bytes())
    }
}

fn file(data: &[u8], mtime: i64) -> File {
    File {
        seen: Seen {
            kind: K::File,
            mode: 0o644,
            size: data.len() as u64,
            mtime,
        },
        data: data.to_vec(),
    }
}

fn link(target: &[u8], mtime: i64) -> File {
    let mut f = file(target, mtime);
    f.seen.kind = K::Symlink;
    f
}

impl crate::stream::Client for FakeClient {
    fn stream(
        &mut self,
        rel: &[u8],
        upper: &HostFile,
        stamp: &Stamp,
        _: &dyn Fn() -> bool,
    ) -> io::Result<bool> {
        let meta = self.disk.meta(&upper.path())?;
        let Some(meta) = meta.filter(|m| m.ctime == stamp.ctime) else {
            return Ok(false);
        };
        if self.changing.remove(rel) {
            return Ok(false);
        }
        self.put(rel, upper, &meta)?;
        Ok(true)
    }

    fn held(&mut self, rel: &[u8]) -> io::Result<bool> {
        Ok(self.held.contains(rel))
    }

    fn taken(&mut self, rel: &[u8]) -> io::Result<Option<bool>> {
        Ok(self.answers.get(rel).copied().unwrap_or(Some(true)))
    }

    fn wait_taken(&mut self, rel: &[u8]) -> io::Result<bool> {
        Ok(self.taken(rel)?.unwrap_or(true))
    }

    fn remove_dir_if_empty(&mut self, rel: &[u8]) -> io::Result<bool> {
        if !self.list(rel)?.is_empty() {
            return Ok(false);
        }
        Ok(self.dirs.remove(rel))
    }
}

impl Client for FakeClient {
    fn stat(&mut self, rel: &[u8]) -> io::Result<Option<Seen>> {
        let prefix = [rel, b"/"].concat();
        let dir = || self.dirs.contains(rel) || self.files.keys().any(|k| k.starts_with(&prefix));
        Ok(self.files.get(rel).map(|f| f.seen).or_else(|| {
            dir().then_some(Seen {
                kind: K::Dir,
                mode: 0o755,
                size: 0,
                mtime: 0,
            })
        }))
    }

    fn link_target(&mut self, rel: &[u8]) -> io::Result<Vec<u8>> {
        Ok(self.files[rel].data.clone())
    }

    fn list(&mut self, rel: &[u8]) -> io::Result<Vec<(Vec<u8>, Seen)>> {
        let prefix = [rel, b"/"].concat();
        let below =
            (self.files.keys().chain(&self.dirs)).filter_map(|k| k.strip_prefix(&prefix[..]));
        let names: std::collections::BTreeSet<Vec<u8>> = below
            .map(|k| k.split(|&b| b == b'/').next().unwrap().to_vec())
            .collect();
        (names.into_iter())
            .map(|n| Ok((n.clone(), self.stat(&[&prefix, &n[..]].concat())?.unwrap())))
            .collect()
    }

    fn put(&mut self, rel: &[u8], upper: &HostFile, meta: &Meta) -> io::Result<()> {
        if let Some(n) = &mut self.puts_left {
            if *n == 0 {
                return Err(io::Error::other("the client died (test)"));
            }
            *n -= 1;
        }
        self.puts += 1;
        match meta.kind {
            Kind::Whiteout => {
                self.remove_tree(rel);
            }
            Kind::File | Kind::Symlink => {
                let data =
                    (self.disk.data(&upper.path())).or_else(|| std::fs::read(upper.path()).ok());
                let data = data.expect("upper file");
                let kind = if meta.kind == Kind::File {
                    K::File
                } else {
                    K::Symlink
                };
                let f = File {
                    seen: Seen {
                        kind,
                        mode: meta.mode,
                        size: data.len() as u64,
                        // A symlink gets the client's own time.
                        mtime: match kind {
                            K::Symlink => 777,
                            _ => meta.mtime,
                        },
                    },
                    data,
                };
                self.remove_tree(rel);
                self.files.insert(rel.to_vec(), f);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn chmod(&mut self, rel: &[u8], mode: u32) -> io::Result<()> {
        self.chmods += 1;
        let f = self
            .files
            .get_mut(rel)
            .ok_or_else(|| io::Error::other("no file"))?;
        f.seen.mode = mode;
        Ok(())
    }

    fn link(&mut self, rel: &[u8], first: &[u8]) -> io::Result<()> {
        let f = self.files[first].clone();
        self.files.insert(rel.to_vec(), f);
        Ok(())
    }

    fn dir(&mut self, rel: &[u8], _mode: u32, only: Option<&[Vec<u8>]>) -> io::Result<()> {
        self.files.remove(rel);
        self.dirs.insert(rel.to_vec());
        if let Some(only) = only {
            let prefix = [rel, b"/"].concat();
            let stays = |k: &Vec<u8>| {
                let Some(rest) = k.strip_prefix(&prefix[..]) else {
                    return true;
                };
                let first = rest.split(|&b| b == b'/').next().unwrap();
                only.iter().any(|o| o == first)
            };
            self.files.retain(|k, _| stays(k));
            self.dirs.retain(stays);
        }
        Ok(())
    }
}

const WORK: &str = "/w";

pub(crate) fn paths() -> Paths {
    Paths { work: WORK.into() }
}

pub(crate) fn up(rel: &str) -> String {
    format!("{WORK}/upper/{rel}")
}

pub(crate) fn keep() -> Keep {
    Keep::new(&[b"target".to_vec()], &[b"**/*.o".to_vec()]).unwrap()
}

fn seen(size: u64, mtime: i64) -> Seen {
    Seen {
        kind: K::File,
        mode: 0o644,
        size,
        mtime,
    }
}

fn meta(kind: Kind, size: u64, mtime: i64) -> Meta {
    Meta {
        kind,
        mode: 0o644,
        size,
        mtime,
        ctime: mtime,
        id: (1, 1),
        nlink: 1,
        opaque: false,
    }
}

#[test]
fn the_reconcile_table() {
    let verdict = |base: Base, now, upper: &Meta| {
        let same = upper.version(b"").still(now, None);
        verdict(base.still(now, None), same, now, upper)
    };
    let upper = meta(Kind::File, 3, 50);
    let base = Base::Present(seen(2, 10));
    // The client still has the base: back.
    assert_eq!(verdict(base, Some(seen(2, 10)), &upper), Verdict::Send);
    // The client already has the build's file.
    assert_eq!(verdict(base, Some(seen(3, 50)), &upper), Verdict::Drop);
    // Changed since: a conflict.
    assert_eq!(verdict(base, Some(seen(2, 11)), &upper), Verdict::Conflict);
    assert_eq!(verdict(base, None, &upper), Verdict::Conflict);
    // A new file.
    assert_eq!(verdict(Base::Absent, None, &upper), Verdict::Send);
    assert_eq!(
        verdict(Base::Absent, Some(seen(1, 1)), &upper),
        Verdict::Conflict
    );
    // No record.
    assert_eq!(verdict(Base::Unknown, None, &upper), Verdict::Send);
    assert_eq!(
        verdict(Base::Unknown, Some(seen(2, 10)), &upper),
        Verdict::Conflict
    );
    assert_eq!(
        verdict(Base::Unknown, Some(seen(3, 50)), &upper),
        Verdict::Drop
    );
    // Only the mode changed: back; a mode changed on the client too is not a conflict.
    let chmod = Meta {
        mode: 0o755,
        ..meta(Kind::File, 2, 10)
    };
    assert_eq!(verdict(base, Some(seen(2, 10)), &chmod), Verdict::Send);
    let both = Seen {
        mode: 0o600,
        ..seen(2, 10)
    };
    assert_eq!(verdict(base, Some(both), &chmod), Verdict::Send);
    assert_eq!(
        verdict(Base::Unknown, Some(seen(2, 10)), &chmod),
        Verdict::Send
    );
    // Deletions.
    let wh = meta(Kind::Whiteout, 0, 0);
    assert_eq!(verdict(base, None, &wh), Verdict::Drop);
    assert_eq!(verdict(base, Some(seen(2, 10)), &wh), Verdict::Send);
    assert_eq!(verdict(base, Some(seen(9, 10)), &wh), Verdict::Conflict);
}

#[test]
fn host_outputs_by_pattern() {
    let k = Keep::new(
        &[b"target".to_vec(), b"a/build".to_vec()],
        &[b"**/*.o".to_vec(), b"**/.deps".to_vec()],
    )
    .unwrap();
    for kept in [
        "target",
        "target/x/y",
        "a/build/z",
        "x.o",
        "src/x.o",
        "src/.deps/a.Po",
        ".deps",
    ] {
        assert!(k.kept(kept.as_bytes()), "{kept}");
    }
    for not in [
        "targets",
        "a",
        "a/builder",
        "src/x.c",
        "src/x.oo",
        "b/build",
    ] {
        assert!(!k.kept(not.as_bytes()), "{not}");
    }
    assert!(Keep::new(&[], &[b"[".to_vec()]).is_err());
}

#[test]
fn the_journal_survives_a_torn_last_record() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("a", b"old")]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("a"), b"new");
    d.build_write(&up("b"), b"b");
    h.note_bases(&|rel| c.base(std::str::from_utf8(rel).unwrap()))
        .unwrap();
    let bytes = d.data(&paths().journal()).unwrap();
    let full = Journal::parse(&bytes);
    assert_eq!(full.bases.len(), 2);
    assert_eq!(full.bases[&b"b".to_vec()], Base::Absent.into());
    assert!(!full.confirmed);
    for cut in 1..bytes.len() {
        let j = Journal::parse(&bytes[..cut]);
        assert!(j.bases.len() < 2, "cut at {cut}");
    }
    let mut corrupt = bytes.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    assert_eq!(Journal::parse(&corrupt).bases.len(), 1);
}

/// A tree's first build in the mode: results back, deletions and an opaque directory
/// applied, host outputs kept, the upper layer left with host outputs only.
#[test]
fn a_clean_build_leaves_only_host_outputs() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(
        &d,
        &[
            ("src/a.c", b"a"),
            ("old.txt", b"x"),
            ("d/one", b"1"),
            ("d/two", b"2"),
        ],
    );
    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    assert!(!st.power_loss);
    let m = d.meta(Path::new(&up("target"))).unwrap().unwrap();
    assert!(m.opaque, "a directory output hides local content");
    // The build.
    d.build_write(&up("src/a.o"), b"obj");
    d.build_write(&up("target/debug/app"), b"elf");
    d.build_write(&up("hello"), b"exe");
    d.build_entry(&up("old.txt"), Kind::Whiteout, false);
    d.build_entry(&up("d"), Kind::Dir, true);
    d.build_write(&up("d/two"), b"new two");
    let bases: BTreeMap<Vec<u8>, Base> = ["hello", "old.txt", "d/two", "d/one", "src/a.o"]
        .iter()
        .map(|p| (p.as_bytes().to_vec(), c.base(p)))
        .collect();
    let r = h
        .copy_back(&mut c, &|rel| {
            bases.get(rel).copied().unwrap_or(Base::Unknown)
        })
        .unwrap();
    assert!(r.conflicts.is_empty() && r.failed.is_empty(), "{r:?}");
    assert_eq!(c.get("hello"), Some(&b"exe"[..]));
    assert_eq!(c.get("old.txt"), None);
    assert_eq!(c.get("d/one"), None, "hidden by the opaque directory");
    assert_eq!(c.get("d/two"), Some(&b"new two"[..]));
    assert_eq!(c.get("src/a.o"), None, "a host output");
    c.bye();
    h.confirm().unwrap();
    for gone in ["hello", "old.txt", "d/two", "d"] {
        assert!(!d.exists(&up(gone)), "{gone} left in upper");
    }
    assert!(d.exists(&up("src/a.o")) && d.exists(&up("target/debug/app")));
    let src = d.meta(Path::new(&up("src"))).unwrap().unwrap();
    assert!(!src.opaque);
    assert!(!d.exists(&format!("{WORK}/overlay/journal")));
    assert!(
        d.names(&paths().state())
            .unwrap()
            .iter()
            .all(|n| !n.starts_with(b"session-")),
        "the marker goes at a clean end"
    );
}

/// A build that only changed a client file's mode: the mode comes back, the content does not.
#[test]
fn a_mode_change_comes_back_without_content() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("run.sh", b"#!/bin/sh")]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    // The copy-up: the client's content and mtime, the build's mode.
    d.build_write(&up("run.sh"), b"#!/bin/sh");
    {
        let mut s = d.st();
        let n = s.cur.get_mut(Path::new(&up("run.sh"))).unwrap();
        (n.mode, n.mtime) = (0o755, 1);
    }
    let base = c.base("run.sh");
    let r = h.copy_back(&mut c, &|_| base).unwrap();
    assert!(r.conflicts.is_empty() && r.failed.is_empty(), "{r:?}");
    assert_eq!((r.sent, c.chmods, c.puts), (1, 1, 0));
    let f = &c.files[&b"run.sh".to_vec()];
    assert_eq!((f.seen.mode, &f.data[..]), (0o755, &b"#!/bin/sh"[..]));
}

/// An interrupt after the build (Ctrl-C twice, a lost link): the next session settles every
/// row of the table before it mounts.
#[test]
fn an_interrupted_copy_back_is_reconciled() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(
        &d,
        &[("same", b"s0"), ("edited", b"e0"), ("applied", b"a0")],
    );
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    for f in ["same", "edited", "applied", "new"] {
        d.build_write(&up(f), format!("{f} by the build").as_bytes());
    }
    let bases: BTreeMap<Vec<u8>, Base> = ["same", "edited", "applied", "new"]
        .iter()
        .map(|p| (p.as_bytes().to_vec(), c.base(p)))
        .collect();
    h.note_bases(&|rel| bases[rel]).unwrap();
    // The client got one result before the link went, then the user edited another.
    let meta = d.meta(Path::new(&up("applied"))).unwrap().unwrap();
    c.put(
        b"applied",
        &HostFile::new(paths().upper(), b"applied"),
        &meta,
    )
    .unwrap();
    c.edit("edited", b"the user's edit");
    drop(h);
    d.restart();

    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    let r = &st.reconciled;
    assert!(!st.power_loss);
    assert_eq!(r.sent, 2, "{r:?}");
    assert_eq!(r.dropped, 1);
    assert_eq!(r.conflicts, [b"edited".to_vec()]);
    assert_eq!(c.get("same"), Some(&b"same by the build"[..]));
    assert_eq!(c.get("new"), Some(&b"new by the build"[..]));
    assert_eq!(c.get("edited"), Some(&b"the user's edit"[..]));
    let aside = set_aside(&c, "edited");
    assert_eq!(aside, [(String::new(), &b"edited by the build"[..])]);
    assert!(!d.exists(&up("edited")), "no longer hides the edit");
    c.bye();
    h.confirm().unwrap();
    assert_eq!(
        d.names(Path::new(&format!("{WORK}/upper"))).unwrap(),
        [b"target".to_vec()]
    );
}

/// A first session interrupted with files, a symlink and a deletion pending. Returns the
/// client's files as it saw them: what the bases come from.
fn interrupted_build(d: &FakeDisk, c: &mut FakeClient) -> BTreeMap<Vec<u8>, File> {
    let first = c.files.clone();
    interrupted(d, c, |d| {
        d.build_write(&up("old"), b"old 1");
        d.build_write(&up("new"), b"new 1");
        d.build_write(&up("extra"), b"extra 1");
        d.build_link(&up("ln"), b"v1");
        d.build_entry(&up("gone"), Kind::Whiteout, false);
    });
    first
}

/// What the second session's build leaves.
fn build_again(d: &FakeDisk) {
    d.build_write(&up("old"), b"old, second");
    d.build_write(&up("new"), b"new, second");
    d.build_entry(&up("extra"), Kind::Whiteout, false);
    d.build_link(&up("ln"), b"v2");
    d.build_write(&up("gone"), b"back, second");
}

fn base_in(files: &BTreeMap<Vec<u8>, File>, rel: &[u8]) -> Base {
    files
        .get(rel)
        .map_or(Base::Absent, |f| Base::Present(f.seen))
}

fn tree_client(d: &FakeDisk) -> FakeClient {
    let mut c = FakeClient::with(d, &[("old", b"old 0"), ("gone", b"gone 0")]);
    c.files.insert(b"ln".to_vec(), link(b"v0", 5));
    c
}

fn assert_second_build_is_here(c: &FakeClient, case: &str) {
    let have: Vec<(&str, &[u8])> = c
        .files
        .iter()
        .map(|(k, f)| (std::str::from_utf8(k).unwrap(), &f.data[..]))
        .collect();
    let want: [(&str, &[u8]); 4] = [
        ("gone", b"back, second"),
        ("ln", b"v2"),
        ("new", b"new, second"),
        ("old", b"old, second"),
    ];
    assert_eq!(have, want, "{case}");
}

/// A build that changes again what its own session's start copied back: its results come back,
/// none is a conflict.
#[test]
fn a_rebuild_after_a_reconcile_is_no_conflict() {
    let d = FakeDisk::default();
    let mut c = tree_client(&d);
    let first = interrupted_build(&d, &mut c);
    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    assert_eq!(st.reconciled.sent, 5, "{:?}", st.reconciled);
    build_again(&d);
    let r = h.copy_back(&mut c, &|rel| base_in(&first, rel)).unwrap();
    assert!(r.conflicts.is_empty() && r.failed.is_empty(), "{r:?}");
    assert_second_build_is_here(&c, "");
    c.bye();
    h.confirm().unwrap();
    assert_eq!(
        d.names(Path::new(&format!("{WORK}/upper"))).unwrap(),
        [b"target".to_vec()]
    );
}

/// A build that removes a directory its session's start made, or makes it again: what was in
/// it goes from the client too.
#[test]
fn a_reconciled_directory_can_be_removed() {
    for again in [false, true] {
        let d = FakeDisk::default();
        let mut c = FakeClient::with(&d, &[]);
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        d.build_write(&up("gen/x"), b"x");
        h.note_bases(&|_| Base::Absent).unwrap();
        drop(h);
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        assert_eq!(c.get("gen/x"), Some(&b"x"[..]));
        d.remove_all(Path::new(&up("gen"))).unwrap();
        if again {
            d.build_entry(&up("gen"), Kind::Dir, true);
            d.build_write(&up("gen/y"), b"y");
        } else {
            d.build_entry(&up("gen"), Kind::Whiteout, false);
        }
        let r = h.copy_back(&mut c, &|_| Base::Absent).unwrap();
        assert!(r.conflicts.is_empty(), "again={again}: {r:?}");
        assert_eq!(c.get("gen/x"), None, "again={again}");
        assert_eq!(c.get("gen/y").is_some(), again);
    }
}

/// Every build makes a directory again, and one was interrupted: its reconcile keeps the local
/// files the directory hid and shows them to the build; a build that ends removes them, one
/// that leaves the directory alone does not.
#[test]
fn a_directory_made_by_every_build_keeps_no_stale_files() {
    for again in [false, true] {
        let d = FakeDisk::default();
        let mut c = FakeClient::with(&d, &[("gen/x", b"x")]);
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        d.build_entry(&up("gen"), Kind::Dir, true);
        d.build_write(&up("gen/y"), b"y");
        h.note_bases(&|_| Base::Absent).unwrap();
        drop(h);
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        assert!(c.get("gen/x").is_some() && c.get("gen/y").is_some());
        let gen_dir = d.meta(Path::new(&up("gen"))).unwrap().unwrap();
        assert!(!gen_dir.opaque, "the build sees what the client has");
        if again {
            d.remove_all(Path::new(&up("gen"))).unwrap();
            d.build_entry(&up("gen"), Kind::Dir, true);
        }
        d.build_write(&up("gen/z"), b"z");
        let r = h.copy_back(&mut c, &|_| Base::Absent).unwrap();
        assert!(r.conflicts.is_empty(), "again={again}: {r:?}");
        assert!(c.get("gen/z").is_some());
        assert_eq!(c.get("gen/x").is_none(), again);
        assert_eq!(c.get("gen/y").is_none(), again);
    }
}

/// The build makes the same file again, with its time, over a file the start left as the user
/// has it; and it removes the one set aside. Both come back.
#[test]
fn a_result_after_a_conflict_at_the_start_comes_back() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("a", b"0")]);
    let first = c.files.clone();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("a"), b"build");
    let made = d.st().cur[Path::new(&up("a"))].clone();
    h.note_bases(&|rel| base_in(&first, rel)).unwrap();
    drop(h);
    c.edit("a", b"the user's edit");
    let first = c.files.clone();
    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    assert_eq!(st.reconciled.conflicts, [b"a".to_vec()]);
    let aside = c.files.keys().find(|k| k.starts_with(b"a.acola-build-"));
    let aside = String::from_utf8(aside.unwrap().clone()).unwrap();
    d.st().cur.insert(up("a").into(), made);
    d.remove(Path::new(&up(&aside))).unwrap();
    d.build_entry(&up(&aside), Kind::Whiteout, false);
    let r = h.copy_back(&mut c, &|rel| base_in(&first, rel)).unwrap();
    assert!(r.conflicts.is_empty(), "{r:?}");
    assert_eq!(c.get("a"), Some(&b"build"[..]));
    assert_eq!(c.files.len(), 1);
}

/// The agent dies within a confirmation; the next session's results are not taken as confirmed
/// when its agent is killed too.
#[test]
fn a_confirmation_covers_its_own_session_only() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("a"), b"1");
    h.copy_back(&mut c, &|_| Base::Absent).unwrap();
    // Dies right after the `confirmed` record.
    let at = d.st().ops + 2;
    d.st().crash_at = Some(at);
    assert!(h.confirm().is_err());
    drop(h);
    d.restart();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("b"), b"2");
    drop(h);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    assert_eq!(c.get("b"), Some(&b"2"[..]));
}

/// The real disk changes the opaque mark of a directory the build left read-only.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_read_only_directory_loses_its_opaque_mark() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("d");
    std::fs::create_dir(&dir).unwrap();
    RealDisk.set_opaque(&dir, true).unwrap();
    let ro = std::fs::Permissions::from_mode(0o555);
    std::fs::set_permissions(&dir, ro).unwrap();
    RealDisk.set_opaque(&dir, false).unwrap();
    let m = RealDisk.meta(&dir).unwrap().unwrap();
    assert_eq!((m.opaque, m.mode), (false, 0o555));
}

/// How the second session ends, before its results came back.
#[derive(Debug, Clone, Copy, PartialEq)]
enum End {
    /// The link went during the build.
    LinkLost,
    /// The agent was killed: it wrote no more records.
    Killed,
    /// The link went after the copy-back was sent, and the client applied none of it.
    AfterCopyBack,
}

/// Two interruptions in a row, with the first one's reconcile applied by the client or lost
/// with the link: either way the third session copies the second build's results back.
#[test]
fn two_interruptions_in_a_row_are_no_conflict() {
    for end in [End::LinkLost, End::Killed, End::AfterCopyBack] {
        for applied in [true, false] {
            for edit in [false, true] {
                let case = format!("{end:?} applied={applied} edit={edit}");
                let d = FakeDisk::default();
                let mut c = tree_client(&d);
                let first = interrupted_build(&d, &mut c);
                let mut h = Host::new(&d, paths(), keep());
                h.start(&mut c, true, true).unwrap();
                let reconciled = c.files.clone();
                build_again(&d);
                let bases = |rel: &[u8]| base_in(&first, rel);
                match end {
                    End::LinkLost => h.note_bases(&bases).unwrap(),
                    End::Killed => {}
                    End::AfterCopyBack => drop(h.copy_back(&mut c, &bases).unwrap()),
                }
                drop(h);
                d.restart();
                c.files = if applied { reconciled } else { first };
                if edit {
                    for f in ["old", "gone"] {
                        c.edit(f, b"the user's edit");
                    }
                    c.files.insert(b"ln".to_vec(), link(b"v9", 999_999));
                }

                let mut h = Host::new(&d, paths(), keep());
                let st = h.start(&mut c, true, true).unwrap();
                let conflicts = &st.reconciled.conflicts;
                if edit {
                    let want = [b"gone".to_vec(), b"ln".to_vec(), b"old".to_vec()];
                    assert_eq!(conflicts, &want, "{case}");
                    assert_eq!(c.get("old"), Some(&b"the user's edit"[..]), "{case}");
                    assert_eq!(c.get("gone"), Some(&b"the user's edit"[..]), "{case}");
                    assert_eq!(c.get("ln"), Some(&b"v9"[..]), "{case}");
                    assert_eq!(c.get("new"), Some(&b"new, second"[..]), "{case}");
                    continue;
                }
                assert!(conflicts.is_empty(), "{case}: {conflicts:?}");
                assert_second_build_is_here(&c, &case);
            }
        }
    }
}

/// The user edits a file the start copied back, and the build then changes it too: the edit
/// stays. A build that writes over an edit the start kept is no conflict: it saw the edit.
#[test]
fn an_edit_after_a_reconcile_is_a_conflict() {
    let d = FakeDisk::default();
    let mut c = tree_client(&d);
    interrupted_build(&d, &mut c);
    c.edit("old", b"edited before the start");
    let mut h = Host::new(&d, paths(), keep());
    let first = c.files.clone();
    let st = h.start(&mut c, true, true).unwrap();
    assert_eq!(st.reconciled.conflicts, [b"old".to_vec()]);
    c.edit("new", b"edited during the build");
    build_again(&d);
    let r = h.copy_back(&mut c, &|rel| base_in(&first, rel)).unwrap();
    assert_eq!(r.conflicts, [b"new".to_vec()], "{r:?}");
    assert_eq!(c.get("new"), Some(&b"edited during the build"[..]));
    assert_eq!(c.get("old"), Some(&b"old, second"[..]));
}

/// The agent dies at every step of a reconcile: the next start finishes it, and a file the
/// user edited before it stays, set aside once.
#[test]
fn a_crash_during_a_reconcile_keeps_the_edit() {
    for crash_at in 1.. {
        let d = FakeDisk::default();
        let mut c = tree_client(&d);
        interrupted_build(&d, &mut c);
        c.edit("old", b"the user's edit");
        let mut h = Host::new(&d, paths(), keep());
        let at = d.st().ops + crash_at;
        d.st().crash_at = Some(at);
        let done = h.start(&mut c, true, true).is_ok();
        drop(h);
        d.restart();
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        let case = format!("crash_at={crash_at}");
        assert_eq!(c.get("old"), Some(&b"the user's edit"[..]), "{case}");
        let aside: Vec<_> = (c.files.iter())
            .filter(|(k, _)| k.windows(12).any(|w| w == b".acola-build"))
            .map(|(_, f)| &f.data[..])
            .collect();
        assert_eq!(aside, [b"old 1"], "{case}");
        for (f, want) in [("new", b"new 1".as_slice()), ("ln", b"v1")] {
            assert_eq!(c.get(f), Some(want), "{case}");
        }
        assert_eq!(c.get("gone"), None, "{case}");
        if done {
            assert!(crash_at > 5, "too few crash points: {crash_at}");
            return;
        }
    }
}

/// Ctrl-C after the build stops copy-back between entries: what was sent stays sent, the rest
/// waits, and the next session sends it.
#[test]
fn a_signal_stops_copy_back_between_entries() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    for f in ["a", "b", "c"] {
        d.build_write(&up(f), f.as_bytes());
    }
    let asked = std::cell::Cell::new(0);
    let stop = || {
        asked.set(asked.get() + 1);
        asked.get() > 1
    };
    let r = h.copy_back_until(&mut c, &|_| Base::Absent, &stop).unwrap();
    assert_eq!((r.sent, r.stopped, r.left), (1, true, 2), "{r:?}");
    assert!(r.lines().last().unwrap().contains("2 results wait"));
    assert_eq!(c.get("a"), Some(&b"a"[..]));
    assert_eq!(c.get("b"), None);
    c.bye();
    h.confirm().unwrap();
    assert!(!d.exists(&up("a")) && d.exists(&up("b")));

    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    assert_eq!(st.reconciled.sent, 2);
    assert_eq!(c.get("c"), Some(&b"c"[..]));
}

/// A signal already there (Ctrl-C during the build) stops copy-back before its first entry,
/// a directory included: nothing reaches the client.
#[test]
fn a_signal_during_the_build_sends_nothing() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("gen/x"), b"x");
    let r = h
        .copy_back_until(&mut c, &|_| Base::Absent, &|| true)
        .unwrap();
    assert_eq!((r.stopped, r.sent, r.left), (true, 0, 1), "{r:?}");
    assert_eq!(c.get("gen/x"), None);
    assert!(d.exists(&up("gen/x")));
}

/// A host power loss mid-build: the lost session's results are never sent, even the ones
/// whose content survived; host outputs stay. One the client got before the loss is not listed.
#[test]
fn a_power_loss_drops_unsent_results() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("Cargo.lock", b"good lock")]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    // Synced (the fake syncs everything) and copied back before the loss.
    d.build_write(&up("a.txt"), b"sent");
    d.sync(Path::new(&up("a.txt"))).unwrap();
    let m = d.meta(Path::new(&up("a.txt"))).unwrap().unwrap();
    c.put(b"a.txt", &HostFile::new(paths().upper(), b"a.txt"), &m)
        .unwrap();
    d.build_write(&up("Cargo.lock"), b"rewritten lock");
    d.build_write(&up("target/obj"), b"o");
    d.power_loss();
    drop(h);
    assert_eq!(
        d.data(Path::new(&up("Cargo.lock"))),
        Some(Vec::new()),
        "torn"
    );

    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, false, true).unwrap();
    assert!(st.power_loss);
    assert_eq!(st.lost, [b"Cargo.lock".to_vec()]);
    assert_eq!(st.lost_here, 1);
    assert!(!d.exists(&up("a.txt")));
    assert_eq!(st.reconciled.sent, 0);
    assert_eq!(c.get("Cargo.lock"), Some(&b"good lock"[..]));
    assert!(!d.exists(&up("Cargo.lock")));
    assert!(d.exists(&up("target/obj")), "host outputs stay");
}

/// V12: the same host state serves both modes, and a switch after an interrupt or a power
/// loss settles the earlier session before the new mode starts.
#[test]
fn switching_modes_keeps_one_host_state() {
    for (interrupt, power_loss) in [(false, false), (true, false), (false, true)] {
        for (first, second) in [(true, false), (false, true)] {
            let d = FakeDisk::default();
            let mut c = FakeClient::with(&d, &[("a", b"a0")]);
            let mut h = Host::new(&d, paths(), keep());
            h.start(&mut c, first, true).unwrap();
            d.build_write(&up("target/kept"), b"k");
            if first {
                d.build_write(&up("a"), b"a1");
                h.note_bases(&|_| Base::Present(seen(2, 1))).unwrap();
            }
            if interrupt || power_loss {
                if power_loss {
                    d.power_loss();
                } else {
                    d.restart();
                }
                drop(h);
            } else {
                if first {
                    h.copy_back(&mut c, &|_| Base::Present(seen(2, 1))).unwrap();
                }
                c.bye();
                h.confirm().unwrap();
            }
            let mut h = Host::new(&d, paths(), keep());
            let st = h.start(&mut c, second, true).unwrap();
            let case = format!("{first}->{second} interrupt={interrupt} power_loss={power_loss}");
            assert_eq!(st.power_loss, power_loss, "{case}");
            let want: &[u8] = if first && !power_loss { b"a1" } else { b"a0" };
            assert_eq!(c.get("a"), Some(want), "{case}");
            if !power_loss {
                assert_eq!(
                    d.data(Path::new(&up("target/kept"))),
                    Some(b"k".to_vec()),
                    "{case}"
                );
            }
            let opaque = d.meta(Path::new(&up("target"))).unwrap().unwrap().opaque;
            assert_eq!(opaque, first || second, "{case}");
            c.bye();
            h.confirm().unwrap();
            assert!(
                !d.exists(&up("a")),
                "{case}: a result left after the confirmation"
            );
        }
    }
}

/// Crash injection (task 5.1): the agent dies at every step of a build's copy-back and
/// confirmation, with and without a power loss of the host, and the client at every put, with
/// and without a power loss of its own. The next session must leave every client file whole
/// (the build's, the earlier one, or set aside), apply nothing torn, and end with only host
/// outputs in the upper layer.
#[test]
fn crash_at_every_step() {
    let mut points = 0;
    for crash_at in 1.. {
        for host_power in [false, true] {
            for client_puts in [None, Some(0), Some(1), Some(2)] {
                for client_power in [false, true] {
                    if run_crash(crash_at, host_power, client_puts, client_power) {
                        points += 1;
                    } else if !host_power && client_puts.is_none() && !client_power {
                        // The whole session ran without reaching the crash point: done.
                        assert!(points > 50, "too few crash points: {points}");
                        return;
                    }
                }
            }
        }
    }
}

/// One crash run; false when the session finished before `crash_at`.
fn run_crash(
    crash_at: usize,
    host_power: bool,
    client_puts: Option<usize>,
    client_power: bool,
) -> bool {
    let case = format!(
        "crash_at={crash_at} host_power={host_power} client_puts={client_puts:?} client_power={client_power}"
    );
    let d = FakeDisk::default();
    let olds: &[(&str, &[u8])] = &[("lock", b"good lock"), ("gone", b"g"), ("keep.c", b"c")];
    let mut c = FakeClient::with(&d, olds);
    let builds: &[(&str, &[u8])] = &[
        ("lock", b"new lock"),
        ("out/bin", b"binary"),
        ("x.o", b"obj"),
    ];
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    let ops_before = d.st().ops;
    for (p, data) in builds {
        d.build_write(&up(p), data);
    }
    d.build_entry(&up("gone"), Kind::Whiteout, false);
    let bases: BTreeMap<Vec<u8>, Base> = ["lock", "out/bin", "gone", "x.o"]
        .iter()
        .map(|p| (p.as_bytes().to_vec(), c.base(p)))
        .collect();
    d.st().crash_at = Some(ops_before + crash_at);
    c.puts_left = client_puts;
    let finished = h
        .copy_back(&mut c, &|rel| {
            bases.get(rel).copied().unwrap_or(Base::Unknown)
        })
        .and_then(|r| {
            if r.failed.is_empty() {
                c.bye();
                h.confirm()
            } else {
                Err(io::Error::other("a put failed"))
            }
        })
        .is_ok();
    let crashed = d.st().dead || client_puts.is_some();
    if finished && !crashed {
        return false;
    }
    drop(h);
    if host_power {
        d.power_loss();
    } else {
        d.restart();
    }
    if client_power {
        c.power_loss();
    }
    c.puts_left = None;
    let lock_before = c.get("lock").map(<[u8]>::to_vec);

    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    c.bye();
    h.confirm().unwrap();
    // Whole files only: each is the build's, the old one, or absent where the build removed it.
    for (p, f) in &c.files {
        let p = std::str::from_utf8(p).unwrap();
        let old = olds.iter().find(|(o, _)| *o == p).map(|(_, d)| *d);
        let new = builds.iter().find(|(b, _)| *b == p).map(|(_, d)| *d);
        let aside = builds
            .iter()
            .find(|(b, _)| p.starts_with(&format!("{b}.acola-build-")))
            .map(|(_, d)| *d);
        let ok = Some(&f.data[..]) == old || Some(&f.data[..]) == new || Some(&f.data[..]) == aside;
        assert!(ok, "{case}: {p} = {:?}", String::from_utf8_lossy(&f.data));
        assert!(!f.data.is_empty() || old == Some(b""), "{case}: {p} torn");
    }
    assert_ne!(
        c.get("x.o"),
        Some(&b"obj"[..]),
        "{case}: a host output came back"
    );
    // After a power loss nothing more of the lost session reaches the client.
    if st.power_loss {
        assert_eq!(c.get("lock").map(<[u8]>::to_vec), lock_before, "{case}");
        assert_eq!(st.reconciled.sent, 0, "{case}");
    }
    let upper: Vec<String> = d
        .st()
        .cur
        .keys()
        .filter_map(|k| k.strip_prefix(format!("{WORK}/upper")).ok())
        .map(|k| k.display().to_string())
        .filter(|k| !k.is_empty())
        .collect();
    for k in &upper {
        assert!(
            keep().kept(k.as_bytes()) || k == "target",
            "{case}: {k} left in upper ({upper:?})"
        );
    }
    true
}

/// A result the client did not take stays, with the marker, for the next start (review fix).
#[test]
fn a_result_not_copied_back_waits_for_the_next_start() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("a"), b"a");
    d.build_write(&up("b"), b"b");
    c.puts_left = Some(1);
    let r = h.copy_back(&mut c, &|_| Base::Absent).unwrap();
    assert_eq!(r.failed.len(), 1);
    // The client exits 70 on it, unless a copy-back after the start's failure sent it.
    assert!(stats(true, &Started::default(), Some(&r)).contains(&("overlay_failed", 1)));
    let start = Started {
        reconciled: r,
        ..Started::default()
    };
    assert!(stats(false, &start, None).contains(&("overlay_failed", 1)));
    assert!(stats(true, &start, Some(&Report::default())).contains(&("overlay_failed", 0)));
    c.bye();
    h.confirm().unwrap();
    let missing = if c.get("a").is_some() { "b" } else { "a" };
    assert!(d.exists(&up(missing)), "kept for later");
    drop(h);
    c.puts_left = None;
    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    assert_eq!(st.reconciled.sent, 1, "{:?}", st.reconciled);
    assert!(c.get(missing).is_some());
    c.bye();
    h.confirm().unwrap();
    assert!(!d.exists(&up(missing)));
}

/// A temporary file the agent's union left goes, unsent.
#[test]
fn a_union_temporary_file_is_not_a_result() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up(".acola-union-0123"), b"half");
    let r = h.copy_back(&mut c, &|_| Base::Absent).unwrap();
    assert!(r.failed.is_empty());
    assert!(c.get(".acola-union-0123").is_none());
    assert!(!d.exists(&up(".acola-union-0123")));
    c.bye();
    h.confirm().unwrap();
}

/// The build removed a directory host output: its whiteout does not stop the next start.
#[test]
fn a_removed_output_directory_is_made_again() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.st().cur.retain(|k, _| !k.starts_with(up("target")));
    d.build_entry(&up("target"), Kind::Whiteout, false);
    c.bye();
    h.confirm().unwrap();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    let m = d.meta(Path::new(&up("target"))).unwrap().unwrap();
    assert_eq!(m.kind, Kind::Dir);
}

/// A symlink with a target of the same length is not taken for the build's.
#[test]
fn a_symlink_is_compared_by_target() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[]);
    c.files.insert(b"cur".to_vec(), link(b"v1", 1));
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_link(&up("cur"), b"v2");
    let r = h.copy_back(&mut c, &|_| Base::Unknown).unwrap();
    assert_eq!(r.dropped, 0, "{r:?}");
}

/// A plain session that joins running plain sessions leaves their markers alone.
#[test]
fn a_joining_plain_session_keeps_the_markers() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[]);
    let mut first = Host::new(&d, paths(), keep());
    first.start(&mut c, false, true).unwrap();
    let mut second = Host::new(&d, paths(), keep());
    let st = second.start(&mut c, false, false).unwrap();
    assert!(!st.power_loss);
    let markers = d.names(&paths().state()).unwrap();
    assert_eq!(
        markers
            .iter()
            .filter(|n| n.starts_with(b"session-"))
            .count(),
        2
    );
}

/// A FIFO the build left is dropped, and the session still ends clean.
#[test]
fn an_unsupported_entry_is_dropped() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_entry(&up("run/fifo"), Kind::Other, false);
    let r = h.copy_back(&mut c, &|_| Base::Absent).unwrap();
    assert_eq!(r.unsupported, [b"run/fifo".to_vec()]);
    c.bye();
    h.confirm().unwrap();
    assert!(!d.exists(&up("run/fifo")));
    assert!(!d.exists(&format!("{WORK}/overlay/journal")));
}

/// A clean build in the mode that leaves `objs` as host outputs (`**/*.o`).
fn build_objects(d: &FakeDisk, c: &mut FakeClient, objs: &[(&str, &[u8])]) {
    let mut h = Host::new(d, paths(), keep());
    h.start(c, true, true).unwrap();
    for (p, data) in objs {
        d.build_write(&up(p), data);
    }
    h.copy_back(c, &|_| Base::Absent).unwrap();
    c.bye();
    h.confirm().unwrap();
}

/// D11's check without a delta (V6): a kept file the client has too goes once the client's
/// version changed since the last start, so plain builds' objects win over dormant globs.
#[test]
fn a_kept_file_changed_here_is_dropped() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("src/a.c", b"a"), ("src/b.c", b"b")]);
    build_objects(
        &d,
        &mut c,
        &[("src/a.o", b"host a"), ("src/b.o", b"host b")],
    );
    // A plain build writes a.o here.
    c.edit("src/a.o", b"local a");
    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    assert_eq!(st.kept_dropped, [b"src/a.o".to_vec()]);
    assert!(!d.exists(&up("src/a.o")) && d.exists(&up("src/b.o")));
    // The build makes a.o again on the host; the local one is unchanged, so it stays.
    d.build_write(&up("src/a.o"), b"host a2");
    h.copy_back(&mut c, &|_| Base::Absent).unwrap();
    c.bye();
    h.confirm().unwrap();
    let mut h = Host::new(&d, paths(), keep());
    assert!(h.start(&mut c, true, true).unwrap().kept_dropped.is_empty());
    assert!(d.exists(&up("src/a.o")));
    c.bye();
    h.confirm().unwrap();
    // Changed here again: dropped again.
    c.files.get_mut(&b"src/a.o"[..]).unwrap().seen.mtime += 1;
    let mut h = Host::new(&d, paths(), keep());
    assert_eq!(
        h.start(&mut c, true, true).unwrap().kept_dropped,
        [b"src/a.o".to_vec()]
    );
}

/// A local copy that a pull left is no local change (change pull-files P8): the host copy
/// stays; a later edit here still drops it.
#[test]
fn a_pulled_copy_does_not_drop_its_kept_file() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("src/a.c", b"a")]);
    build_objects(&d, &mut c, &[("src/a.o", b"host a")]);
    // The pull brings a.o here and records it.
    c.edit("src/a.o", b"host a");
    let manifest = format!("F 420 6 999999 {}\n", acola_proto::hex(b"src/a.o"));
    d.put(
        &crate::pull::manifest_path(Path::new(WORK)),
        manifest.as_bytes(),
    )
    .unwrap();
    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    assert!(st.kept_checked && st.kept_dropped.is_empty());
    assert!(d.exists(&up("src/a.o")));
    c.bye();
    h.confirm().unwrap();
    c.files.get_mut(&b"src/a.o"[..]).unwrap().seen.mtime += 1;
    let mut h = Host::new(&d, paths(), keep());
    assert_eq!(
        h.start(&mut c, true, true).unwrap().kept_dropped,
        [b"src/a.o".to_vec()]
    );
}

/// A kept entry whose directory is gone from the client goes, so the overlay does not bring
/// the directory back (V6).
#[test]
fn a_kept_entry_without_a_local_directory_goes() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("drv/x/x.c", b"x"), ("drv/y/y.c", b"y")]);
    build_objects(&d, &mut c, &[("drv/x/x.o", b"o"), ("drv/y/y.o", b"o")]);
    c.remove_tree(b"drv/x");
    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    assert_eq!(st.kept_dropped, [b"drv/x".to_vec()]);
    assert!(!d.exists(&up("drv/x")) && d.exists(&up("drv/y/y.o")));
}

/// Results still pending keep their directories: the check waits until they came back.
#[test]
fn pending_results_hold_off_the_kept_check() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("drv/x/x.c", b"x")]);
    build_objects(&d, &mut c, &[("drv/x/x.o", b"o")]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("drv/x/new.txt"), b"n");
    h.note_bases(&|_| Base::Absent).unwrap();
    d.restart();
    drop(h);
    c.puts_left = Some(0);
    c.remove_tree(b"drv/x");
    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    assert!(st.kept_dropped.is_empty());
    assert!(!st.kept_checked, "held off: no pull of glob-kept files");
    assert!(d.exists(&up("drv/x/x.o")) && d.exists(&up("drv/x/new.txt")));
}

/// Two sessions of one tree (V8): plain ones share the lock; one in the mode waits for them
/// with a message, and plain ones that come while it waits queue behind it.
#[test]
fn two_sessions_of_one_tree() {
    use std::sync::mpsc;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        work: dir.path().to_path_buf(),
    };
    let never = || panic!("no wait expected");
    let (plain, settle) = lock_tree(&paths, false, never).unwrap();
    assert!(settle);
    plain.lock_shared().unwrap();
    let (joined, settle) = lock_tree(&paths, false, never).unwrap();
    assert!(
        !settle,
        "a plain session joins running ones without settling"
    );

    let (said_tx, said) = mpsc::channel();
    let (got_tx, got) = mpsc::channel();
    let p = paths.clone();
    let overlay = std::thread::spawn(move || {
        let (f, settle) = lock_tree(&p, true, || said_tx.send(()).unwrap()).unwrap();
        got_tx.send(settle).unwrap();
        // Holds the tree a while.
        std::thread::sleep(Duration::from_millis(300));
        drop(f);
    });
    said.recv_timeout(Duration::from_secs(5))
        .expect("the waiting message");
    let (late_tx, late) = mpsc::channel();
    let p = paths.clone();
    let later = std::thread::spawn(move || {
        let (_f, settle) = lock_tree(&p, false, || {}).unwrap();
        late_tx.send(settle).unwrap();
    });
    let short = Duration::from_millis(200);
    assert!(
        got.recv_timeout(short).is_err(),
        "waits for the plain sessions"
    );
    assert!(
        late.recv_timeout(short).is_err(),
        "queues behind the waiting one"
    );
    drop((plain, joined));
    assert!(got.recv_timeout(Duration::from_secs(5)).unwrap());
    assert!(
        late.recv_timeout(short).is_err(),
        "not while the mode holds the tree"
    );
    assert!(late.recv_timeout(Duration::from_secs(5)).unwrap());
    overlay.join().unwrap();
    later.join().unwrap();
}

/// A parent of an output directory, which only the host has, and a directory a glob matches,
/// stay through the kept check.
#[test]
fn the_kept_check_keeps_output_parents_and_glob_directories() {
    let d = FakeDisk::default();
    let keep = || Keep::new(&[b"build/out".to_vec()], &[b"**/gen".to_vec()]).unwrap();
    let mut c = FakeClient::with(&d, &[("src/gen/a.h", b"a")]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("build/out/app"), b"elf");
    d.build_write(&up("src/gen/b.h"), b"b");
    c.bye();
    h.confirm().unwrap();
    c.edit("src/gen/c.h", b"c");
    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    assert!(st.kept_dropped.is_empty(), "{:?}", st.kept_dropped);
    assert!(d.exists(&up("build/out/app")) && d.exists(&up("src/gen/b.h")));
}

/// A session in the mode waiting for the tree keeps a plain one's lock exclusive: flock's
/// conversion would let the waiter in.
#[test]
fn the_lock_stays_exclusive_while_a_session_in_the_mode_waits() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        work: dir.path().to_path_buf(),
    };
    let (f, _) = lock_tree(&paths, false, || {}).unwrap();
    let turn = crate::workdir::open_lock_at(&paths.turn()).unwrap();
    turn.lock().unwrap();
    // As a child between fork and exec holds it.
    let _copy = turn.try_clone().unwrap();
    share_tree(&paths, &f).unwrap();
    let probe = crate::workdir::open_lock(&paths.state()).unwrap();
    assert!(probe.try_lock_shared().is_err(), "still exclusive");
    drop(turn);
    share_tree(&paths, &f).unwrap();
    probe.try_lock_shared().expect("shared once nobody waits");
}

/// unionfs leaves a whiteout for each removal in a directory host output: they go after the
/// session, and at the next start after an interrupted one (freebsd-overlay G3).
#[test]
fn whiteouts_in_host_outputs_are_cleared() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("old.txt", b"x")]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_entry(&up("target/debug/tmp1"), Kind::Whiteout, false);
    d.build_entry(&up("old.txt"), Kind::Whiteout, false);
    let r = h.copy_back(&mut c, &|rel| c_base(rel)).unwrap();
    assert_eq!(r.sent, 1, "{r:?}");
    assert!(!d.exists(&up("target/debug/tmp1")));
    assert!(d.exists(&up("target/debug")));
    assert_eq!(c.get("old.txt"), None);
    c.bye();
    h.confirm().unwrap();

    // Killed during the build: the next start clears them.
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_entry(&up("target/tmp2"), Kind::Whiteout, false);
    drop(h);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, false, true).unwrap();
    assert!(!d.exists(&up("target/tmp2")));
}

fn c_base(rel: &[u8]) -> Base {
    match rel {
        b"old.txt" => Base::Present(seen(1, 1)),
        _ => Base::Unknown,
    }
}

/// The client's tree for the rename guard: `ld` and `keepme` with files, `gone` and `fresh`
/// with one each.
fn dirs_client(d: &FakeDisk) -> FakeClient {
    FakeClient::with(
        d,
        &[
            ("ld/sub/l", b"l"),
            ("keepme/f", b"f"),
            ("gone/g", b"g"),
            ("fresh/h", b"h"),
        ],
    )
}

/// What the build first saw at a client directory: the fake client's directory version.
fn dir_base(_: &[u8]) -> Base {
    Base::Present(Seen {
        kind: K::Dir,
        mode: 0,
        size: 0,
        mtime: 0,
    })
}

/// unionfs renames a client directory without its entries; the build listed `gone` and
/// `fresh` before removing them (freebsd-overlay G5).
fn renames_and_removals(d: &FakeDisk) {
    // mv ld ld2
    d.build_entry(&up("ld"), Kind::Whiteout, false);
    d.build_entry(&up("ld2"), Kind::Dir, false);
    // mv keepme x; mkdir keepme
    d.build_entry(&up("keepme"), Kind::Dir, true);
    // rm -r gone
    d.build_entry(&up("gone"), Kind::Whiteout, false);
    // rm -r fresh; mkdir fresh
    d.build_entry(&up("fresh"), Kind::Dir, true);
}

#[test]
fn a_directory_renamed_under_unionfs_stays() {
    let d = FakeDisk::default();
    let mut c = dirs_client(&d);
    let listed = |rel: &[u8]| rel == b"gone" || rel == b"fresh";
    let mut h = Host::new(&d, paths(), keep());
    h.guard_dirs(&listed);
    h.start(&mut c, true, true).unwrap();
    renames_and_removals(&d);
    let r = h.copy_back(&mut c, &dir_base).unwrap();
    assert_eq!(r.dirs_kept, [b"keepme".to_vec(), b"ld".to_vec()], "{r:?}");
    assert_eq!(c.get("ld/sub/l"), Some(&b"l"[..]), "renamed: stays");
    assert_eq!(
        c.get("keepme/f"),
        Some(&b"f"[..]),
        "renamed, made again: stays"
    );
    assert_eq!(c.get("gone/g"), None, "listed and removed");
    assert_eq!(c.get("fresh/h"), None, "listed, removed and made again");
    assert!(c.dirs.contains(b"ld2".as_slice()));
    assert!(
        r.lines()
            .iter()
            .any(|l| l.contains("ld: the build renamed"))
    );
    c.bye();
    h.confirm().unwrap();
    assert!(!d.exists(&up("ld")), "the whiteout went");
}

/// What is in a renamed directory stays too, though the build made a directory of the same name
/// in the new one, or removed a file of its own there.
#[test]
fn what_a_renamed_directory_held_stays() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("ld/sub/l", b"l"), ("ld/tmp", b"t")]);
    let first = c.files.clone();
    // The build listed `sub` before it renamed `ld`.
    let listed = |rel: &[u8]| rel == b"ld/sub";
    let mut h = Host::new(&d, paths(), keep());
    h.guard_dirs(&listed);
    h.start(&mut c, true, true).unwrap();
    // mv ld x; mkdir -p ld/sub; touch ld/sub/new ld/tmp; rm ld/tmp
    d.build_entry(&up("ld"), Kind::Dir, true);
    d.build_write(&up("ld/sub/new"), b"new");
    d.build_entry(&up("ld/tmp"), Kind::Whiteout, false);
    let r = h.copy_back(&mut c, &|rel| tree_base(&first, rel)).unwrap();
    assert_eq!(r.dirs_kept, [b"ld".to_vec()], "{r:?}");
    let have: Vec<_> = c.files.keys().map(|k| String::from_utf8_lossy(k)).collect();
    assert_eq!(have, ["ld/sub/l", "ld/sub/new", "ld/tmp"]);
}

/// `echo new > p`, or `ln -s new p`.
fn build_new(d: &FakeDisk, kind: Kind, p: &str) {
    match kind {
        Kind::File => d.build_write(&up(p), b"new"),
        _ => d.build_link(&up(p), b"new"),
    }
}

/// A file or symlink the build put where it renamed a directory goes beside it, as does one put
/// in place of a directory that a renamed one held; one it listed and removed is replaced.
#[test]
fn a_file_over_a_renamed_directory_goes_beside_it() {
    for kind in [Kind::File, Kind::Symlink] {
        let d = FakeDisk::default();
        let mut c = dirs_client(&d);
        c.edit("keepme/sub/s", b"s");
        let first = c.files.clone();
        let listed = |rel: &[u8]| rel == b"gone" || rel == b"keepme/sub";
        let mut h = Host::new(&d, paths(), keep());
        h.guard_dirs(&listed);
        h.start(&mut c, true, true).unwrap();
        // mv ld x; echo new > ld
        build_new(&d, kind, "ld");
        // mv keepme y; mkdir keepme; echo new > keepme/sub
        d.build_entry(&up("keepme"), Kind::Dir, true);
        build_new(&d, kind, "keepme/sub");
        // rm -r gone; echo new > gone
        build_new(&d, kind, "gone");
        let r = h.copy_back(&mut c, &|rel| tree_base(&first, rel)).unwrap();
        assert_eq!(c.get("ld/sub/l"), Some(&b"l"[..]), "{kind:?}: {r:?}");
        assert_eq!(c.get("keepme/sub/s"), Some(&b"s"[..]), "{kind:?}: {r:?}");
        for p in ["ld", "keepme/sub"] {
            assert_eq!(set_aside(&c, p), [(String::new(), &b"new"[..])], "{kind:?}");
        }
        assert_eq!(c.get("gone"), Some(&b"new"[..]), "{kind:?}");
        assert_eq!(c.get("gone/g"), None, "{kind:?}");
        assert_eq!(r.stayed, [b"keepme/sub".to_vec(), b"ld".to_vec()]);
        assert!(r.conflicts.is_empty(), "{kind:?}: {r:?}");
        let said = "ld: the build put something else here";
        assert!(r.lines().iter().any(|l| l.contains(said)), "{kind:?}");
        c.bye();
        h.confirm().unwrap();
        assert!(!d.exists(&up("ld")), "{kind:?}: no longer hides it");
    }
}

/// The same after an interrupt.
#[test]
fn a_reconciled_file_over_a_renamed_directory_goes_beside_it() {
    for kind in [Kind::File, Kind::Symlink] {
        let d = FakeDisk::default();
        let mut c = dirs_client(&d);
        interrupted(&d, &mut c, |d| build_new(d, kind, "ld"));
        let none = |_: &[u8]| false;
        let mut h = Host::new(&d, paths(), keep());
        h.guard_dirs(&none);
        let r = h.start(&mut c, true, true).unwrap().reconciled;
        assert_eq!(c.get("ld/sub/l"), Some(&b"l"[..]), "{kind:?}: {r:?}");
        assert_eq!(set_aside(&c, "ld"), [(String::new(), &b"new"[..])]);
        assert_eq!(r.stayed, [b"ld".to_vec()], "{kind:?}");
        assert!(r.conflicts.is_empty(), "{kind:?}: {r:?}");
    }
}

/// Below a renamed directory the build made again, a client file stays where the build put
/// something else; its version, a whole directory too, goes beside it.
#[test]
fn files_in_a_renamed_directory_stay() {
    let d = FakeDisk::default();
    let old: &[(&str, &[u8])] = &[
        ("ld/f", b"mine"),
        ("ld/g", b"mine"),
        ("ld/s", b"mine"),
        ("other/f", b"old"),
    ];
    let mut c = FakeClient::with(&d, old);
    c.edit("ld/same", b"same");
    let first = c.files.clone();
    let none = |_: &[u8]| false;
    let mut h = Host::new(&d, paths(), keep());
    h.guard_dirs(&none);
    h.start(&mut c, true, true).unwrap();
    // mv ld x; mkdir ld; echo new > ld/f; mkdir -p ld/g/t; echo x > ld/g/t/x; ln -s new ld/s
    d.build_entry(&up("ld"), Kind::Dir, true);
    d.build_write(&up("ld/f"), b"new");
    d.build_write(&up("ld/g/t/x"), b"x");
    d.build_link(&up("ld/s"), b"new");
    d.build_write(&up("ld/new"), b"new");
    // A directory that was not renamed takes the build's file.
    d.build_write(&up("other/f"), b"new");
    let r = h.copy_back(&mut c, &|rel| tree_base(&first, rel)).unwrap();
    for f in ["ld/f", "ld/g", "ld/s"] {
        assert_eq!(c.get(f), Some(&b"mine"[..]), "{f}: {r:?}");
    }
    assert_eq!(set_aside(&c, "ld/f"), [(String::new(), &b"new"[..])]);
    assert_eq!(set_aside(&c, "ld/g"), [("/t/x".into(), &b"x"[..])]);
    assert_eq!(set_aside(&c, "ld/s"), [(String::new(), &b"new"[..])]);
    assert_eq!(c.get("ld/new"), Some(&b"new"[..]));
    assert_eq!(c.get("ld/same"), Some(&b"same"[..]));
    assert_eq!(c.get("other/f"), Some(&b"new"[..]));
    assert_eq!(r.dirs_kept, [b"ld".to_vec()]);
    let stayed = [&b"ld/g"[..], b"ld/f", b"ld/s"].map(<[u8]>::to_vec);
    assert_eq!(r.stayed, stayed, "{r:?}");
    assert!(r.conflicts.is_empty() && r.failed.is_empty(), "{r:?}");
    c.bye();
    h.confirm().unwrap();
    assert!(!d.exists(&up("ld")), "nothing left in the upper layer");
}

/// A reconcile has no listings of the dead session: every such directory stays.
#[test]
fn a_reconcile_keeps_directories_under_unionfs() {
    let d = FakeDisk::default();
    let mut c = dirs_client(&d);
    let none = |_: &[u8]| false;
    let mut h = Host::new(&d, paths(), keep());
    h.guard_dirs(&none);
    h.start(&mut c, true, true).unwrap();
    renames_and_removals(&d);
    drop(h);
    let listed_now = std::sync::atomic::AtomicBool::new(false);
    let listed = |_: &[u8]| listed_now.load(Relaxed);
    let mut h = Host::new(&d, paths(), keep());
    h.guard_dirs(&listed);
    let st = h.start(&mut c, true, true).unwrap();
    assert_eq!(st.reconciled.dirs_kept, [b"gone".to_vec(), b"ld".to_vec()]);
    for f in ["ld/sub/l", "keepme/f", "gone/g", "fresh/h"] {
        assert!(c.get(f).is_some(), "{f}");
    }
    // The build lists such a directory and removes it now.
    listed_now.store(true, Relaxed);
    d.build_entry(&up("gone"), Kind::Whiteout, false);
    let r = h.copy_back(&mut c, &dir_base).unwrap();
    assert!(r.conflicts.is_empty(), "{r:?}");
    assert_eq!(c.get("gone/g"), None);
}

/// overlayfs refuses the rename: without the guard every whiteout over a directory removes it.
#[test]
fn without_the_guard_removed_directories_go() {
    let d = FakeDisk::default();
    let mut c = dirs_client(&d);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    renames_and_removals(&d);
    let r = h.copy_back(&mut c, &dir_base).unwrap();
    assert!(r.dirs_kept.is_empty());
    for f in ["ld/sub/l", "keepme/f", "gone/g", "fresh/h"] {
        assert!(c.get(f).is_none(), "{f}");
    }
}

/// The base of `rel`, a directory where files are below it.
fn tree_base(files: &BTreeMap<Vec<u8>, File>, rel: &[u8]) -> Base {
    let prefix = [rel, b"/"].concat();
    match base_in(files, rel) {
        Base::Absent if files.keys().any(|k| k.starts_with(&prefix)) => dir_base(rel),
        base => base,
    }
}

/// What is below `dir` in `files`, directories too, as [`Host::bases_below`] wants it.
fn known_in(files: &BTreeMap<Vec<u8>, File>, dir: &[u8]) -> Vec<(Vec<u8>, Base)> {
    let paths = files.keys().flat_map(|k| prefixes(k));
    let mut out: Vec<_> = paths
        .filter(|p| is_below(p, dir))
        .map(|p| (p.to_vec(), tree_base(files, p)))
        .collect();
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

/// A session of the mode interrupted after `build`, with the client's versions as it saw them.
fn interrupted(d: &FakeDisk, c: &mut FakeClient, build: impl FnOnce(&FakeDisk)) {
    let first = c.files.clone();
    let below = |rel: &[u8]| known_in(&first, rel);
    let mut h = Host::new(d, paths(), keep());
    h.bases_below(&below);
    h.start(c, true, true).unwrap();
    build(d);
    h.note_bases(&|rel| tree_base(&first, rel)).unwrap();
    drop(h);
    d.restart();
}

/// The build's versions set aside beside `rel` and below them, by the path after the id.
fn set_aside<'a>(c: &'a FakeClient, rel: &str) -> Vec<(String, &'a [u8])> {
    let prefix = format!("{rel}.acola-build-");
    (c.files.iter())
        .filter_map(|(k, f)| {
            let rest = std::str::from_utf8(k).unwrap().strip_prefix(&prefix)?;
            Some((rest[12..].to_string(), &f.data[..]))
        })
        .collect()
}

/// A build replaced a file, or a directory's entry, with a directory: it comes back over the
/// file the build saw; a file or symlink the user put there since stays, the directory beside it.
#[test]
fn a_directory_over_a_local_change_is_set_aside() {
    for (was_dir, edit) in [
        (false, None),
        (false, Some(K::File)),
        (true, Some(K::Symlink)),
    ] {
        let case = format!("was_dir={was_dir} edit={edit:?}");
        let d = FakeDisk::default();
        let old: &[(&str, &[u8])] = if was_dir {
            &[("gen/old", b"old")]
        } else {
            &[("gen", b"old")]
        };
        let mut c = FakeClient::with(&d, old);
        interrupted(&d, &mut c, |d| {
            d.build_entry(&up("gen"), Kind::Dir, !was_dir);
            d.build_write(&up("gen/sub/x"), b"x");
        });
        match edit {
            Some(K::File) => c.edit("gen", b"the user's edit"),
            Some(_) => {
                c.remove_tree(b"gen");
                c.files.insert(b"gen".to_vec(), link(b"elsewhere", 999_999));
            }
            None => {}
        }
        let mine = c.get("gen").map(<[u8]>::to_vec);
        let mut h = Host::new(&d, paths(), keep());
        let st = h.start(&mut c, true, true).unwrap();
        let r = &st.reconciled;
        assert!(r.failed.is_empty(), "{case}: {r:?}");
        if edit.is_none() {
            assert!(r.conflicts.is_empty(), "{case}: {r:?}");
            assert_eq!(c.get("gen"), None, "{case}");
            assert_eq!(c.get("gen/sub/x"), Some(&b"x"[..]), "{case}");
        } else {
            assert_eq!(c.get("gen"), mine.as_deref(), "{case}");
            assert_eq!(r.conflicts, [b"gen".to_vec()], "{case}");
            assert_eq!(
                set_aside(&c, "gen"),
                [("/sub/x".into(), &b"x"[..])],
                "{case}"
            );
            assert!(!d.exists(&up("gen")), "{case}: no longer hides the edit");
        }
        c.bye();
        h.confirm().unwrap();
        assert_eq!(
            d.names(Path::new(&format!("{WORK}/upper"))).unwrap(),
            [b"target".to_vec()],
            "{case}"
        );
    }
}

/// A build removed a directory, or put a file in its place: a file the user edited, made or
/// replaced below it since keeps it.
#[test]
fn a_removed_directory_with_a_local_change_stays() {
    for kind in [Kind::Whiteout, Kind::File] {
        for edit in ["", "d/sub/f", "d/sub/new", "d/g"] {
            let case = format!("{kind:?} edit={edit:?}");
            let d = FakeDisk::default();
            let mut c = FakeClient::with(&d, &[("d/sub/f", b"f"), ("d/g", b"g")]);
            interrupted(&d, &mut c, |d| match kind {
                Kind::File => d.build_write(&up("d"), b"file"),
                _ => d.build_entry(&up("d"), kind, false),
            });
            if !edit.is_empty() {
                c.edit(edit, b"the user's edit");
            }
            let mut h = Host::new(&d, paths(), keep());
            let st = h.start(&mut c, true, true).unwrap();
            let r = &st.reconciled;
            if edit.is_empty() {
                assert!(r.conflicts.is_empty(), "{case}: {r:?}");
                assert_eq!(c.get("d/sub/f"), None, "{case}");
                assert_eq!(c.get("d").is_some(), kind == Kind::File, "{case}");
                continue;
            }
            assert_eq!(c.get(edit), Some(&b"the user's edit"[..]), "{case}");
            assert_eq!(r.conflicts, [b"d".to_vec()], "{case}");
            assert!(!d.exists(&up("d")), "{case}: no longer hides the edit");
            assert_eq!(set_aside(&c, "d").len(), (kind == Kind::File) as usize);
        }
    }
}

/// A removed directory whose removal the client applied in part or not at all, with the agent
/// killed after the start that sent it: the next start removes the rest, or keeps an edit.
#[test]
fn a_removed_directory_goes_after_two_interruptions() {
    for (part, edit) in [(false, false), (true, false), (false, true), (true, true)] {
        let case = format!("part={part} edit={edit}");
        let d = FakeDisk::default();
        let mut c = FakeClient::with(&d, &[("d/sub/f", b"f"), ("d/sub/e", b"e"), ("d/g", b"g")]);
        interrupted(&d, &mut c, |d| {
            d.build_entry(&up("d"), Kind::Whiteout, false)
        });
        let before = c.files.clone();
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        assert!(c.files.is_empty(), "{case}");
        drop(h);
        c.files = before;
        if part {
            c.remove_tree(b"d/sub/e");
        }
        if edit {
            c.edit("d/sub/f", b"the user's edit");
        }
        let mut h = Host::new(&d, paths(), keep());
        let st = h.start(&mut c, true, true).unwrap();
        assert_eq!(st.reconciled.conflicts.len(), edit as usize, "{case}");
        assert_eq!(c.get("d/sub/f").is_some(), edit, "{case}");
        assert_eq!(c.files.is_empty(), !edit, "{case}");
    }
}

/// The name of a version set aside fits in the 255 bytes a file system allows, cut at a
/// character.
#[test]
fn a_long_name_set_aside_is_cut() {
    let id = |aside: &[u8], kept: &[u8]| {
        let rest = aside.strip_prefix(kept).unwrap();
        assert!(rest.starts_with(b".acola-build-") && rest.len() == 25);
    };
    id(&aside_name(b"d/f"), b"d/f");
    let long = [b"d/", &[b'n'; 255][..]].concat();
    id(&aside_name(&long), &long[..2 + 230]);
    let fits = [b'n'; 230];
    id(&aside_name(&fits), &fits);
    let two_bytes = format!("d/n{}", "\u{e9}".repeat(127));
    id(
        &aside_name(two_bytes.as_bytes()),
        &two_bytes.as_bytes()[..2 + 229],
    );
}

/// A build puts a directory where its session's start sent a file, and is interrupted too:
/// neither version of the file is a local change.
#[test]
fn a_directory_over_a_reconciled_file_is_no_conflict() {
    for applied in [true, false] {
        let d = FakeDisk::default();
        let mut c = FakeClient::with(&d, &[("gen", b"old")]);
        interrupted(&d, &mut c, |d| d.build_write(&up("gen"), b"new"));
        let before = c.files.clone();
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        d.remove(Path::new(&up("gen"))).unwrap();
        d.build_entry(&up("gen"), Kind::Dir, true);
        d.build_write(&up("gen/x"), b"x");
        h.note_bases(&|rel| base_in(&before, rel)).unwrap();
        drop(h);
        if !applied {
            c.files = before;
        }
        let mut h = Host::new(&d, paths(), keep());
        let r = h.start(&mut c, true, true).unwrap().reconciled;
        assert!(r.conflicts.is_empty(), "applied={applied}: {r:?}");
        assert_eq!(c.get("gen/x"), Some(&b"x"[..]), "applied={applied}");
    }
}

/// The agent dies at every step of a start that keeps an edit under a build's directory: the
/// edit stays, and the directory comes back beside it once.
#[test]
fn a_crash_while_a_directory_is_set_aside_keeps_the_edit() {
    for crash_at in 1.. {
        let d = FakeDisk::default();
        let mut c = FakeClient::with(&d, &[("gen", b"old")]);
        interrupted(&d, &mut c, |d| {
            d.build_entry(&up("gen"), Kind::Dir, true);
            d.build_write(&up("gen/sub/x"), b"x");
        });
        c.edit("gen", b"the user's edit");
        let at = d.st().ops + crash_at;
        d.st().crash_at = Some(at);
        let done = Host::new(&d, paths(), keep())
            .start(&mut c, true, true)
            .is_ok();
        d.restart();
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        let case = format!("crash_at={crash_at}");
        assert_eq!(c.get("gen"), Some(&b"the user's edit"[..]), "{case}");
        assert_eq!(
            set_aside(&c, "gen"),
            [("/sub/x".into(), &b"x"[..])],
            "{case}"
        );
        if done {
            assert!(crash_at > 5, "too few crash points: {crash_at}");
            return;
        }
    }
}

/// A file or symlink where an output directory's parent goes stays: the build did not make the
/// directory.
#[test]
fn a_parent_of_an_output_directory_replaces_nothing() {
    let d = FakeDisk::default();
    let keep = || Keep::new(&[b"build/out".to_vec()], &[]).unwrap();
    let mut c = FakeClient::with(&d, &[]);
    c.files.insert(b"build".to_vec(), link(b"elsewhere", 1));
    let first = c.files.clone();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("build/out/app"), b"elf");
    let r = h.copy_back(&mut c, &|rel| base_in(&first, rel)).unwrap();
    assert_eq!(r.failed.len(), 1, "{r:?}");
    assert_eq!(c.files, first);
    assert!(d.exists(&up("build/out/app")));
}

/// Below a directory the build made again, its directories hold only what the build put there:
/// the overlay marks the top one alone.
#[test]
fn a_directory_made_again_empties_those_below_it() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(
        &d,
        &[
            ("gen/sub/x", b"x"),
            ("gen/sub/deep/z", b"z"),
            ("gen/y", b"y"),
        ],
    );
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_entry(&up("gen"), Kind::Dir, true);
    d.build_write(&up("gen/sub/deep/new"), b"new");
    let first = c.files.clone();
    let r = h.copy_back(&mut c, &|rel| tree_base(&first, rel)).unwrap();
    assert!(r.conflicts.is_empty() && r.failed.is_empty(), "{r:?}");
    let have: Vec<_> = c.files.keys().map(|k| String::from_utf8_lossy(k)).collect();
    assert_eq!(have, ["gen/sub/deep/new"]);
    c.bye();
    h.confirm().unwrap();
    assert!(!d.exists(&up("gen")));
}

/// Entries leave a directory the build made read-only, and one nobody may read comes back too.
#[cfg(unix)]
#[test]
fn results_leave_a_read_only_directory() {
    use std::os::unix::fs::PermissionsExt;
    let t = tempfile::tempdir().unwrap();
    let paths = || Paths {
        work: t.path().to_path_buf(),
    };
    let mut c = FakeClient::default();
    let mut h = Host::new(&RealDisk, paths(), Keep::none());
    h.start(&mut c, true, true).unwrap();
    let ro = paths().upper().join("ro");
    std::fs::create_dir_all(ro.join("sub")).unwrap();
    std::fs::write(ro.join("sub/f"), b"f").unwrap();
    std::fs::write(ro.join("g"), b"g").unwrap();
    let shut = paths().upper().join("shut");
    std::fs::create_dir(&shut).unwrap();
    for (dir, mode) in [(ro.join("sub"), 0o555), (ro, 0o555), (shut, 0)] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    let r = h.copy_back(&mut c, &|_| Base::Absent).unwrap();
    assert!(r.failed.is_empty(), "{r:?}");
    let done = h.confirm();
    let left = RealDisk.names(&paths().upper()).unwrap();
    // The temporary directory's own removal needs it.
    RealDisk.remove_all(&paths().upper()).unwrap();
    done.unwrap();
    assert!(left.is_empty(), "{left:?}");
}

/// `RealDisk` on a unionfs upper layer (freebsd-overlay G2, task 1.1): needs `unionfs` loaded,
/// `vfs.usermount=1`, and a temporary directory on UFS or tmpfs.
#[cfg(target_os = "freebsd")]
#[test]
fn the_real_disk_reads_a_unionfs_upper_layer() {
    use std::process::Command;
    let t = std::env::temp_dir().join(format!("acola-unionfs-{}", std::process::id()));
    let (lower, upper) = (t.join("lower"), t.join("upper"));
    for d in ["lower/d/sub", "lower/keep", "upper/out"] {
        std::fs::create_dir_all(t.join(d)).unwrap();
    }
    for f in ["lower/a", "lower/d/f", "lower/d/sub/g", "lower/keep/k"] {
        std::fs::write(t.join(f), f).unwrap();
    }
    let disk = RealDisk;
    disk.set_opaque(&upper.join("out"), true).unwrap();
    let run = |cmd: &mut Command| {
        let st = cmd.status().unwrap();
        assert!(st.success(), "{cmd:?}: {st}");
    };
    let mount = || {
        run(Command::new("mount")
            .args(["-t", "unionfs"])
            .args([&upper, &lower]))
    };
    // Forced where it is busy for a moment, as the agent does.
    let umount = || {
        let plain = Command::new("umount").arg(&lower).status().unwrap();
        if !plain.success() {
            run(Command::new("umount").arg("-f").arg(&lower));
        }
    };
    mount();
    let removed = (|| {
        std::fs::remove_file(lower.join("a"))?;
        std::fs::remove_dir_all(lower.join("d"))?;
        std::fs::write(lower.join("out/tmp"), b"t")?;
        std::fs::remove_file(lower.join("out/tmp"))?;
        std::fs::remove_dir_all(lower.join("keep"))?;
        std::fs::create_dir(lower.join("keep"))
    })();
    umount();
    removed.unwrap();

    let mut names = disk.names(&upper).unwrap();
    names.sort();
    assert_eq!(names, [&b"a"[..], b"d", b"keep", b"out"]);
    let kind = |rel: &str| disk.meta(&upper.join(rel)).unwrap().map(|m| m.kind);
    assert_eq!(kind("a"), Some(Kind::Whiteout));
    assert_eq!(kind("d"), Some(Kind::Whiteout));
    assert_eq!(
        kind("out/tmp"),
        Some(Kind::Whiteout),
        "left in an opaque directory"
    );
    assert_eq!(kind("nothing"), None);
    let mut listed = disk.list(&upper).unwrap();
    listed.sort();
    let whiteouts: Vec<_> = listed.iter().map(|e| e.whiteout).collect();
    assert_eq!(
        whiteouts,
        [true, true, false, false],
        "the listing names the whiteouts"
    );
    let keep = disk.meta(&upper.join("keep")).unwrap().unwrap();
    assert!(
        keep.kind == Kind::Dir && keep.opaque,
        "made again over a removed directory"
    );
    disk.set_opaque(&upper.join("keep"), false).unwrap();
    assert!(!disk.meta(&upper.join("keep")).unwrap().unwrap().opaque);

    disk.clear_whiteouts(&upper.join("out")).unwrap();
    assert!(disk.names(&upper.join("out")).unwrap().is_empty());
    disk.remove(&upper.join("a")).unwrap();
    assert_eq!(kind("a"), None);
    disk.remove(&upper.join("a")).unwrap();
    // A directory with a whiteout: a plain removal fails on it.
    std::fs::create_dir(upper.join("out/x")).unwrap();
    mount();
    let r = std::fs::remove_dir(lower.join("out/x"));
    umount();
    r.unwrap();
    assert!(std::fs::remove_dir(upper.join("out")).is_err());
    disk.remove_all(&t).unwrap();
    assert!(!t.exists());
}

/// Streams `rels` as a build with the client's tree `before` does.
fn stream(
    h: &mut Host<FakeDisk>,
    c: &mut FakeClient,
    before: &BTreeMap<Vec<u8>, File>,
    rels: &[&str],
) -> Vec<Offer> {
    let rels: Vec<Vec<u8>> = rels.iter().map(|r| r.as_bytes().to_vec()).collect();
    h.stream(
        c,
        &rels,
        &|rel| tree_base(before, rel),
        &|_| false,
        u64::MAX,
        &|| false,
    )
    .unwrap()
}

fn end_build(
    h: &mut Host<FakeDisk>,
    c: &mut FakeClient,
    before: &BTreeMap<Vec<u8>, File>,
) -> Report {
    h.copy_back(c, &|rel| tree_base(before, rel)).unwrap()
}

/// A streamed result is not sent twice, counts as sent, and leaves the upper layer once
/// confirmed.
#[test]
fn a_streamed_result_goes_once() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("lib", b"old")]);
    let before = c.files.clone();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("lib"), b"new lib");
    d.build_write(&up("new/dir/f"), b"f");
    let o = stream(&mut h, &mut c, &before, &["lib", "new/dir/f"]);
    assert_eq!(o, [Offer::Sent; 2]);
    assert_eq!(c.get("lib"), Some(&b"new lib"[..]));
    assert_eq!(c.get("new/dir/f"), Some(&b"f"[..]));

    let puts = c.puts;
    let r = end_build(&mut h, &mut c, &before);
    assert_eq!((c.puts, r.sent), (puts, 2), "{r:?}");
    assert!(r.conflicts.is_empty() && r.failed.is_empty(), "{r:?}");
    h.confirm().unwrap();
    assert!(!d.exists(&up("lib")) && !d.exists(&up("new")));
    assert_eq!(c.get("new/dir/f"), Some(&b"f"[..]));
}

/// A later build of the interrupted session's tree finds what it streamed: no conflict, and
/// nothing twice.
#[test]
fn an_interrupted_build_streamed_a_part() {
    for client_power in [false, true] {
        let d = FakeDisk::default();
        let mut c = FakeClient::with(&d, &[("a", b"old a"), ("b", b"old b")]);
        let before = c.files.clone();
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        d.build_write(&up("a"), b"new a");
        d.build_write(&up("b"), b"b, first");
        stream(&mut h, &mut c, &before, &["a", "b"]);
        // Written again, and not streamed: the next start sends it.
        d.build_write(&up("b"), b"b, second");
        drop(h);
        if client_power {
            c.power_loss();
        }
        let mut h = Host::new(&d, paths(), keep());
        let st = h.start(&mut c, true, true).unwrap();
        assert!(st.reconciled.conflicts.is_empty(), "{:?}", st.reconciled);
        assert_eq!(c.get("a"), Some(&b"new a"[..]));
        assert_eq!(c.get("b"), Some(&b"b, second"[..]));
        c.bye();
        h.confirm().unwrap();
        assert!(!d.exists(&up("a")) && !d.exists(&up("b")));
    }
}

/// The build removes what was streamed: a file it made leaves no trace in the upper layer, and
/// goes on the client all the same, as do the directories made for it.
#[test]
fn a_streamed_file_the_build_removed_goes() {
    for interrupted in [false, true] {
        let d = FakeDisk::default();
        let mut c = FakeClient::with(&d, &[("src/a.c", b"a")]);
        let before = c.files.clone();
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        for f in ["src/tmp", "t/u/tmp", "t2/tmp", "t2/edited", "edited"] {
            d.build_write(&up(f), b"temporary");
        }
        let o = stream(
            &mut h,
            &mut c,
            &before,
            &["src/tmp", "t/u/tmp", "t2/tmp", "t2/edited", "edited"],
        );
        assert_eq!(o, [Offer::Sent; 5]);
        for f in ["src/tmp", "t", "t2", "edited"] {
            d.build_remove(&up(f));
        }
        c.edit("t2/edited", b"mine");
        c.edit("edited", b"mine too");
        let r = if interrupted {
            drop(h);
            h = Host::new(&d, paths(), keep());
            h.start(&mut c, true, true).unwrap().reconciled
        } else {
            end_build(&mut h, &mut c, &before)
        };
        assert_eq!(r.conflicts.len(), 2, "{r:?}");
        let left: Vec<&[u8]> = c.files.keys().map(|k| &k[..]).collect();
        assert_eq!(left, [&b"edited"[..], b"src/a.c", b"t2/edited"]);
        assert!(!c.dirs.contains(&b"t"[..]) && !c.dirs.contains(&b"t/u"[..]));
        c.bye();
        h.confirm().unwrap();
        // The next start does not take them for the build's again.
        c.edit("src/tmp", b"temporary");
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        assert_eq!(c.get("src/tmp"), Some(&b"temporary"[..]));
    }
}

/// unionfs leaves a whiteout for everything removed, also for what only the upper layer had,
/// and the build never listed the client's directories streaming made.
#[test]
fn a_streamed_file_removed_through_unionfs_goes() {
    for interrupted in [false, true] {
        let d = FakeDisk::default();
        let mut c = FakeClient::with(&d, &[("src/a.c", b"a")]);
        let before = c.files.clone();
        let listed = |_: &[u8]| false;
        let host = || {
            let mut h = Host::new(&d, paths(), keep());
            h.guard_dirs(&listed);
            h
        };
        let mut h = host();
        h.start(&mut c, true, true).unwrap();
        let files = ["src/tmp", "t/u/tmp", "t2/tmp", "t2/edited", "t3/x", "t4/x"];
        for f in files {
            d.build_write(&up(f), b"temporary");
        }
        assert_eq!(stream(&mut h, &mut c, &before, &files), [Offer::Sent; 6]);
        for f in ["src/tmp", "t", "t2", "t3", "t4"] {
            d.build_remove(&up(f));
            d.build_entry(&up(f), Kind::Whiteout, false);
        }
        // Made again: a file, and a directory.
        d.build_write(&up("t3"), b"file");
        d.build_entry(&up("t4"), Kind::Dir, true);
        d.build_write(&up("t4/y"), b"y");
        c.edit("t2/edited", b"mine");
        c.edit("t4/notes", b"mine");
        let r = if interrupted {
            drop(h);
            h = host();
            h.start(&mut c, true, true).unwrap().reconciled
        } else {
            end_build(&mut h, &mut c, &before)
        };
        assert_eq!(r.conflicts, [b"t2/edited".to_vec()], "{r:?}");
        assert!(r.dirs_kept.is_empty() && r.failed.is_empty(), "{r:?}");
        let left: Vec<_> = c.files.keys().map(|k| String::from_utf8_lossy(k)).collect();
        assert_eq!(left, ["src/a.c", "t2/edited", "t3", "t4/notes", "t4/y"]);
        assert!(!c.dirs.contains(&b"t"[..]) && !c.dirs.contains(&b"t/u"[..]));
        c.bye();
        h.confirm().unwrap();
        for f in ["src/tmp", "t", "t2", "t3", "t4"] {
            assert!(!d.exists(&up(f)), "{f}");
        }
    }
}

/// Where unionfs renamed the client's directory and the build made it again, streaming leaves
/// what the client has there, and adds only new files.
#[test]
fn streaming_replaces_nothing_in_a_renamed_directory() {
    for listed_it in [false, true] {
        let d = FakeDisk::default();
        let mut c = FakeClient::with(&d, &[("ld/f", b"f"), ("ok/f", b"f")]);
        let before = c.files.clone();
        let listed = |_: &[u8]| listed_it;
        let mut h = Host::new(&d, paths(), keep());
        h.guard_dirs(&listed);
        h.start(&mut c, true, true).unwrap();
        // mv ld x; mkdir ld
        d.build_entry(&up("ld"), Kind::Dir, true);
        for f in ["ld/f", "ld/new", "ok/f"] {
            d.build_write(&up(f), b"built");
        }
        let o = stream(&mut h, &mut c, &before, &["ld/f", "ld/new", "ok/f"]);
        let f = if listed_it { Offer::Sent } else { Offer::Left };
        assert_eq!(o, [f, Offer::Sent, Offer::Sent]);
        d.build_write(&up("ld/new"), b"built again");
        let r = end_build(&mut h, &mut c, &before);
        let stays: &[Vec<u8>] = if listed_it { &[] } else { &[b"ld/f".to_vec()] };
        assert_eq!(r.stayed, stays, "{r:?}");
        let want: &[u8] = if listed_it { b"built" } else { b"f" };
        assert_eq!(c.get("ld/f"), Some(want));
        assert_eq!(c.get("ld/new"), Some(&b"built again"[..]));
        assert_eq!(c.get("ok/f"), Some(&b"built"[..]));
    }
}

/// A build that sets every mtime to one value: only the ctime tells the second version.
#[test]
fn a_rewrite_at_the_same_size_and_mtime_goes_again() {
    for interrupted in [false, true] {
        let d = FakeDisk::default();
        let mut c = FakeClient::with(&d, &[]);
        let before = c.files.clone();
        let mut h = Host::new(&d, paths(), keep());
        h.start(&mut c, true, true).unwrap();
        d.build_write(&up("f"), b"one");
        stream(&mut h, &mut c, &before, &["f"]);
        d.rewrite_same_mtime(&up("f"), b"two");
        let r = if interrupted {
            drop(h);
            h = Host::new(&d, paths(), keep());
            h.start(&mut c, true, true).unwrap().reconciled
        } else {
            end_build(&mut h, &mut c, &before)
        };
        assert!(r.conflicts.is_empty(), "{r:?}");
        assert_eq!(c.get("f"), Some(&b"two"[..]), "interrupted={interrupted}");
        c.bye();
        h.confirm().unwrap();
        assert!(!d.exists(&up("f")));
    }
}

/// What the client did not take stays its own; a later version of the build's goes beside it.
#[test]
fn a_refused_streamed_result_goes_beside_the_local_file() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("f", b"old")]);
    let before = c.files.clone();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("f"), b"first");
    stream(&mut h, &mut c, &before, &["f"]);
    c.edit("f", b"mine");
    c.answers.insert(b"f".to_vec(), None);
    d.build_write(&up("f"), b"second");
    assert_eq!(stream(&mut h, &mut c, &before, &["f"]), [Offer::Again]);
    c.answers.insert(b"f".to_vec(), Some(false));
    assert_eq!(stream(&mut h, &mut c, &before, &["f"]), [Offer::Left]);
    let r = end_build(&mut h, &mut c, &before);
    assert_eq!(r.conflicts, [b"f".to_vec()]);
    assert_eq!(c.get("f"), Some(&b"mine"[..]));
    let aside = set_aside(&c, "f");
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert_eq!(aside[0].1, b"second");
}

/// An edit after a file was streamed stays; the build's next version goes beside it.
#[test]
fn an_edit_after_streaming_is_kept() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("f", b"old"), ("g", b"old")]);
    let before = c.files.clone();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("f"), b"first");
    d.build_write(&up("g"), b"first");
    stream(&mut h, &mut c, &before, &["f", "g"]);
    c.edit("f", b"mine");
    c.edit("g", b"mine");
    d.build_write(&up("f"), b"second");
    assert_eq!(stream(&mut h, &mut c, &before, &["f"]), [Offer::Left]);
    let r = end_build(&mut h, &mut c, &before);
    assert_eq!(r.conflicts, [b"f".to_vec()]);
    assert_eq!(c.get("f"), Some(&b"mine"[..]));
    assert_eq!(c.get("g"), Some(&b"mine"[..]));
}

#[test]
fn what_streaming_leaves_to_the_end() {
    let d = FakeDisk::default();
    let olds: &[(&str, &[u8])] = &[
        ("read", b"r"),
        ("edited", b"e"),
        ("dir/x", b"x"),
        ("file", b"f"),
        ("same", b"same"),
    ];
    let mut c = FakeClient::with(&d, olds);
    let before = c.files.clone();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    for f in ["read", "edited", "dir", "file/below", "hard", "unknown"] {
        d.build_write(&up(f), b"built");
    }
    d.build_link(&up("link"), b"hard");
    d.build_write(&up("same"), b"same");
    {
        let mut s = d.st();
        let n = s.cur[Path::new(&up("hard"))].clone();
        s.cur.insert(up("hard2").into(), n);
        s.cur.get_mut(Path::new(&up("same"))).unwrap().mtime = before[&b"same"[..]].seen.mtime;
    }
    c.held.insert(b"read".to_vec());
    c.edit("edited", b"mine");
    let puts = c.puts;
    for f in [
        "read",
        "edited",
        "dir",
        "file/below",
        "hard",
        "hard2",
        "link",
        "same",
        "gone",
    ] {
        assert_eq!(stream(&mut h, &mut c, &before, &[f]), [Offer::Left], "{f}");
    }
    let unknown = [b"unknown".to_vec()];
    let o = h.stream(
        &mut c,
        &unknown,
        &|_| Base::Unknown,
        &|_| false,
        u64::MAX,
        &|| false,
    );
    assert_eq!(o.unwrap(), [Offer::Left]);
    assert_eq!(c.puts, puts);
    let r = end_build(&mut h, &mut c, &before);
    assert_eq!(r.conflicts, [b"edited".to_vec()], "{r:?}");
    for f in ["read", "dir", "file/below", "hard", "hard2"] {
        assert_eq!(c.get(f), Some(&b"built"[..]), "{f}");
    }
}

/// At most `room` bytes go at once, and always one file: the rest stays in the queue.
#[test]
fn streaming_stops_where_enough_is_on_its_way() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    let rels = [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
    for f in ["a", "b", "c"] {
        d.build_write(&up(f), b"12345");
    }
    use Offer::{Again, Sent};
    for (room, want) in [(0, [Again; 3]), (1, [Sent, Again, Again]), (6, [Sent; 3])] {
        // What went in an earlier round goes again.
        let o = h.stream(&mut c, &rels, &|_| Base::Absent, &|_| false, room, &|| {
            false
        });
        let sent = o.unwrap();
        assert_eq!(sent[..2], want[..2], "{room}");
    }
}

/// A directory of the client's that streaming wrote into, and the build then removed.
#[test]
fn a_directory_streamed_into_can_be_removed() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("dir/x", b"x")]);
    let before = c.files.clone();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("dir/new"), b"n");
    assert_eq!(stream(&mut h, &mut c, &before, &["dir/new"]), [Offer::Sent]);
    d.build_remove(&up("dir"));
    d.build_entry(&up("dir"), Kind::Whiteout, false);
    // Its mtime as the build saw it, which is not the client's now.
    let dir = Seen {
        kind: K::Dir,
        mtime: -5,
        ..seen(0, 0)
    };
    let r = h
        .copy_back(&mut c, &|rel| match rel {
            b"dir" => Base::Present(dir),
            rel => base_in(&before, rel),
        })
        .unwrap();
    assert!(r.conflicts.is_empty(), "{r:?}");
    assert!(c.files.is_empty(), "{:?}", c.files);
}

/// Crash injection with streaming: the agent dies at every step from the first streamed file to
/// the confirmation, or the client at a put. The next session leaves the last build's files,
/// without the one the build removed, and takes nothing for a conflict.
#[test]
fn crash_at_every_step_while_streaming() {
    for client_puts in [None, Some(0), Some(1), Some(3), Some(4)] {
        for client_power in [false, true] {
            let mut crash_at = 1;
            while stream_crash(crash_at, client_puts, client_power) {
                crash_at += 1;
            }
            assert!(crash_at > 8 || client_puts.is_some(), "{crash_at}");
        }
    }
}

/// One run; false when the agent did not reach `crash_at`.
fn stream_crash(crash_at: usize, client_puts: Option<usize>, client_power: bool) -> bool {
    let case = format!("{crash_at} {client_puts:?} {client_power}");
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("lock", b"old lock"), ("gone", b"g")]);
    let before = c.files.clone();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    let ops = d.st().ops;
    d.st().crash_at = Some(ops + crash_at);
    c.puts_left = client_puts;
    let base = |rel: &[u8]| base_in(&before, rel);
    let stream = |h: &mut Host<FakeDisk>, c: &mut FakeClient, rel: &str| {
        let _ = h.stream(
            c,
            &[rel.as_bytes().to_vec()],
            &base,
            &|_| false,
            u64::MAX,
            &|| false,
        );
    };
    d.build_write(&up("lock"), b"lock 1");
    stream(&mut h, &mut c, "lock");
    d.build_write(&up("out/tmp"), b"tmp");
    stream(&mut h, &mut c, "out/tmp");
    d.build_write(&up("lock"), b"lock 2");
    stream(&mut h, &mut c, "lock");
    d.build_remove(&up("out/tmp"));
    d.build_write(&up("out/bin"), b"bin");
    d.rewrite_same_mtime(&up("lock"), b"lock 3");
    d.build_entry(&up("gone"), Kind::Whiteout, false);
    let r = h.copy_back(&mut c, &base);
    if r.is_ok_and(|r| r.failed.is_empty()) {
        c.bye();
        let _ = h.confirm();
    }
    let crashed = d.st().dead;
    drop(h);
    d.restart();
    let journal = d.data(&paths().journal()).unwrap_or_default();
    let noted = Journal::parse(&journal).bases;
    if client_power {
        c.power_loss();
    }
    c.puts_left = None;
    let mut h = Host::new(&d, paths(), keep());
    let st = h.start(&mut c, true, true).unwrap();
    c.bye();
    h.confirm().unwrap();
    // Only what had no record yet can look changed.
    let conflicts = &st.reconciled.conflicts;
    assert!(
        conflicts.iter().all(|rel| !noted.contains_key(rel)),
        "{case}: {conflicts:?}"
    );
    let conflict = |rel: &[u8]| conflicts.iter().any(|c| c == rel);
    let lock: &[u8] = match conflict(b"lock") {
        true => b"old lock",
        false => b"lock 3",
    };
    assert_eq!(c.get("lock"), Some(lock), "{case}");
    assert_eq!(c.get("gone").is_some(), conflict(b"gone"), "{case}");
    assert_eq!(c.get("out/bin"), Some(&b"bin"[..]), "{case}");
    assert_eq!(c.get("out/tmp"), None, "{case}");
    assert!(!d.exists(&up("lock")) && !d.exists(&up("out")), "{case}");
    crashed
}

/// An agent without streaming reads the base and the version sent, and skips the rest.
#[test]
fn streamed_records_are_read_back() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("f", b"old")]);
    let before = c.files.clone();
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    for data in [&b"one"[..], b"two2"] {
        d.build_write(&up("f"), data);
        stream(&mut h, &mut c, &before, &["f"]);
    }
    let journal = d.data(&paths().journal()).unwrap();
    let b = Journal::parse(&journal).bases[&b"f"[..]];
    let m = d.meta(Path::new(&up("f"))).unwrap().unwrap();
    assert_eq!(b.base, base_in(&before, b"f"));
    assert_eq!(b.sent, Some(m.version(b"")));
    assert_eq!(b.streamed, Some(m.ctime));
    assert!(matches!(b.prev, Some(Base::Present(s)) if s.size == 3));
    for cut in 1..40 {
        // The record before the torn one holds.
        let j = Journal::parse(&journal[..journal.len() - cut]);
        assert_eq!(j.bases[&b"f"[..]].base, b.base, "{cut}");
    }
}
