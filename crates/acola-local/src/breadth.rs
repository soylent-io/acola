//! Metadata breadth (design.md D12, source 5): from RUN, threads walk the tree breadth-first and
//! push every listing the remote has not had: the working directory's subtree first, then the
//! rest from the root, `.git` internals last. A directory the build asks for puts its
//! subdirectories first. The walk skips the output directories the agent mounts (temporary files
//! are never listed), pauses while requests wait for the I/O threads and stops after a cap of
//! entries pushed.
//!
//! The walk learns what the remote has from the messages themselves: everything sent to the
//! remote goes through [`Breadth::tap`], which notes each listing and each directory found.
//!
//! File push (D12, source 6): with patterns, the files of each listing sent that match go to a
//! queue the threads take before directories, so their contents follow the listing.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use acola_proto::{Class as Priority, Entry, Kind, LocalMsg, NodeRef};

use crate::node::Tree;
use crate::serve::{CHUNK, Reply, Transport, push_dir, push_file};

/// Entries pushed before the walk stops (D2: about 10 MB compressed, est.).
pub const CAP: u64 = 1_000_000;
/// Walk threads at most.
pub const MAX_THREADS: usize = 4;
/// How often a paused walk looks again.
const PAUSE: Duration = Duration::from_millis(5);
/// How long a wait for room on the link lasts before the walk looks at its stop flag.
const ROOM_WAIT: Duration = Duration::from_millis(50);
/// Largest file pushed: one DATA message.
pub const FILE_MAX: u64 = CHUNK as u64;

/// The tree's `push_files`, by paths relative to the tree root. The walk keeps each directory's
/// deciding entry, so a file is matched alone, not with every directory above it.
pub trait Named {
    /// The entry that decides for `path`: the last that names it, or `above`, the one that
    /// decides for its directory, if later.
    fn last(&self, path: &Path, above: Option<usize>) -> Option<usize>;
    /// Whether the deciding entry `last` names its path (it does not exclude).
    fn names(&self, last: Option<usize>) -> bool;
}

/// A test of a path alone: it names whatever is below a directory it names.
impl<F: Fn(&Path) -> bool> Named for F {
    fn last(&self, path: &Path, above: Option<usize>) -> Option<usize> {
        above.or(self(path).then_some(0))
    }

    fn names(&self, last: Option<usize>) -> bool {
        last.is_some()
    }
}

pub type Matcher = Arc<dyn Named + Send + Sync>;

/// `--stats` counters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Listings the walk pushed.
    pub listings: u64,
    /// Entries of every listing pushed, the walk's and those down to the working directory.
    pub entries: u64,
    /// Times a walk thread paused for waiting requests.
    pub pauses: u64,
    /// Files whose contents the walk pushed, and their bytes.
    pub files: u64,
    pub file_bytes: u64,
}

/// Which queue a directory's subtree goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// The working directory's subtree.
    Workdir,
    Rest,
    /// `.git` and below.
    Git,
}

/// Where a directory is: its class, its node in the tree of named paths, if on one, and the
/// `push_files` entry that decides for it.
#[derive(Debug, Clone, Copy)]
struct Place {
    class: Class,
    mark: Option<usize>,
    named: Option<usize>,
}

/// A directory queued or done.
struct Known {
    place: Place,
    /// The remote has its listing, and its subdirectories are queued.
    done: bool,
    /// Relative to the tree root; only with patterns.
    path: Option<PathBuf>,
}

/// What a walk thread pushes next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Dir(NodeRef),
    File(NodeRef),
}

/// A file named by a pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum File {
    Queued,
    /// Pushed, or read by the build.
    Done,
}

/// A node of the tree of named paths: the working directory and the output directories.
#[derive(Default)]
struct Mark {
    children: HashMap<Box<[u8]>, usize>,
    workdir: bool,
    output: bool,
}

/// The directories to walk.
struct Queue {
    /// Subdirectories of directories the build asked for, the newest first.
    front: VecDeque<NodeRef>,
    workdir: VecDeque<NodeRef>,
    rest: VecDeque<NodeRef>,
    git: VecDeque<NodeRef>,
    nodes: HashMap<NodeRef, Known>,
    /// The tree of named paths; the root is the first.
    marks: Vec<Mark>,
    /// Directories being listed or files being pushed.
    active: usize,
    stats: Stats,
    /// With patterns: the files to push and the state of each file named.
    matcher: Option<Matcher>,
    files: VecDeque<NodeRef>,
    named: HashMap<NodeRef, File>,
}

