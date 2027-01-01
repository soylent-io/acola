//! The removal of deleted trees' state after a session (change deleted-trees C3, C6): the client
//! names its trees whose folder is deleted, and a detached `acola-agent sweep` sets aside those
//! that waited long enough and deletes, slowly, whatever was set aside.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::agent::Options;
use crate::{git, overlay, workdir};

type Id = [u8; 16];

/// A reported tree goes once it is unused this long.
const WAIT: Duration = Duration::from_secs(24 * 3600);
/// The same for a tree with results that never came back.
const WAIT_UNSETTLED: Duration = Duration::from_secs(7 * 24 * 3600);
/// The end of a session waits this long for the check of the reported trees.
const CHECK_WAIT: Duration = Duration::from_millis(500);
/// The sweep rests after working this long, for [`REST`] times as long.
const WORK: Duration = Duration::from_millis(100);
const REST: u32 = 4;

/// Starts a sweep for these trees: the agent's binary, the home directory, the trees.
pub type Start = Box<dyn Fn(&Path, &Path, &BTreeSet<Id>) -> io::Result<()> + Send + Sync>;

/// Whether the reported tree `dir` may go: unused for a day, or for a week where results may not
/// all be back.
fn may_go(dir: &Path, now: SystemTime) -> bool {
    workdir::unused_for(dir, now, WAIT)
        && (!overlay::unsettled(dir) || workdir::unused_for(dir, now, WAIT_UNSETTLED))
}

/// Those of the `reported` trees that this host holds and that can go at `now`.
pub fn ready(home: &Path, reported: &BTreeSet<Id>, now: SystemTime) -> BTreeSet<Id> {
    let root = workdir::work_root(home);
    let ready = |id: &&Id| {
        let dir = workdir::tree_dir(&root, id);
        dir.is_dir() && may_go(&dir, now) && workdir::lock_unused(&dir).is_ok()
    };
    reported.iter().filter(ready).copied().collect()
}

/// The trees a session's client reported, looked at on threads of their own: the session's end
/// does not wait for thousands of them.
#[derive(Default)]
pub struct Reported {
    state: Mutex<Trees>,
    checked: Condvar,
}

#[derive(Default)]
struct Trees {
    all: BTreeSet<Id>,
    /// Those found [`ready`] so far.
    ready: BTreeSet<Id>,
    /// Checks that run.
    running: usize,
}

impl Reported {
    /// DELETED_TREES: `ids` more.
    pub fn add(self: &Arc<Self>, home: &Path, ids: &[Id]) {
        let ids: BTreeSet<Id> = ids.iter().copied().collect();
        let mut t = self.state.lock().unwrap();
        t.all.extend(&ids);
        t.running += 1;
        drop(t);
        let (reported, home) = (self.clone(), home.to_path_buf());
        // Without a thread the check counts as one that never ends.
        let _ = std::thread::Builder::new().spawn(move || {
            let found = ready(&home, &ids, SystemTime::now());
            let mut t = reported.state.lock().unwrap();
            t.ready.extend(found);
            t.running -= 1;
            reported.checked.notify_all();
        });
    }

    /// EXIT's count of the trees whose state can go (C7), as far as it is known.
    pub fn ready(&self) -> u64 {
        self.state.lock().unwrap().ready.len() as u64
    }

    /// The trees for a sweep: all of them when the check takes longer than `wait` more, as the
    /// sweep checks each again.
    fn due(&self, wait: Duration) -> BTreeSet<Id> {
        let t = self.state.lock().unwrap();
        let (t, _) = (self.checked)
            .wait_timeout_while(t, wait, |t| t.running > 0)
            .unwrap();
        match t.running {
            0 => t.ready.clone(),
            _ => t.all.clone(),
        }
    }
}

