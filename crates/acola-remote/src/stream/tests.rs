use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::*;
use crate::overlay_tests::{FakeClient, FakeDisk, keep, paths, up};
use crate::pull::tests::Fake;

/// A name, whether it is a directory, and its ctime.
type Entry = (Vec<u8>, bool, i64);

#[derive(Default)]
struct Dirs {
    /// By directory.
    entries: BTreeMap<Vec<u8>, Vec<Entry>>,
    watched: Vec<String>,
    events: Vec<Event>,
    /// Files the build has open for writing.
    open: Vec<Vec<u8>>,
    /// Files that do not settle yet.
    unsettled: Vec<Vec<u8>>,
    /// What each file settled takes of the room, and how many were asked for.
    size: u64,
    settled: usize,
    /// Watches left.
    limit: Option<usize>,
}

/// A watcher the test drives.
#[derive(Clone, Default)]
struct FakeWatcher(Rc<RefCell<Dirs>>);

impl FakeWatcher {
    fn entry(&self, dir: &str, name: &str, is_dir: bool, ctime: i64) {
        let mut d = self.0.borrow_mut();
        let entries = d.entries.entry(dir.into()).or_default();
        entries.push((name.into(), is_dir, ctime));
    }

    fn event(&self, e: Event) {
        self.0.borrow_mut().events.push(e);
    }

    fn closed(&self, rel: &str) {
        self.event(Event::File(rel.into()));
    }

    fn watched(&self) -> Vec<String> {
        let mut w = std::mem::take(&mut self.0.borrow_mut().watched);
        w.sort();
        w
    }
}

impl Watcher for FakeWatcher {
    fn watch(&mut self, dir: &[u8]) -> io::Result<()> {
        let mut d = self.0.borrow_mut();
        if let Some(n) = &mut d.limit {
            if *n == 0 {
                return Err(io::Error::from_raw_os_error(libc::ENOSPC));
            }
            *n -= 1;
        }
        d.watched.push(String::from_utf8(dir.to_vec()).unwrap());
        Ok(())
    }

    fn list(&mut self, dir: &[u8]) -> io::Result<Vec<(Vec<u8>, bool)>> {
        let d = self.0.borrow();
        let entries = d.entries.get(dir).into_iter().flatten();
        Ok(entries.map(|e| (e.0.clone(), e.1)).collect())
    }

    fn changed(&mut self, rel: &[u8]) -> io::Result<i64> {
        let (dir, name) = crate::fs::split_path(rel);
        let d = self.0.borrow();
        Ok(d.entries[dir].iter().find(|e| e.0 == name).unwrap().2)
    }

    fn at_rest(&mut self, rel: &[u8]) -> bool {
        !self.busy(rel)
    }

    fn events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.0.borrow_mut().events)
    }

    fn busy(&self, rel: &[u8]) -> bool {
        self.0.borrow().open.iter().any(|o| o == rel)
    }

    fn settle(&mut self, rel: &[u8], _: bool, _: &dyn Fn() -> bool) -> Result<u64, Offer> {
        let mut dirs = self.0.borrow_mut();
        dirs.settled += 1;
        match dirs.unsettled.iter().any(|o| o == rel) {
            true => Err(Offer::Again),
            false => Ok(dirs.size),
        }
    }
}

fn rules(toml: &str) -> PullRules {
    let c = acola_tools::Config::parse(toml).unwrap();
    PullRules::new(&["target".into()], &c.pull_files.pulls).unwrap()
}

fn scope(overlay: bool, toml: Option<&str>) -> Scope {
    Scope {
        keep: keep(),
        rules: toml.map(rules),
        overlay,
    }
}

impl<W> Queue<W> {
    fn waiting(&self) -> Vec<&str> {
        (self.files.keys())
            .map(|k| std::str::from_utf8(k).unwrap())
            .collect()
    }
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A build in the overlay mode against fakes, with its clock.
struct Build {
    disk: FakeDisk,
    client: FakeClient,
    before: FakeClient,
    watcher: FakeWatcher,
    start: Instant,
}

impl Build {
    fn new(files: &[(&str, &[u8])]) -> Build {
        let disk = FakeDisk::default();
        Build {
            client: FakeClient::with(&disk, files),
            before: FakeClient::with(&disk, files),
            disk,
            watcher: FakeWatcher::default(),
            start: Instant::now(),
        }
    }

