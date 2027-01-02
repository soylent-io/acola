//! Results sent while the build runs (overlay-mode V3, pull-files P4): a watcher on the upper
//! layer's directories tells which files the build closed or moved into place, and each goes
//! [`DELAY`] after the last time. The scans at the build's end stay the authority: streaming may
//! skip any file, and stops for good once the watcher lost an event.

use std::collections::{BTreeMap, VecDeque};
use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, Instant};

use acola_tools::PullRules;

use crate::hostfile::HostFile;
use crate::overlay::{self, Base, Disk, Host, Keep, join};
use crate::pull::{self, path_of};

/// A file is sent this long after its last close or move.
pub const DELAY: Duration = crate::fs::UPLOAD_DELAY;
/// Files offered at once: one sync of the journal covers them.
const BATCH: usize = 256;

/// What a host file is at one moment: a change of any kind changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub id: (u64, u64),
    /// Permission bits.
    pub mode: u32,
    pub size: u64,
    /// Nanoseconds since the epoch, as `ctime`.
    pub mtime: i64,
    pub ctime: i64,
}

impl Stamp {
    pub fn of(m: &Metadata) -> Stamp {
        Stamp {
            id: (m.dev(), m.ino()),
            mode: m.mode() & 0o7777,
            size: m.size(),
            mtime: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
            ctime: m.ctime() * 1_000_000_000 + m.ctime_nsec(),
        }
    }
}

/// What became of a file offered while the build runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    Sent,
    /// Not now: it changed while it was read, the client has not answered for the last one, or
    /// enough is on its way.
    Again,
    /// Left to the end.
    Left,
}

/// The end meets the error again, and reports it.
impl From<io::Error> for Offer {
    fn from(_: io::Error) -> Offer {
        Offer::Left
    }
}

/// The client's tree, for what streaming adds to the copy-back and the pull.
pub trait Client {
    /// Sends the host file `stamp` describes to `rel`; false, with nothing sent, when it is not
    /// or does not stay as described while it is read, or `stop` said so.
    fn stream(
        &mut self,
        rel: &[u8],
        host: &HostFile,
        stamp: &Stamp,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<bool>;
    /// Whether streaming must leave the client's file at `rel` as it is: a process of the build
    /// may be reading it, or it has other names. False where there is none.
    fn held(&mut self, rel: &[u8]) -> io::Result<bool>;
    /// Whether the client took the file last streamed to `rel`; none while it has not said.
    fn taken(&mut self, rel: &[u8]) -> io::Result<Option<bool>>;
    /// [`Client::taken`], waiting for the answer.
    fn wait_taken(&mut self, rel: &[u8]) -> io::Result<bool>;
    /// Removes the directory `rel` if it is empty; false when it is not, or is not there.
    fn remove_dir_if_empty(&mut self, rel: &[u8]) -> io::Result<bool>;
}

/// Whether a file streamed to `rel` before can be followed by another version.
pub(crate) fn answered(client: &mut (impl Client + ?Sized), rel: &[u8]) -> Result<(), Offer> {
    match client.taken(rel)? {
        None => Err(Offer::Again),
        Some(false) => Err(Offer::Left),
        Some(true) => Ok(()),
    }
}

/// What a watcher saw, by path from the tree root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A file was closed after writing, moved into place, or linked there.
    File(Vec<u8>),
    /// A directory was made or moved into place.
    Dir(Vec<u8>),
    /// Events were lost.
    Lost,
}

/// The upper layer's directories as the kernel reports on them, or a fake.
pub trait Watcher {
    /// Reports what happens in `dir` from now on, under this path.
    fn watch(&mut self, dir: &[u8]) -> io::Result<()>;
    /// The names in `dir`, each with whether it is a directory.
    fn list(&mut self, dir: &[u8]) -> io::Result<Vec<(Vec<u8>, bool)>>;
    /// When the file `rel` changed last (ctime).
    fn changed(&mut self, rel: &[u8]) -> io::Result<i64>;
    /// Whether nothing has the file `rel` open for writing; false where that cannot be told.
    fn at_rest(&mut self, rel: &[u8]) -> bool;
    /// Whether the build has the file `rel` open for writing or changed it since it settled, as far
    /// as the watcher knows: it is not sent now.
    fn busy(&self, _rel: &[u8]) -> bool {
        false
    }
    /// What happened since the last call, in order.
    fn events(&mut self) -> Vec<Event>;
    /// Has what the build wrote to `rel` reach the upper layer, where the kernel may hold some of
    /// it back. Not now while the file is open for writing; left when it may not have, `stop` said
    /// so first, or it has other names and not `links`. Gives the file's size where that took work
    /// worth saving, else 0.
    fn settle(
        &mut self,
        _rel: &[u8],
        _links: bool,
        _stop: &dyn Fn() -> bool,
    ) -> Result<u64, Offer> {
        Ok(0)
    }
}