/// At the end of a session: starts a sweep if a reported tree can go or an earlier removal is
/// unfinished. Without one nothing is lost: the client reports the trees again.
pub fn after_session(opts: &Options, reported: &Reported) {
    let due = reported.due(CHECK_WAIT);
    if !due.is_empty() || !pending(&opts.home, SystemTime::now()).is_empty() {
        let _ = (opts.sweep)(&opts.agent, &opts.home, &due);
    }
}

/// Starts `acola-agent sweep`, which outlives the session.
pub fn start(agent: &Path, home: &Path, trees: &BTreeSet<Id>) -> io::Result<()> {
    let mut child = Command::new(agent)
        .args(["agent", "sweep"])
        .env("HOME", home)
        .current_dir("/")
        .stdin(Stdio::piped())
        // ssh waits for the end of an inherited output.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let lines: String = (trees.iter())
        .map(|id| acola_proto::hex(id) + "\n")
        .collect();
    child.stdin.take().unwrap().write_all(lines.as_bytes())
}

/// `acola-agent sweep`: the trees' ids come on `input`, one per line.
pub fn main(home: &Path, mut input: impl Read) -> io::Result<()> {
    let mut text = String::new();
    input.read_to_string(&mut text)?;
    let trees = text.lines().filter_map(acola_proto::unhex).collect();
    // SAFETY: no memory is involved; 0 is this process.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) };
    sweep(home, &trees, SystemTime::now(), &Monotonic(Instant::now()))
}

/// Everything set aside on this host, trees and repository caches.
fn set_aside(home: &Path) -> Vec<PathBuf> {
    let mut all = workdir::gone_below(&workdir::work_root(home));
    all.extend(workdir::gone_below(&git::cache_root(home)));
    all
}

/// The names of what the last sweeps could not delete whole, one per line.
fn left_file(home: &Path) -> PathBuf {
    home.join(".acola/sweep.left")
}

/// What a sweep could not delete whole within the last day: the next try waits.
fn left(home: &Path, now: SystemTime) -> BTreeSet<OsString> {
    let file = left_file(home);
    if workdir::older_than(&file, now, WAIT) {
        return BTreeSet::new();
    }
    let text = fs::read_to_string(file).unwrap_or_default();
    text.lines().map(OsString::from).collect()
}

/// [`set_aside`] without what is [`left`].
fn pending(home: &Path, now: SystemTime) -> Vec<PathBuf> {
    let left = left(home, now);
    (set_aside(home).into_iter())
        .filter(|gone| !gone.file_name().is_some_and(|n| left.contains(n)))
        .collect()
}

/// Adds `gone` to what is [`left`].
fn leave(home: &Path, now: SystemTime, gone: &Path) -> io::Result<()> {
    let mut left = left(home, now);
    left.extend(gone.file_name().map(OsString::from));
    let lines: Vec<u8> = (left.iter())
        .flat_map(|n| [n.as_encoded_bytes(), b"\n"].concat())
        .collect();
    fs::write(left_file(home), lines)
}

/// Sets aside those of `trees` that can go at `now`, then deletes what is set aside, unless
/// another sweep does.
fn sweep(home: &Path, trees: &BTreeSet<Id>, now: SystemTime, clock: &dyn Clock) -> io::Result<()> {
    let root = workdir::work_root(home);
    let mut pace = Pace::new(clock);
    let mut caches = BTreeSet::new();
    for id in trees {
        pace.step();
        let dir = workdir::tree_dir(&root, id);
        let uses = git::uses_of(&dir);
        if let Ok(Some(_)) = workdir::set_aside(&dir, || may_go(&dir, now)) {
            caches.extend(uses);
        }
    }
    // Once each, after all trees: every look reads what all the host's trees use.
    for cache in caches {
        pace.step();
        let _ = git::set_cache_aside(home, Some(cache));
    }
    loop {
        let Some(lock) = workdir::lock_at(&home.join(".acola/sweep.lock"), false)? else {
            return Ok(());
        };
        loop {
            let all = pending(home, now);
            if all.is_empty() {
                break;
            }
            for gone in all {
                if workdir::delete_gone(&gone, &mut || pace.step()).is_err() {
                    leave(home, now, &gone)?;
                }
            }
        }
        drop(lock);
        // Another sweep may have set a tree aside and found the lock still held.
        if pending(home, now).is_empty() {
            return Ok(());
        }
    }
}