    /// Runs `build`, which gets each step's function: it sends what is due so many milliseconds
    /// after the start. Then ends the build and returns how many files the end sent.
    fn run(mut self, build: impl FnOnce(&mut Build, &mut dyn FnMut(&mut Build, u64))) -> Build {
        let disk = self.disk.clone();
        let mut host = Host::new(&disk, paths(), keep());
        host.start(&mut self.client, true, true).unwrap();
        let mut pulls = pull::Streamed::default();
        let queue = Queue::new(
            self.watcher.clone(),
            scope(true, None),
            0,
            self.start,
            &|| false,
        );
        let mut s = Streamer {
            queue,
            host: &mut host,
            pulls: &mut pulls,
        };
        let mut last = 0;
        build(&mut self, &mut |b, at| {
            last = at;
            let before = &b.before;
            let bases = |rel: &[u8]| before.base(std::str::from_utf8(rel).unwrap());
            let (now, client) = (b.start + ms(at), &mut b.client);
            if s.poll(now, &|| false) {
                let pull = &mut Fake::default();
                s.send(now, client, pull, &bases, u64::MAX, &|| false)
                    .unwrap();
            }
        });
        s.finish(self.start + ms(last));
        let before = &self.before;
        let bases = |rel: &[u8]| before.base(std::str::from_utf8(rel).unwrap());
        let r = host.copy_back(&mut self.client, &bases).unwrap();
        assert!(r.conflicts.is_empty() && r.failed.is_empty(), "{r:?}");
        self
    }

    fn write(&self, rel: &str, data: &str) {
        self.disk.build_write(&up(rel), data.as_bytes());
        self.watcher.closed(rel);
    }

