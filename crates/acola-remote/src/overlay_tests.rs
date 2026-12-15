//! The overlay mode's host state against a fake disk that loses what was not synced, and a
//! fake client that applies whole files and loses what it had not confirmed (change
//! overlay-mode, task 5.1).

use std::collections::BTreeMap;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use acola_proto::Kind as K;

use crate::overlay::*;

#[derive(Debug, Clone, PartialEq)]
struct Node {
    kind: Kind,
    data: Vec<u8>,
    mode: u32,
    mtime: i64,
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
struct FakeDisk(Arc<Mutex<State>>);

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
            opaque: false,
            ino: s.next_ino,
        }
    }

    /// The build writes a file through the overlay: its name reaches the disk, its content
    /// only once synced, so a power loss leaves it empty.
    fn build_write(&self, p: &str, data: &[u8]) {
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
        self.st().cur.get(p).map(|n| n.data.clone())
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
            opaque: false,
            ino: 0,
        });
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
        let n = s
            .cur
            .remove(from)
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        s.cur.insert(to.into(), n);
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

    fn list(&self, dir: &Path) -> io::Result<Vec<Vec<u8>>> {
        let s = self.st();
        if s.dead {
            return Err(dead());
        }
        Ok(children(&s.cur, dir)
            .map(|k| k.file_name().unwrap().as_bytes().to_vec())
            .collect())
    }

    fn meta(&self, p: &Path) -> io::Result<Option<Meta>> {
        let s = self.st();
        Ok(s.cur.get(p).map(|n| Meta {
            kind: n.kind,
            mode: n.mode,
            size: n.data.len() as u64,
            mtime: n.mtime,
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
}

#[derive(Debug, Clone, PartialEq)]
struct File {
    seen: Seen,
    data: Vec<u8>,
}

/// The client's tree: files applied whole; `durable` is what it confirmed, which a power loss
/// keeps.
#[derive(Default)]
struct FakeClient {
    disk: FakeDisk,
    files: BTreeMap<Vec<u8>, File>,
    durable: BTreeMap<Vec<u8>, File>,
    /// Puts before the client dies.
    puts_left: Option<usize>,
}

impl FakeClient {
    fn with(disk: &FakeDisk, files: &[(&str, &[u8])]) -> FakeClient {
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

    fn get(&self, p: &str) -> Option<&[u8]> {
        self.files.get(p.as_bytes()).map(|f| &f.data[..])
    }

    fn edit(&mut self, p: &str, data: &[u8]) {
        let f = file(data, 999_999);
        self.files.insert(p.as_bytes().to_vec(), f.clone());
        self.durable.insert(p.as_bytes().to_vec(), f);
    }

    fn base(&self, p: &str) -> Base {
        match self.files.get(p.as_bytes()) {
            Some(f) => Base::Present(f.seen),
            None => Base::Absent,
        }
    }
}

fn file(data: &[u8], mtime: i64) -> File {
    File {
        seen: Seen {
            kind: K::File,
            size: data.len() as u64,
            mtime,
        },
        data: data.to_vec(),
    }
}

impl Client for FakeClient {
    fn stat(&mut self, rel: &[u8]) -> io::Result<Option<Seen>> {
        Ok(self.files.get(rel).map(|f| f.seen))
    }

    fn link_target(&mut self, rel: &[u8]) -> io::Result<Vec<u8>> {
        Ok(self.files[rel].data.clone())
    }

    fn put(&mut self, rel: &[u8], upper: &Path, meta: &Meta) -> io::Result<()> {
        if let Some(n) = &mut self.puts_left {
            if *n == 0 {
                return Err(io::Error::other("the client died (test)"));
            }
            *n -= 1;
        }
        match meta.kind {
            Kind::Whiteout => {
                self.files
                    .retain(|k, _| k != rel && !k.starts_with(&[rel, b"/"].concat()));
            }
            Kind::File | Kind::Symlink => {
                let data = self.disk.data(upper).expect("upper file");
                let kind = if meta.kind == Kind::File {
                    K::File
                } else {
                    K::Symlink
                };
                let f = File {
                    seen: Seen {
                        kind,
                        size: data.len() as u64,
                        mtime: meta.mtime,
                    },
                    data,
                };
                self.files.insert(rel.to_vec(), f);
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn link(&mut self, rel: &[u8], first: &[u8]) -> io::Result<()> {
        let f = self.files[first].clone();
        self.files.insert(rel.to_vec(), f);
        Ok(())
    }

    fn dir(&mut self, rel: &[u8], _mode: u32, only: Option<&[Vec<u8>]>) -> io::Result<()> {
        if let Some(only) = only {
            let prefix = [rel, b"/"].concat();
            self.files.retain(|k, _| {
                let Some(rest) = k.strip_prefix(&prefix[..]) else {
                    return true;
                };
                let first = rest.split(|&b| b == b'/').next().unwrap();
                only.iter().any(|o| o == first)
            });
        }
        Ok(())
    }
}

const WORK: &str = "/w";

fn paths() -> Paths {
    Paths { work: WORK.into() }
}

fn up(rel: &str) -> String {
    format!("{WORK}/upper/{rel}")
}

fn keep() -> Keep {
    Keep::new(&[b"target".to_vec()], &[b"**/*.o".to_vec()]).unwrap()
}

fn seen(size: u64, mtime: i64) -> Seen {
    Seen {
        kind: K::File,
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
        id: (1, 1),
        nlink: 1,
        opaque: false,
    }
}

#[test]
fn the_reconcile_table() {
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
    assert_eq!(full.bases[&b"b".to_vec()], Base::Absent);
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
        d.list(&paths().state())
            .unwrap()
            .iter()
            .all(|n| !n.starts_with(b"session-")),
        "the marker goes at a clean end"
    );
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
    c.put(b"applied", Path::new(&up("applied")), &meta).unwrap();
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
    let aside: Vec<_> = c
        .files
        .iter()
        .filter(|(k, _)| k.starts_with(b"edited.acola-build-"))
        .map(|(_, f)| f.data.clone())
        .collect();
    assert_eq!(aside, [b"edited by the build".to_vec()]);
    assert!(!d.exists(&up("edited")), "no longer hides the edit");
    c.bye();
    h.confirm().unwrap();
    assert_eq!(
        d.list(Path::new(&format!("{WORK}/upper"))).unwrap(),
        [b"target".to_vec()]
    );
}

/// A host power loss mid-build: the lost session's results are never sent, even the ones
/// whose content survived; host outputs stay.
#[test]
fn a_power_loss_drops_unsent_results() {
    let d = FakeDisk::default();
    let mut c = FakeClient::with(&d, &[("Cargo.lock", b"good lock")]);
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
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
    c.files.insert(
        b"cur".to_vec(),
        File {
            seen: Seen {
                kind: K::Symlink,
                size: 2,
                mtime: 1,
            },
            data: b"v1".to_vec(),
        },
    );
    let mut h = Host::new(&d, paths(), keep());
    h.start(&mut c, true, true).unwrap();
    d.build_write(&up("cur"), b"v2");
    d.st().cur.get_mut(Path::new(&up("cur"))).unwrap().kind = Kind::Symlink;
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
    let markers = d.list(&paths().state()).unwrap();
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