impl Queue {
    fn new(
        root: NodeRef,
        workdir: &Path,
        output_dirs: impl IntoIterator<Item = PathBuf>,
        matcher: Option<Matcher>,
    ) -> Queue {
        let mut q = Queue {
            front: VecDeque::new(),
            workdir: VecDeque::new(),
            rest: VecDeque::new(),
            git: VecDeque::new(),
            nodes: HashMap::new(),
            marks: vec![Mark::default()],
            active: 0,
            stats: Stats::default(),
            matcher,
            files: VecDeque::new(),
            named: HashMap::new(),
        };
        q.mark(workdir).workdir = true;
        for d in output_dirs {
            q.mark(&d).output = true;
        }
        let root_place = Place {
            class: Class::Rest,
            mark: Some(0),
            named: None,
        };
        let class = q.child_class(root_place, None, Some(0));
        let path = q.matcher.as_ref().map(|_| PathBuf::new());
        q.nodes.insert(
            root,
            Known {
                place: Place {
                    class,
                    ..root_place
                },
                done: false,
                path,
            },
        );
        q
    }

    /// The mark of `path`, added if new.
    fn mark(&mut self, path: &Path) -> &mut Mark {
        let mut at = 0;
        for c in path.components() {
            let name: Box<[u8]> = c.as_os_str().as_bytes().into();
            at = match self.marks[at].children.get(&name) {
                Some(&m) => m,
                None => {
                    self.marks.push(Mark::default());
                    let m = self.marks.len() - 1;
                    self.marks[at].children.insert(name, m);
                    m
                }
            };
        }
        &mut self.marks[at]
    }

    fn child_class(&self, parent: Place, name: Option<&[u8]>, mark: Option<usize>) -> Class {
        if parent.class == Class::Git || name == Some(b".git") {
            Class::Git
        } else if parent.class == Class::Workdir || mark.is_some_and(|m| self.marks[m].workdir) {
            Class::Workdir
        } else {
            Class::Rest
        }
    }

    /// `parent`'s subdirectory `name`; None for an output directory.
    fn child(&self, parent: &Known, name: &[u8]) -> Option<Known> {
        let place = parent.place;
        let mark = place
            .mark
            .and_then(|m| self.marks[m].children.get(name).copied());
        if mark.is_some_and(|m| self.marks[m].output) {
            return None;
        }
        let path = parent
            .path
            .as_ref()
            .map(|p| p.join(OsStr::from_bytes(name)));
        let named = match (&self.matcher, &path) {
            (Some(m), Some(p)) => m.last(p, place.named),
            _ => None,
        };
        Some(Known {
            place: Place {
                class: self.child_class(place, Some(name), mark),
                mark,
                named,
            },
            done: false,
            path,
        })
    }

    /// Notes that the remote has `dir`'s listing, and queues its subdirectories: at the front for
    /// one the build asked for. True when a directory was queued.
    fn listed(&mut self, dir: NodeRef, subdirs: Vec<(&[u8], NodeRef)>, front: bool) -> bool {
        if let Some(k) = self.nodes.get_mut(&dir) {
            k.done = true;
        }
        self.queue(dir, subdirs, front)
    }

    /// Queues the subdirectories of `dir` that are not done, at the front or at the back.
    fn queue(&mut self, dir: NodeRef, mut subdirs: Vec<(&[u8], NodeRef)>, front: bool) -> bool {
        if !self.nodes.contains_key(&dir) {
            return false;
        }
        if front {
            // Pushed one by one at the front: reversed, the batch keeps its order there.
            subdirs.reverse();
        }
        let mut queued = false;
        for (name, node) in subdirs {
            match self.nodes.get(&node) {
                Some(k) if k.done || !front => continue,
                Some(_) => {}
                None => match self.child(&self.nodes[&dir], name) {
                    Some(k) => {
                        self.nodes.insert(node, k);
                    }
                    None => continue,
                },
            }
            queued = true;
            if front {
                self.front.push_front(node);
                continue;
            }
            match self.nodes[&node].place.class {
                Class::Workdir => self.workdir.push_back(node),
                Class::Rest => self.rest.push_back(node),
                Class::Git => self.git.push_back(node),
            }
        }
        queued
    }