impl Event {
    /// Of an object of `kind` that is at `rel` now.
    pub fn at(kind: acola_proto::Kind, rel: Vec<u8>) -> Event {
        match kind {
            acola_proto::Kind::Dir => Event::Dir(rel),
            _ => Event::File(rel),
        }
    }
}

/// Who sends a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    CopyBack,
    Pull,
}

/// Which results are streamed.
pub struct Scope {
    pub keep: Keep,
    /// The entries of `pull_files` that apply in this session.
    pub rules: Option<PullRules>,
    /// The build runs on the overlay: what is not kept on the host comes back.
    pub overlay: bool,
}

impl Scope {
    /// Whether a file below the directory `dir` may be streamed.
    fn reaches(&self, dir: &[u8]) -> bool {
        (self.overlay && !self.keep.kept(dir))
            || (self.rules.as_ref()).is_some_and(|r| r.reaches(path_of(dir)))
    }

    /// By name only: a pattern of one kind may still refuse the file.
    fn route(&self, rel: &[u8]) -> Option<Route> {
        if self.keep.kept(rel) {
            let pulls = |r: &PullRules| [true, false].iter().any(|&x| r.pulls(path_of(rel), x));
            self.rules
                .as_ref()
                .is_some_and(pulls)
                .then_some(Route::Pull)
        } else {
            self.overlay.then_some(Route::CopyBack)
        }
    }
}

/// The files the build closed, until each is due.
pub struct Queue<W> {
    /// None once it lost events: a file may have changed unseen.
    watcher: Option<W>,
    scope: Scope,
    files: BTreeMap<Vec<u8>, (Instant, Route)>,
    /// When each is due, in order; one queued again is in here twice.
    due: VecDeque<(Instant, Vec<u8>)>,
}

impl<W: Watcher> Queue<W> {
    /// Watches what `scope` reaches, until `stop`. Files there already count when they changed
    /// at `since` (ctime) or later: the build runs.
    pub fn new(
        watcher: W,
        scope: Scope,
        since: i64,
        now: Instant,
        stop: &dyn Fn() -> bool,
    ) -> Queue<W> {
        let mut q = Queue {
            watcher: Some(watcher),
            scope,
            files: BTreeMap::new(),
            due: VecDeque::new(),
        };
        // Also in the plain mode: the output directories may not be made yet.
        q.add(Vec::new(), Some(since), now, stop);
        q
    }

    /// Watches `dir` and the directories below it. Each is listed once it is watched: what was
    /// made in it before raised no event. A file still being written raises one when it is closed.
    fn add(&mut self, dir: Vec<u8>, since: Option<i64>, now: Instant, stop: &dyn Fn() -> bool) {
        let mut dirs = vec![dir];
        while let Some(dir) = dirs.pop() {
            let Some(w) = &mut self.watcher else { return };
            // Nothing of a directory not watched yet was streamed: the end sends it.
            if stop() {
                return;
            }
            if !self.scope.reaches(&dir) {
                continue;
            }
            let entries = match w.watch(&dir).and_then(|()| w.list(&dir)) {
                Ok(entries) => entries,
                // Gone or replaced again, or a directory no one may read: the end's scan meets it.
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP | libc::EACCES)
                    ) =>
                {
                    continue;
                }
                Err(_) => return self.lose(),
            };
            let mut found = Vec::new();
            for (name, is_dir) in entries {
                let rel = join(&dir, &name);
                if is_dir {
                    dirs.push(rel);
                } else if let Some(route) = self.scope.route(&rel)
                    && since.is_none_or(|t| w.changed(&rel).is_ok_and(|c| c >= t))
                    && w.at_rest(&rel)
                {
                    found.push((rel, route));
                }
            }
            for (rel, route) in found {
                self.queue(rel, route, now);
            }
        }
    }

    fn queue(&mut self, rel: Vec<u8>, route: Route, now: Instant) {
        let due = now + DELAY;
        self.due.push_back((due, rel.clone()));
        self.files.insert(rel, (due, route));
    }

    fn lose(&mut self) {
        self.watcher = None;
        self.files.clear();
        self.due.clear();
    }

    /// Takes the watcher's events.
    fn poll(&mut self, now: Instant, stop: &dyn Fn() -> bool) {
        let events = self.watcher.as_mut().map(W::events);
        for e in events.into_iter().flatten() {
            match e {
                Event::File(rel) => {
                    if let Some(route) = self.scope.route(&rel) {
                        self.queue(rel, route, now);
                    }
                }
                Event::Dir(rel) => self.add(rel, None, now, stop),
                Event::Lost => return self.lose(),
            }
        }
    }

    fn busy(&self, rel: &[u8]) -> bool {
        self.watcher.as_ref().is_some_and(|w| w.busy(rel))
    }

    fn is_due(&self, now: Instant) -> bool {
        self.due.front().is_some_and(|(due, _)| *due <= now)
    }

    /// The files due at `now`, at most [`BATCH`].
    fn take_due(&mut self, now: Instant) -> Vec<(Vec<u8>, Route)> {
        let mut out = Vec::new();
        while out.len() < BATCH && self.is_due(now) {
            let Some((due, rel)) = self.due.pop_front() else {
                break;
            };
            // Else it was queued again since.
            if let Some(&(at, route)) = self.files.get(&rel)
                && at == due
            {
                self.files.remove(&rel);
                out.push((rel, route));
            }
        }
        out
    }
}