    fn here(&self, rel: &str) -> Option<&str> {
        self.client
            .get(rel)
            .map(|d| std::str::from_utf8(d).unwrap())
    }
}

#[test]
fn a_file_goes_a_while_after_its_last_close() {
    Build::new(&[]).run(|b, step| {
        b.write("out", "1");
        step(b, 0);
        step(b, 60);
        b.write("out", "12");
        step(b, 80);
        // 100 ms after the first close: the second put it off.
        step(b, 120);
        assert_eq!(b.here("out"), None);
        step(b, 180);
        assert_eq!(b.here("out"), Some("12"));
        // Written again later: sent again.
        b.write("out", "123");
        step(b, 200);
        assert_eq!(b.here("out"), Some("12"));
        step(b, 300);
        assert_eq!(b.here("out"), Some("123"));
    });
}

#[test]
fn a_file_changed_while_it_is_read_goes_later() {
    Build::new(&[]).run(|b, step| {
        b.client.changing.insert(b"out".to_vec());
        b.write("out", "1");
        step(b, 0);
        step(b, 100);
        assert_eq!(b.here("out"), None);
        step(b, 199);
        assert_eq!(b.here("out"), None);
        step(b, 200);
        assert_eq!(b.here("out"), Some("1"));
    });
    // Or at the end.
    let b = Build::new(&[]).run(|b, step| {
        b.client.changing.insert(b"out".to_vec());
        b.write("out", "1");
        step(b, 0);
        step(b, 100);
    });
    assert_eq!(b.here("out"), Some("1"));
}

/// A second version waits until the client has answered for the first.
#[test]
fn a_rewrite_waits_for_the_clients_answer() {
    Build::new(&[]).run(|b, step| {
        b.write("out", "1");
        step(b, 0);
        step(b, 100);
        b.client.answers.insert(b"out".to_vec(), None);
        b.write("out", "12");
        step(b, 110);
        step(b, 210);
        assert_eq!(b.here("out"), Some("1"));
        b.client.answers.clear();
        step(b, 310);
        assert_eq!(b.here("out"), Some("12"));
    });
}

/// Changes the watcher did not report, at the same size and mtime, come back at the end.
#[test]
fn lost_events_leave_everything_to_the_end() {
    let b = Build::new(&[("old", b"old")]).run(|b, step| {
        b.write("out", "one");
        step(b, 0);
        step(b, 100);
        assert_eq!(b.here("out"), Some("one"));
        b.disk.rewrite_same_mtime(&up("out"), b"two");
        b.disk.build_write(&up("old"), b"new");
        b.write("more", "m");
        b.watcher.event(Event::Lost);
        step(b, 150);
        b.write("more", "mm");
        step(b, 400);
        assert_eq!(b.here("more"), None);
    });
    assert_eq!(b.here("out"), Some("two"));
    assert_eq!(b.here("old"), Some("new"));
    assert_eq!(b.here("more"), Some("mm"));
}

/// What was closed less than the delay before the build's end.
#[test]
fn a_file_not_due_at_the_end_comes_back_then() {
    let b = Build::new(&[]).run(|b, step| {
        b.write("out", "one");
        step(b, 0);
        step(b, 100);
        b.disk.rewrite_same_mtime(&up("out"), b"two");
        b.watcher.closed("out");
        b.write("last", "l");
        step(b, 110);
    });
    assert_eq!(b.here("out"), Some("two"));
    assert_eq!(b.here("last"), Some("l"));
}

#[test]
fn a_temporary_file_streamed_goes_again() {
    let b = Build::new(&[]).run(|b, step| {
        b.write("tmp/x", "x");
        step(b, 0);
        step(b, 100);
        assert_eq!(b.here("tmp/x"), Some("x"));
        b.disk.build_remove(&up("tmp"));
    });
    assert_eq!(b.here("tmp/x"), None);
}

/// A symlink takes a directory's place before a file closed in it is due: what it points to is
/// not sent as that file.
#[test]
fn nothing_is_streamed_through_a_symlink_in_a_directorys_place() {
    let b = Build::new(&[("d/f", b"old")]).run(|b, step| {
        b.write("e/f", "other");
        b.write("d/f", "new");
        step(b, 0);
        b.disk.build_remove(&up("d"));
        b.disk.build_link(&up("d"), b"e");
        step(b, 100);
        assert_eq!(b.here("d/f"), Some("old"));
        assert_eq!(b.here("e/f"), Some("other"));
    });
    assert_eq!(b.here("d/f"), None);
    assert_eq!(b.here("d"), Some("e"));
}

/// Directories made for pulls are the copy-back's: gone or replaced with the build's.
#[test]
fn a_directory_made_for_a_pull_follows_the_build() {
    for link in [false, true] {
        let b = Build::new(&[("there/x", b"x")]);
        let (disk, mut client) = (b.disk.clone(), b.client);
        let mut host = Host::new(&disk, paths(), keep());
        host.start(&mut client, true, true).unwrap();
        for f in ["gen/sub/a.o", "there/b.o", "target/c", "top.o"] {
            disk.build_write(&up(f), b"1");
        }
        let bases = |rel: &[u8]| b.before.base(std::str::from_utf8(rel).unwrap());
        let rels = ["gen/sub/a.o", "there/b.o", "target/c", "top.o"].map(Vec::from);
        let ready = host.dirs_for_pulls(&mut client, rels.to_vec(), &bases, &|| false);
        assert_eq!(ready.unwrap(), rels);
        let dir = |c: &mut FakeClient, d: &[u8]| overlay::Client::stat(c, d).unwrap().is_some();
        assert!(dir(&mut client, b"gen/sub") && !dir(&mut client, b"target"));
        disk.build_remove(&up("gen"));
        if link {
            disk.build_link(&up("gen"), b"there");
        }
        let r = host.copy_back(&mut client, &bases).unwrap();
        assert!(r.conflicts.is_empty() && r.failed.is_empty(), "{r:?}");
        assert_eq!(client.get("gen"), link.then_some(&b"there"[..]));
        assert!(!dir(&mut client, b"gen/sub"));
        assert_eq!(dir(&mut client, b"gen"), link);
        assert!(client.get("there/x").is_some());
    }
}

/// Files in a directory made before its watch raised no event.
#[test]
fn a_new_directory_is_watched_then_listed() {
    let w = FakeWatcher::default();
    let t = Instant::now();
    w.entry("", "old", false, 10);
    w.entry("", "fresh", false, 50);
    w.entry("", "d", true, 10);
    w.entry("", "target", true, 10);
    w.entry("d", "older", false, 20);
    let mut q = Queue::new(w.clone(), scope(true, None), 50, t, &|| false);
    assert_eq!(w.watched(), ["", "d"]);
    assert_eq!(q.waiting(), ["fresh"]);

    w.entry("new", "a", false, 0);
    w.entry("new", "sub", true, 0);
    w.entry("new/sub", "b", false, 0);
    w.event(Event::Dir(b"new".to_vec()));
    w.event(Event::Dir(b"target/x".to_vec()));
    q.poll(t, &|| false);
    assert_eq!(w.watched(), ["new", "new/sub"]);
    assert_eq!(q.waiting(), ["fresh", "new/a", "new/sub/b"]);
}

#[test]
fn a_listed_file_open_for_writing_waits_for_its_close() {
    let w = FakeWatcher::default();
    w.entry("", "held", false, 50);
    w.entry("d", "held", false, 50);
    w.entry("d", "done", false, 50);
    w.0.borrow_mut().open = vec![b"held".to_vec(), b"d/held".to_vec()];
    let t = Instant::now();
    let mut q = Queue::new(w.clone(), scope(true, None), 50, t, &|| false);
    assert!(q.waiting().is_empty());
    w.event(Event::Dir(b"d".to_vec()));
    q.poll(t, &|| false);
    assert_eq!(q.waiting(), ["d/done"]);
    w.closed("held");
    w.closed("d/held");
    q.poll(t, &|| false);
    assert_eq!(q.waiting(), ["d/done", "d/held", "held"]);
}

#[test]
fn no_watches_left_is_lost_events() {
    let w = FakeWatcher::default();
    w.entry("", "fresh", false, 50);
    w.entry("", "d", true, 10);
    w.0.borrow_mut().limit = Some(1);
    let mut q = Queue::new(w.clone(), scope(true, None), 0, Instant::now(), &|| false);
    assert!(q.watcher.is_none());
    w.closed("x");
    q.poll(Instant::now(), &|| false);
    assert!(q.waiting().is_empty());
}

/// Output directories are watched only where a pattern reaches, and in the plain mode nothing
/// else is.
#[test]
fn only_what_comes_back_is_watched() {
    const DEBUG: &str = r#"pull_files = ["target/debug/app"]"#;
    let tree = |w: &FakeWatcher| {
        w.entry("", "src", true, 0);
        w.entry("", "target", true, 0);
        w.entry("target", "debug", true, 0);
        w.entry("target", "doc", true, 0);
        w.entry("target/debug", "deps", true, 0);
    };
    for (overlay, toml, want) in [
        (true, None, &["", "src"][..]),
        (true, Some(DEBUG), &["", "src", "target", "target/debug"]),
        (false, Some(DEBUG), &["", "target", "target/debug"]),
        (false, None, &[]),
    ] {
        let w = FakeWatcher::default();
        tree(&w);
        let mut q = Queue::new(w.clone(), scope(overlay, toml), 0, Instant::now(), &|| {
            false
        });
        assert_eq!(w.watched(), want, "{overlay} {toml:?}");
        for f in ["src/x", "src/x.o", "target/debug/app"] {
            w.closed(f);
        }
        q.poll(Instant::now(), &|| false);
        let mut files = Vec::new();
        files.extend(overlay.then_some("src/x"));
        files.extend(toml.map(|_| "target/debug/app"));
        assert_eq!(q.waiting(), files, "{overlay} {toml:?}");
    }
}

/// The namespace script makes the output directories after the watcher started.
#[test]
fn an_output_directory_made_later_is_watched() {
    let w = FakeWatcher::default();
    let t = Instant::now();
    let toml = r#"pull_files = ["target/debug/app"]"#;
    let mut q = Queue::new(w.clone(), scope(false, Some(toml)), 0, t, &|| false);
    assert_eq!(w.watched(), [""]);
    w.event(Event::Dir(b"target".to_vec()));
    w.entry("target", "debug", true, 0);
    w.entry("target/debug", "app", false, 0);
    q.poll(t, &|| false);
    assert_eq!(w.watched(), ["target", "target/debug"]);
    assert_eq!(q.waiting(), ["target/debug/app"]);
}

/// A directory that moved, with a file in its place by the time it is listed.
#[test]
fn a_file_in_a_directorys_place_loses_no_events() {
    use crate::feed::{Fed, Feed};
    let (t, now) = (tempfile::tempdir().unwrap(), Instant::now());
    std::fs::write(t.path().join("d"), "").unwrap();
    let feed = std::sync::Arc::new(Feed::open());
    let w = Fed::new(feed.clone(), t.path().into(), t.path().into()).unwrap();
    let mut q = Queue::new(w, scope(true, None), 0, now, &|| false);
    feed.push(Event::Dir(b"d".to_vec()));
    feed.push(Event::File(b"d".to_vec()));
    q.poll(now, &|| false);
    assert_eq!(q.waiting(), ["d"]);
}

/// Pulls `target/debug/app` of `work` with the events of `w`, looking at each time after `t`.
fn pull_app(work: &Path, w: impl Watcher, t: Instant, at: &[u64]) -> Fake {
    let disk = FakeDisk::default();
    let mut host = Host::new(&disk, paths(), keep());
    let mut pulls = pull::Streamed::new(work);
    let toml = r#"pull_files = ["target/debug/app"]"#;
    let queue = Queue::new(w, scope(false, Some(toml)), 0, t, &|| false);
    let mut s = Streamer {
        queue,
        host: &mut host,
        pulls: &mut pulls,
    };
    let (mut back, mut client) = (FakeClient::default(), Fake::default());
    for &at in at {
        assert_eq!(client.file("target/debug/app"), None);
        let bases = |_: &[u8]| Base::Unknown;
        let now = t + ms(at);
        if s.poll(now, &|| false) {
            s.send(now, &mut back, &mut client, &bases, u64::MAX, &|| false)
                .unwrap();
        }
    }
    client
}

/// With enough on its way, a due file waits, and nothing is asked of the kernel for it.
#[test]
fn nothing_settles_without_room() {
    let (disk, w, t) = (FakeDisk::default(), FakeWatcher::default(), Instant::now());
    let mut host = Host::new(&disk, paths(), keep());
    let mut pulls = pull::Streamed::default();
    let queue = Queue::new(w.clone(), scope(true, None), 0, t, &|| false);
    w.closed("f");
    let mut s = Streamer {
        queue,
        host: &mut host,
        pulls: &mut pulls,
    };
    s.poll(t, &|| false);
    let (mut back, mut pull) = (FakeClient::default(), Fake::default());
    let bases = |_: &[u8]| Base::Unknown;
    for (room, waiting) in [(0, true), (1, false)] {
        assert!(s.poll(t + DELAY, &|| false));
        s.send(t + DELAY, &mut back, &mut pull, &bases, room, &|| false)
            .unwrap();
        assert_eq!(!s.queue.waiting().is_empty(), waiting);
    }
}

/// What has no room yet is not asked of the kernel each time, and goes later.
#[test]
fn only_what_has_room_settles() {
    let (w, t) = (FakeWatcher::default(), Instant::now());
    let b = Build::new(&[("src/old", b"")]);
    let files: Vec<String> = (0..9).map(|n| format!("src/f{n}")).collect();
    for f in &files {
        b.disk.build_write(&up(f), b"1234");
        w.closed(f);
    }
    w.0.borrow_mut().size = 4;
    let (disk, mut back) = (b.disk.clone(), b.client);
    let mut host = Host::new(&disk, paths(), keep());
    let mut pulls = pull::Streamed::default();
    let queue = Queue::new(w.clone(), scope(true, None), 0, t, &|| false);
    let mut s = Streamer {
        queue,
        host: &mut host,
        pulls: &mut pulls,
    };
    s.poll(t, &|| false);
    let (mut pull, bases) = (Fake::default(), |_: &[u8]| Base::Absent);
    for n in 1..=5 {
        let now = t + DELAY * n;
        assert!(s.poll(now, &|| false));
        s.send(now, &mut back, &mut pull, &bases, 8, &|| false)
            .unwrap();
        let sent = files.iter().filter(|f| back.get(f).is_some()).count();
        let want = files.len().min(2 * n as usize);
        assert_eq!((sent, w.0.borrow().settled), (want, want));
    }
    assert!(s.queue.waiting().is_empty());
}

/// A file open when it is due, or again by the time it is read, waits for its close, and needs no
/// other event.
#[test]
fn an_open_file_waits() {
    let app = "target/debug/app";
    for toml in [None, Some(r#"pull_files = ["target/debug/app"]"#)] {
        let rel = if toml.is_some() { app } else { "src/f" };
        let work = tempfile::tempdir().unwrap();
        let host: PathBuf = work.path().join("upper").join(app);
        std::fs::create_dir_all(host.parent().unwrap()).unwrap();
        std::fs::write(&host, "elf").unwrap();
        let (w, t) = (FakeWatcher::default(), Instant::now());
        let b = Build::new(&[("src/old", b"")]);
        b.disk.build_write(&up("src/f"), b"elf");
        let (disk, mut back) = (b.disk.clone(), b.client);
        let mut host = Host::new(&disk, paths(), keep());
        let mut pulls = pull::Streamed::new(work.path());
        let queue = Queue::new(w.clone(), scope(true, toml), 0, t, &|| false);
        w.0.borrow_mut().open.push(rel.into());
        w.closed(rel);
        let mut s = Streamer {
            queue,
            host: &mut host,
            pulls: &mut pulls,
        };
        s.poll(t, &|| false);
        let mut pull = Fake::default();
        for (n, open) in [(1, true), (2, true), (3, false)] {
            let mut dirs = w.0.borrow_mut();
            if n == 2 {
                dirs.unsettled = std::mem::take(&mut dirs.open);
            } else if n == 3 {
                dirs.unsettled.clear();
            }
            drop(dirs);
            let now = t + DELAY * n;
            assert!(s.poll(now, &|| false));
            let bases = |_: &[u8]| Base::Absent;
            s.send(now, &mut back, &mut pull, &bases, 9, &|| false)
                .unwrap();
            let sent = back.get("src/f").is_some() || pull.file(app).is_some();
            assert_eq!(
                (sent, s.queue.waiting().is_empty()),
                (!open, !open),
                "{rel}"
            );
        }
    }
}

/// A pull through the whole: the file is on the client before the end.
#[test]
fn a_pull_goes_while_the_build_runs() {
    let work = tempfile::tempdir().unwrap();
    let app: PathBuf = work.path().join("upper/target/debug/app");
    std::fs::create_dir_all(app.parent().unwrap()).unwrap();
    std::fs::write(&app, "elf").unwrap();
    let w = FakeWatcher::default();
    w.closed("target/debug/app");
    let client = pull_app(work.path(), w, Instant::now(), &[0, 99, 100]);
    assert_eq!(client.file("target/debug/app"), Some(&b"elf"[..]));
}

/// The same where the agent serves the output directory, which tells of the file itself.
#[test]
fn a_pull_goes_from_an_output_directory_the_agent_serves() {
    use crate::feed::{Fed, Feed};
    let work = tempfile::tempdir().unwrap();
    let upper = work.path().join("upper");
    let feed = std::sync::Arc::new(Feed::open());
    let dirs = [b"target".to_vec()];
    let out = crate::outdirs::OutDirs::new(&upper, &dirs, feed.clone()).unwrap();
    let root = out.root(b"", b"target").unwrap().ino;
    let debug = out.mkdir(root, b"debug", 0o755).unwrap().ino;
    let (app, fh) = out.create(debug, b"app", 0o755, 0).unwrap();
    out.write(app.ino, fh, 0, b"elf").unwrap();
    let t = Instant::now();
    let mut w = Fed::new(feed, upper.clone(), upper).unwrap();
    assert!(w.events().is_empty(), "still open");
    out.release(fh);
    let client = pull_app(work.path(), w, t, &[0, 99, 100]);
    assert_eq!(client.file("target/debug/app"), Some(&b"elf"[..]));
}

/// Files queued again wait from then on, and are in the order they are due.
#[test]
fn a_batch_takes_what_is_due() {
    let (w, t) = (FakeWatcher::default(), Instant::now());
    let mut q = Queue::new(w.clone(), scope(true, None), 0, t, &|| false);
    for i in 0..BATCH + 2 {
        w.closed(&format!("{i:04}"));
    }
    q.poll(t, &|| false);
    w.closed("0001");
    q.poll(t + ms(50), &|| false);
    assert!(!q.is_due(t + ms(99)));
    assert_eq!(q.take_due(t + ms(100)).len(), BATCH);
    let left = q.take_due(t + ms(100));
    assert_eq!(left.len(), 1);
    assert_eq!(q.waiting(), ["0001"]);
    assert_eq!(
        q.take_due(t + ms(150)),
        [(b"0001".to_vec(), Route::CopyBack)]
    );
}