    /// Queues the files of `dir`'s listing that the patterns name and that are not empty, at
    /// most [`FILE_MAX`] bytes: each file once, none the build has read.
    fn files_of(&mut self, dir: NodeRef, entries: &[Entry<'_>]) -> bool {
        let Some(m) = &self.matcher else {
            return false;
        };
        let Some(Known {
            place,
            path: Some(path),
            ..
        }) = self.nodes.get(&dir)
        else {
            return false;
        };
        let mut queued = false;
        for e in entries {
            let (node, size) = (e.node, e.attr.size);
            if e.attr.kind != Kind::File
                || size == 0
                || size > FILE_MAX
                || self.named.contains_key(&node)
            {
                continue;
            }
            if m.names(m.last(&path.join(OsStr::from_bytes(e.name)), place.named)) {
                self.named.insert(node, File::Queued);
                self.files.push_back(node);
                queued = true;
            }
        }
        queued
    }

    /// The next item: a file queued while `files` (C4 has room), else a directory to list. It
    /// counts as done from now on.
    fn next(&mut self, files: bool) -> Option<Item> {
        while files && let Some(node) = self.files.pop_front() {
            let state = self.named.get_mut(&node).expect("queued");
            if *state == File::Queued {
                *state = File::Done;
                self.active += 1;
                return Some(Item::File(node));
            }
        }
        loop {
            let dir = [
                &mut self.front,
                &mut self.workdir,
                &mut self.rest,
                &mut self.git,
            ]
            .into_iter()
            .find_map(VecDeque::pop_front)?;
            let done = &mut self.nodes.get_mut(&dir).expect("queued").done;
            if !*done {
                *done = true;
                self.active += 1;
                return Some(Item::Dir(dir));
            }
        }
    }
}

struct Walk {
    tree: Arc<Tree>,
    cap: u64,
    /// Whether the tree has patterns.
    matching: bool,
    stop: AtomicBool,
    q: Mutex<Queue>,
    /// Signalled when a directory is queued, a listing ends or the walk stops.
    cv: Condvar,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Walk {
    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn end(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }

    /// One walk thread: pushes listings and files through `out` until none is left or the walk
    /// stops.
    fn run(&self, out: &dyn Transport, waiting: &AtomicUsize) {
        loop {
            // Before the take, so what the build asks for meanwhile goes first.
            self.pause(waiting);
            let Some(item) = self.take(out) else {
                return;
            };
            let class = match item {
                Item::Dir(_) => Priority::C3,
                Item::File(..) => Priority::C4,
            };
            let ready = self.room(out, class);
            if ready {
                // Again, as the room may have taken a while.
                self.pause(waiting);
            }
            // An object removed meanwhile has nothing to push.
            let pushed = match item {
                _ if !ready => Err(io::ErrorKind::Interrupted.into()),
                Item::Dir(dir) => push_dir(&self.tree, out, dir).map(|()| 0),
                Item::File(file) => push_file(&self.tree, out, file),
            };
            let mut q = lock(&self.q);
            q.active -= 1;
            match (item, pushed) {
                (Item::Dir(_), Ok(_)) => q.stats.listings += 1,
                (Item::File(..), Ok(bytes)) => {
                    q.stats.files += 1;
                    q.stats.file_bytes += bytes;
                }
                (_, Err(_)) => {}
            }
            if q.active == 0 {
                self.cv.notify_all();
            }
        }
    }

    /// Waits for room in `class` on the link for another push; false when the walk stops.
    fn room(&self, out: &dyn Transport, class: Priority) -> bool {
        while !self.stopping() {
            match out.push_room(class, ROOM_WAIT) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => self.end(),
            }
        }
        false
    }

    /// Waits while requests wait for the I/O threads.
    fn pause(&self, waiting: &AtomicUsize) {
        if waiting.load(Ordering::Relaxed) == 0 {
            return;
        }
        lock(&self.q).stats.pauses += 1;
        while waiting.load(Ordering::Relaxed) > 0 && !self.stopping() {
            std::thread::sleep(PAUSE);
        }
    }