/// Streams a build's results: the copy-back's of `host`, in the overlay mode, and `pulls`.
pub struct Streamer<'s, 'a, D: Disk, W> {
    pub queue: Queue<W>,
    pub host: &'s mut Host<'a, D>,
    pub pulls: &'s mut pull::Streamed,
}

impl<D: Disk, W: Watcher> Streamer<'_, '_, D, W> {
    /// Takes what happened; whether something is due.
    pub fn poll(&mut self, now: Instant, stop: &dyn Fn() -> bool) -> bool {
        self.queue.poll(now, stop);
        self.queue.is_due(now)
    }

    /// Sends what is due, until `stop` or `room` bytes are on their way. An error means the
    /// host's state could not be written: then nothing more may be streamed.
    pub fn send(
        &mut self,
        now: Instant,
        copy_back: &mut dyn overlay::Client,
        pull: &mut dyn pull::Client,
        bases: &dyn Fn(&[u8]) -> Base,
        room: u64,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        if room == 0 {
            return Ok(());
        }
        let (mut back, mut pulled) = (Vec::new(), Vec::new());
        let mut left = room;
        for (rel, route) in self.queue.take_due(now) {
            // Until it is sent.
            self.unsent(&rel);
            // The copy-back leaves files with other names to the end.
            let links = route == Route::Pull;
            let settled = match &mut self.queue.watcher {
                // It would settle again each time until it has room.
                Some(_) if left == 0 => Err(Offer::Again),
                Some(w) if !stop() => w.settle(&rel, links, stop),
                _ => Err(Offer::Left),
            };
            left = left.saturating_sub(settled.unwrap_or(0));
            match (settled, route) {
                (Ok(_), Route::CopyBack) => back.push(rel),
                (Ok(_), Route::Pull) => pulled.push(rel),
                (Err(Offer::Again), _) => self.queue.queue(rel, route, now),
                (Err(_), _) => {}
            }
        }
        if !back.is_empty() {
            let busy = |rel: &[u8]| self.queue.busy(rel);
            let offers = self
                .host
                .stream(copy_back, &back, bases, &busy, room, stop)?;
            self.again(back, &offers, Route::CopyBack, now);
        }
        if self.queue.scope.overlay {
            pulled = self.host.dirs_for_pulls(copy_back, pulled, bases, stop)?;
        }
        if let Some(rules) = &self.queue.scope.rules
            && !pulled.is_empty()
        {
            let busy = |rel: &[u8]| self.queue.busy(rel);
            let offers = self.pulls.stream(rules, pull, &pulled, &busy, room, stop)?;
            self.again(pulled, &offers, Route::Pull, now);
        }
        Ok(())
    }

    fn again(&mut self, rels: Vec<Vec<u8>>, offers: &[Offer], route: Route, now: Instant) {
        for (rel, offer) in rels.into_iter().zip(offers) {
            if *offer == Offer::Again {
                self.queue.queue(rel, route, now);
            }
        }
    }

    /// After the build: what it changed since it was streamed is the end's to send.
    pub fn finish(&mut self, now: Instant) {
        self.queue.poll(now, &|| true);
        if self.queue.watcher.is_none() {
            self.host.unsent_all();
            self.pulls.unsent_all();
        }
        for rel in std::mem::take(&mut self.queue.files).into_keys() {
            self.unsent(&rel);
        }
    }

    fn unsent(&mut self, rel: &[u8]) {
        self.host.unsent(rel);
        self.pulls.unsent(rel);
    }
}

#[cfg(test)]
mod tests;