/// Time, for the pace.
trait Clock {
    /// Since some start.
    fn now(&self) -> Duration;
    fn sleep(&self, time: Duration);
}

struct Monotonic(Instant);

impl Clock for Monotonic {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
    fn sleep(&self, time: Duration) {
        std::thread::sleep(time);
    }
}

/// Keeps the sweep at rest for four fifths of the time.
struct Pace<'a> {
    clock: &'a dyn Clock,
    /// The end of the last rest.
    since: Duration,
}

impl Pace<'_> {
    fn new(clock: &dyn Clock) -> Pace<'_> {
        Pace {
            clock,
            since: clock.now(),
        }
    }

    /// Before each piece of work: a rest once enough time went into it.
    fn step(&mut self) {
        let spent = self.clock.now() - self.since;
        if spent >= WORK {
            self.clock.sleep(spent * REST);
            self.since = self.clock.now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const MINUTE: Duration = Duration::from_secs(60);

    struct Host {
        home: tempfile::TempDir,
    }

    impl Host {
        fn new() -> Host {
            Host {
                home: tempfile::tempdir().unwrap(),
            }
        }
        fn home(&self) -> &Path {
            self.home.path()
        }
        fn dir(&self, id: u8) -> PathBuf {
            workdir::tree_dir(&workdir::work_root(self.home()), &[id; 16])
        }
        /// A tree with an output, last used at `used`.
        fn tree(&self, id: u8, used: SystemTime) -> PathBuf {
            let root = workdir::work_root(self.home());
            let (dir, _) = workdir::open_tree(&root, &[id; 16]).unwrap();
            fs::create_dir_all(dir.join("upper/target")).unwrap();
            fs::write(dir.join("upper/target/x.o"), "obj").unwrap();
            workdir::set_used(&dir, used);
            dir
        }
        fn interrupted(&self, id: u8) {
            let state = self.dir(id).join("overlay");
            fs::create_dir_all(&state).unwrap();
            fs::write(state.join("session-01"), "boot\n").unwrap();
        }
        fn ready(&self, ids: &[u8], now: SystemTime) -> Vec<u8> {
            let all = ready(self.home(), &trees(ids), now);
            all.iter().map(|id| id[0]).collect()
        }
        fn sweep(&self, ids: &[u8], now: SystemTime) {
            sweep(self.home(), &trees(ids), now, &Still).unwrap();
        }
    }

    fn trees(ids: &[u8]) -> BTreeSet<Id> {
        ids.iter().map(|&i| [i; 16]).collect()
    }

    /// A clock that stands still.
    struct Still;

    impl Clock for Still {
        fn now(&self) -> Duration {
            Duration::ZERO
        }
        fn sleep(&self, _: Duration) {}
    }

    #[test]
    fn a_reported_tree_goes_after_a_day_or_a_week_with_results_left() {
        let h = Host::new();
        let now = SystemTime::now();
        h.tree(1, now - WAIT + MINUTE);
        h.tree(2, now - WAIT - MINUTE);
        for (id, used) in [
            (3, now - WAIT - MINUTE),
            (4, now - WAIT_UNSETTLED + MINUTE),
            (5, now - WAIT_UNSETTLED - MINUTE),
        ] {
            h.tree(id, used);
            h.interrupted(id);
        }
        // Interrupted while results were streamed, and then the marker lost; a build of a commit,
        // or a pull, cut short.
        for (id, used, file) in [
            (7, now - WAIT - MINUTE, "pull/streamed"),
            (8, now - WAIT_UNSETTLED - MINUTE, "pull/streamed"),
            (9, now - WAIT - MINUTE, "pull/unsent"),
            (10, now - WAIT_UNSETTLED - MINUTE, "pull/unsent"),
        ] {
            let dir = h.tree(id, used);
            fs::create_dir_all(dir.join("pull")).unwrap();
            fs::write(dir.join(file), "").unwrap();
        }
        // Used after now, by a clock set back.
        h.tree(6, now + MINUTE);
        let all = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
        assert_eq!(h.ready(&all, now), [2, 5, 8, 10]);
        h.sweep(&all, now);
        let left: Vec<u8> = all.into_iter().filter(|&i| h.dir(i).exists()).collect();
        assert_eq!(left, [1, 3, 4, 6, 7, 9]);
        assert!(set_aside(h.home()).is_empty());
    }

    #[test]
    fn a_tree_in_use_or_unknown_or_not_reported_stays() {
        let h = Host::new();
        let now = SystemTime::now();
        let old = now - 2 * WAIT;
        let used = h.tree(1, old);
        let other = h.tree(2, old);
        // The same path on the host, as two clients with the same path have.
        for d in [&used, &other] {
            fs::write(d.join("mount-path"), "/home/u/t").unwrap();
        }
        let lock = workdir::open_lock(&used).unwrap();
        lock.lock_shared().unwrap();
        assert!(h.ready(&[1, 9], now).is_empty());
        h.sweep(&[1, 9], now);
        assert!(used.join("upper/target/x.o").exists());
        drop(lock);
        assert_eq!(h.ready(&[1, 9], now), [1]);
        h.sweep(&[1, 9], now);
        assert!(!used.exists() && !h.dir(9).exists());
        assert!(other.join("upper/target/x.o").exists());
    }

    /// Every look at the clock takes 7 ms, and rests are counted.
    #[derive(Default)]
    struct Ticking {
        now: Cell<Duration>,
        rests: RefCell<Vec<Duration>>,
    }

    impl Clock for Ticking {
        fn now(&self) -> Duration {
            self.now.set(self.now.get() + Duration::from_millis(7));
            self.now.get()
        }
        fn sleep(&self, time: Duration) {
            self.now.set(self.now.get() + time);
            self.rests.borrow_mut().push(time);
        }
    }

    #[test]
    fn a_sweep_rests_four_fifths_of_the_time() {
        let h = Host::new();
        let now = SystemTime::now();
        let dir = h.tree(1, now - 2 * WAIT);
        for i in 0..200 {
            fs::write(dir.join(format!("upper/{i}")), "x").unwrap();
        }
        let clock = Ticking::default();
        sweep(h.home(), &trees(&[1]), now, &clock).unwrap();
        assert!(!dir.exists());
        let rests = clock.rests.borrow();
        assert!(rests.len() >= 10, "{rests:?}");
        assert!(rests.iter().all(|r| *r >= WORK * REST));
        // All but what came after the last rest.
        let rested: Duration = rests.iter().sum();
        let worked = clock.now.get() - rested;
        assert!(worked <= rested / REST + 2 * WORK, "{worked:?}");
    }

    #[test]
    fn a_second_sweep_leaves_the_deletion_to_the_first() {
        let h = Host::new();
        let now = SystemTime::now();
        let old = now - 2 * WAIT;
        let (one, two) = (h.tree(1, old), h.tree(2, old));
        /// Runs a second sweep at its first rest.
        struct Second<'a> {
            h: &'a Host,
            at: SystemTime,
            ticking: Ticking,
            ran: Cell<bool>,
        }
        impl Clock for Second<'_> {
            fn now(&self) -> Duration {
                self.ticking.now()
            }
            fn sleep(&self, time: Duration) {
                self.ticking.sleep(time);
                if !self.ran.replace(true) {
                    self.h.sweep(&[2], self.at);
                    // Set aside, and not deleted: the first holds the lock.
                    assert!(!self.h.dir(2).exists());
                    assert_eq!(set_aside(self.h.home()).len(), 2);
                }
            }
        }
        for i in 0..50 {
            fs::write(one.join(format!("upper/{i}")), "x").unwrap();
        }
        let clock = Second {
            h: &h,
            at: now,
            ticking: Ticking::default(),
            ran: Cell::default(),
        };
        sweep(h.home(), &trees(&[1]), now, &clock).unwrap();
        assert!(clock.ran.get());
        assert!(!one.exists() && !two.exists());
        assert!(set_aside(h.home()).is_empty());
    }

    #[test]
    fn a_sweep_ends_an_earlier_one() {
        let h = Host::new();
        let now = SystemTime::now();
        let dir = h.tree(1, now);
        workdir::set_aside(&dir, || true).unwrap().unwrap();
        assert_eq!(set_aside(h.home()).len(), 1);
        h.sweep(&[], now);
        assert!(set_aside(h.home()).is_empty());
    }

    #[test]
    fn what_cannot_be_deleted_waits_a_day() {
        use std::os::unix::fs::PermissionsExt;
        let h = Host::new();
        let now = SystemTime::now();
        let root = workdir::work_root(h.home());
        let mode = |m| fs::set_permissions(&root, fs::Permissions::from_mode(m)).unwrap();
        let gone = workdir::set_aside(&h.tree(1, now), || true);
        let gone = gone.unwrap().unwrap();
        mode(0o500);
        h.sweep(&[], now);
        mode(0o700);
        // Nothing stops root.
        if !gone.exists() {
            return;
        }
        assert!(pending(h.home(), now).is_empty());
        let other = workdir::set_aside(&h.tree(2, now), || true);
        h.sweep(&[], now);
        assert!(gone.exists() && !other.unwrap().unwrap().exists());
        let later = SystemTime::now() + WAIT + MINUTE;
        assert_eq!(pending(h.home(), later), std::slice::from_ref(&gone));
        h.sweep(&[], later);
        assert!(!gone.exists());
    }

    #[test]
    fn the_end_of_a_session_does_not_wait_for_a_long_check() {
        let h = Host::new();
        let now = SystemTime::now();
        h.tree(1, now - 2 * WAIT);
        h.tree(2, now);
        let reported = Arc::new(Reported::default());
        assert!(reported.due(Duration::ZERO).is_empty());
        reported.add(h.home(), &[[1; 16], [2; 16]]);
        assert_eq!(reported.due(10 * MINUTE), trees(&[1]));
        assert_eq!(reported.ready(), 1);
        // A check that hangs: the sweep gets every tree and looks itself.
        reported.state.lock().unwrap().running += 1;
        assert_eq!(reported.due(Duration::ZERO), trees(&[1, 2]));
    }

    #[test]
    fn a_repository_cache_goes_with_its_last_tree() {
        let h = Host::new();
        let now = SystemTime::now();
        let name = git::cache_name("https://example.invalid/r");
        let cache = git::cache_root(h.home()).join(&name);
        fs::create_dir_all(cache.join("objects")).unwrap();
        // Tree 2 is at its first fetch.
        for (id, commit) in [(1, "a".repeat(40)), (2, "fetching".into())] {
            let dir = h.tree(id, now - 2 * WAIT);
            fs::write(dir.join("git-commit"), format!("{name} {commit}\n")).unwrap();
        }
        h.sweep(&[1], now);
        assert!(!h.dir(1).exists() && cache.exists());
        h.sweep(&[2], now);
        assert!(!cache.exists() && set_aside(h.home()).is_empty());
    }

    #[test]
    fn ids_come_one_per_line() {
        let h = Host::new();
        let old = SystemTime::now() - 2 * WAIT;
        let (one, two) = (h.tree(1, old), h.tree(2, old));
        let input = format!("{}\n../2\n\n{}\n", "01".repeat(16), "0g".repeat(16));
        main(h.home(), input.as_bytes()).unwrap();
        assert!(!one.exists() && two.exists());
    }
}