    /// The next item; None once the walk stops, or when every queue is empty and no push in
    /// progress can add to them.
    /// A thread takes a file only while C4 has room, so threads waiting for room for contents
    /// never hold back listings.
    fn take(&self, out: &dyn Transport) -> Option<Item> {
        let mut q = lock(&self.q);
        loop {
            if self.stopping() {
                return None;
            }
            let files = q.files.is_empty()
                || match out.push_room(Priority::C4, Duration::ZERO) {
                    Ok(room) => room,
                    Err(_) => {
                        drop(q);
                        self.end();
                        return None;
                    }
                };
            if let Some(next) = q.next(files) {
                return Some(next);
            }
            if q.active == 0 && q.files.is_empty() {
                // Every listing and file is sent: the tap need not note any more.
                drop(q);
                self.end();
                return None;
            }
            q = match files {
                true => self.cv.wait(q).unwrap_or_else(PoisonError::into_inner),
                // Files wait for C4 to drain.
                false => {
                    self.cv
                        .wait_timeout(q, ROOM_WAIT)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }

    /// Notes what `msg`, just sent, tells the remote.
    fn note(&self, msg: &LocalMsg<'_>) {
        let queued = match msg {
            LocalMsg::Dir(d) => {
                let subdirs = d
                    .entries
                    .iter()
                    .filter(|e| e.attr.kind == Kind::Dir)
                    .map(|e| (e.name, e.node))
                    .collect();
                let mut q = lock(&self.q);
                if d.req.is_none() {
                    q.stats.entries += d.entries.len() as u64;
                    if q.stats.entries >= self.cap {
                        drop(q);
                        self.end();
                        return;
                    }
                }
                let dirs = q.listed(d.dir, subdirs, d.req.is_some());
                q.files_of(d.dir, &d.entries) || dirs
            }
            // A file the build read is not pushed; one over a piece never is.
            LocalMsg::Data(d) if self.matching && d.req.is_some() && d.offset == 0 && d.eof => {
                lock(&self.q).named.insert(d.node, File::Done);
                false
            }
            LocalMsg::Entry(e) => match &e.found {
                Some(f) if f.attr.kind == Kind::Dir => {
                    lock(&self.q).queue(e.dir, vec![(e.name, f.node)], true)
                }
                _ => false,
            },
            _ => false,
        };
        if queued {
            self.cv.notify_all();
        }
    }
}

/// A transport that tells the walk what it sends.
struct Tap {
    out: Arc<dyn Transport>,
    walk: Arc<Walk>,
}

impl Tap {
    /// Sends `msg` with `send`, telling the walk.
    fn tapped(
        &self,
        msg: &LocalMsg<'_>,
        send: impl FnOnce(&dyn Transport) -> io::Result<()>,
    ) -> io::Result<()> {
        // A file read is noted first, so the walk does not push it meanwhile; a listing after it
        // is sent, so nothing it queues can overtake it.
        let data = matches!(msg, LocalMsg::Data(_));
        if data && !self.walk.stopping() {
            self.walk.note(msg);
        }
        send(&*self.out)?;
        if !data && !self.walk.stopping() {
            self.walk.note(msg);
        }
        Ok(())
    }
}

impl Transport for Tap {
    fn send(&self, msg: &LocalMsg<'_>) -> io::Result<()> {
        self.tapped(msg, |out| out.send(msg))
    }

    fn reply(&self, length: u64) -> Reply {
        self.out.reply(length)
    }

    fn send_reply(&self, msg: &LocalMsg<'_>, reply: Reply) -> io::Result<()> {
        self.tapped(msg, |out| out.send_reply(msg, reply))
    }

    fn wait_room(&self) -> io::Result<()> {
        self.out.wait_room()
    }

    fn push_room(&self, class: Priority, wait: Duration) -> io::Result<bool> {
        self.out.push_room(class, wait)
    }
}

/// The breadth walk. Dropping it stops the walk.
pub struct Breadth {
    walk: Arc<Walk>,
    threads: Vec<JoinHandle<()>>,
}

impl Breadth {
    /// A walk of `tree` from `workdir` (relative to the tree root) that never lists
    /// `output_dirs` (relative too), pushes the contents of the files `matcher` names and stops
    /// after `cap` entries pushed. It starts with [`Breadth::start`].
    pub fn new(
        tree: Arc<Tree>,
        workdir: &Path,
        output_dirs: impl IntoIterator<Item = PathBuf>,
        matcher: Option<Matcher>,
        cap: u64,
    ) -> Breadth {
        let matching = matcher.is_some();
        let q = Queue::new(tree.root(), workdir, output_dirs, matcher);
        Breadth {
            walk: Arc::new(Walk {
                tree,
                cap,
                matching,
                stop: AtomicBool::new(false),
                q: Mutex::new(q),
                cv: Condvar::new(),
            }),
            threads: Vec::new(),
        }
    }

    /// `out` as the walk sees it: every message to the remote goes through it.
    pub fn tap(&self, out: Arc<dyn Transport>) -> Arc<dyn Transport> {
        Arc::new(Tap {
            out,
            walk: self.walk.clone(),
        })
    }

    /// Starts `threads` walk threads (1 to [`MAX_THREADS`]) that push to `out` and pause while
    /// `waiting` is above zero.
    pub fn start(
        &mut self,
        out: Arc<dyn Transport>,
        waiting: Arc<AtomicUsize>,
        threads: usize,
    ) -> io::Result<()> {
        for i in 0..threads.clamp(1, MAX_THREADS) {
            let (tap, waiting, walk) = (self.tap(out.clone()), waiting.clone(), self.walk.clone());
            let t = std::thread::Builder::new()
                .name(format!("acola-breadth-{i}"))
                .spawn(move || walk.run(&*tap, &waiting));
            match t {
                Ok(t) => self.threads.push(t),
                // The threads already started walk on their own.
                Err(_) if i > 0 => break,
                Err(e) => return Err(io::Error::new(e.kind(), format!("starting the walk: {e}"))),
            }
        }
        Ok(())
    }

    /// Waits for the walk to end by itself and returns its counters.
    pub(crate) fn join(&mut self) -> Stats {
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        lock(&self.walk.q).stats
    }

    /// Stops the walk and returns its counters.
    pub fn stop(&mut self) -> Stats {
        self.walk.end();
        self.join()
    }
}

impl Drop for Breadth {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use acola_proto::Attr;

    use super::*;

    fn file(name: &str, node: u64, size: u64) -> Entry<'_> {
        Entry {
            name: name.as_bytes(),
            node: NodeRef(node),
            attr: Attr {
                kind: Kind::File,
                mode: 0o644,
                size,
                mtime: 1,
                ctime: 1,
                nlink: 1,
                birth: None,
                target: b"",
            },
        }
    }

    fn queue() -> (NodeRef, Queue) {
        let root = NodeRef(1);
        let all: Matcher = Arc::new(|_: &Path| true);
        (root, Queue::new(root, Path::new(""), [], Some(all)))
    }

    #[test]
    fn files_are_queued_once_within_the_size() {
        let (root, mut q) = queue();
        let mut dir = file("d", 7, 1);
        dir.attr.kind = Kind::Dir;
        let files = [
            file("a", 2, FILE_MAX),
            file("big", 3, FILE_MAX + 1),
            file("empty", 4, 0),
            dir,
        ];
        assert!(q.files_of(root, &files));
        // No room in C4: no file.
        assert_eq!(q.next(false), None);
        // Listed again: nothing new.
        assert!(!q.files_of(root, &files));
        assert_eq!(q.next(true), Some(Item::File(NodeRef(2))));
        assert_eq!(q.next(true), None);
    }

    #[test]
    fn files_are_queued_with_no_byte_bound() {
        let (root, mut q) = queue();
        let n = (128 << 20) / FILE_MAX;
        let names: Vec<String> = (0..n).map(|i| format!("f{i}")).collect();
        let files: Vec<_> = names
            .iter()
            .zip(2..)
            .map(|(name, node)| file(name, node, FILE_MAX))
            .collect();
        assert!(q.files_of(root, &files));
        assert_eq!(std::iter::from_fn(|| q.next(true)).count() as u64, n);
    }

    #[test]
    fn a_file_read_before_its_push_is_skipped() {
        let (root, mut q) = queue();
        assert!(q.files_of(root, &[file("a", 2, 1)]));
        q.named.insert(NodeRef(2), File::Done);
        assert_eq!(q.next(true), None);
    }
}
