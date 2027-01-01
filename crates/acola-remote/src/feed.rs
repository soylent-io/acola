//! The watcher of the build's results where the agent itself serves every directory they are in:
//! the union and the output directories tell what was closed or moved into place (overlay-mode
//! V3, pull-files P4).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::fs::{CopyThread, Spawn, split_path};
use crate::hostfile::HostFile;
use crate::overlay::UNION_TEMP;
use crate::pull::path_of;
use crate::stream::{Event, Offer, Stamp, Watcher};

/// Events kept for the watcher at most; more are lost.
const MAX: usize = 1 << 16;

/// Events on their way from the file system to its [`Fed`].
#[derive(Default)]
pub struct Feed {
    /// None when nobody takes them.
    events: Mutex<Option<Vec<Event>>>,
    /// The paths the build hard-linked to each other, by each of them.
    links: Mutex<HashMap<Vec<u8>, BTreeSet<Vec<u8>>>>,
    /// The files open for writing, by device and inode, each with how often.
    writing: Mutex<HashMap<(u64, u64), usize>>,
}

/// A file is open for writing until this is dropped.
pub struct Writing {
    feed: Arc<Feed>,
    id: (u64, u64),
}

impl Drop for Writing {
    fn drop(&mut self) {
        let mut writing = self.feed.writing.lock().unwrap();
        if let Some(n) = writing.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                writing.remove(&self.id);
            }
        }
    }
}

impl Feed {
    /// A feed that keeps what comes before its [`Fed`] takes it.
    pub fn open() -> Feed {
        Feed {
            events: Mutex::new(Some(Vec::new())),
            ..Feed::default()
        }
    }

    /// The build has `f` open for writing.
    pub fn writing(self: &Arc<Feed>, f: &File) -> Option<Writing> {
        let id = Stamp::of(&f.metadata().ok()?).id;
        *self.writing.lock().unwrap().entry(id).or_default() += 1;
        Some(Writing {
            feed: self.clone(),
            id,
        })
    }

    /// `to` is a new hard link of `from`.
    pub fn linked(&self, from: Vec<u8>, to: Vec<u8>) {
        if self.events.lock().unwrap().is_none() {
            return;
        }
        let mut links = self.links.lock().unwrap();
        if links.len() >= MAX {
            links.clear();
        }
        links.entry(from.clone()).or_default().insert(to.clone());
        links.entry(to).or_default().insert(from);
    }

    /// `rel` and every path linked to it, directly or not; none when they are more than [`NAMES`].
    fn names(&self, rel: &[u8]) -> Option<BTreeSet<Vec<u8>>> {
        let links = self.links.lock().unwrap();
        let (mut names, mut next) = (BTreeSet::from([rel.to_vec()]), vec![rel.to_vec()]);
        while let Some(rel) = next.pop() {
            for n in links.get(&rel).into_iter().flatten() {
                if names.insert(n.clone()) {
                    next.push(n.clone());
                }
                if names.len() > NAMES {
                    return None;
                }
            }
        }
        Some(names)
    }

    pub fn push(&self, e: Event) {
        if let Some(events) = &mut *self.events.lock().unwrap() {
            if events.len() == MAX {
                *events = vec![Event::Lost];
            }
            events.push(e);
        }
    }
}

/// A file linked to more names goes at the end: each link would have all of them opened again.
const NAMES: usize = 8;

/// How often a wait for the kernel looks whether to stop.
const POLL: Duration = Duration::from_millis(50);

/// What a [`Feed`] got, for the upper layer at `upper` that the build sees at `mount`.
pub struct Fed {
    feed: Arc<Feed>,
    upper: PathBuf,
    mount: PathBuf,
    /// Calls [`write_back`], on its own and never joined: a call on the mount may hang until the
    /// unmount. None once it did not answer before the stop.
    pages: Option<CopyThread>,
    /// What each file was when it settled, since the last look at the events.
    settled: HashMap<Vec<u8>, Stamp>,
}

impl Fed {
    pub fn new(feed: Arc<Feed>, upper: PathBuf, mount: PathBuf) -> io::Result<Fed> {
        let pages = Some(CopyThread::new("acola-pages")?);
        Ok(Fed {
            feed,
            upper,
            mount,
            pages,
            settled: HashMap::new(),
        })
    }
}

impl Fed {
    fn at<'r>(&self, rel: &'r [u8]) -> HostFile<'r> {
        HostFile::new(&self.upper, rel)
    }

    fn stamp(&self, rel: &[u8]) -> io::Result<Stamp> {
        Ok(Stamp::of(&self.at(rel).meta()?))
    }

    /// Whether the build has the file `rel` open for writing.
    pub(crate) fn open(&self, rel: &[u8]) -> bool {
        (self.stamp(rel)).is_ok_and(|s| self.feed.writing.lock().unwrap().contains_key(&s.id))
    }

    /// The paths in the mount of the file `rel`: the kernel keeps pages for each name. None unless
    /// the names the build linked are all it has; and, without `links`, when it has others.
    fn same_file(&self, rel: &[u8], links: bool) -> Option<Vec<PathBuf>> {
        let stat = |rel: &[u8]| self.at(rel).meta().ok();
        let m = stat(rel)?;
        if m.nlink() == 1 {
            return Some(vec![self.mount.join(path_of(rel))]);
        }
        let names = self.feed.names(rel).filter(|_| links)?;
        // Two paths may be one name: by the case or, beyond ASCII, the form of their letters.
        let mut seen = HashSet::new();
        let whole = names.len() as u64 == m.nlink()
            && names.iter().all(|n| {
                let (dir, name) = split_path(n);
                let dir = self.at(dir).meta();
                stat(n).is_some_and(|o| (o.dev(), o.ino()) == (m.dev(), m.ino()))
                    && name.is_ascii()
                    && dir.is_ok_and(|d| seen.insert((d.dev(), d.ino(), name.to_ascii_lowercase())))
            });
        whole.then(|| names.iter().map(|n| self.mount.join(path_of(n))).collect())
    }
}

/// Has the kernel write the pages of `p` changed through a mapping: macOS keeps them after the
/// last close and unmapping, when the file system has long heard of the release.
fn write_back(p: &Path) -> io::Result<()> {
    let f = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    let m = f.metadata()?;
    let len = m.len() as usize;
    if !m.is_file() || len == 0 {
        return Ok(());
    }
    // SAFETY: a new shared mapping of an open file, never read, unmapped here.
    unsafe {
        let (prot, flags) = (libc::PROT_READ, libc::MAP_SHARED);
        let at = libc::mmap(std::ptr::null_mut(), len, prot, flags, f.as_raw_fd(), 0);
        if at == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let r = crate::platform::cvt(libc::msync(at, len, libc::MS_SYNC));
        libc::munmap(at, len);
        r.map(drop)
    }
}

impl Drop for Fed {
    fn drop(&mut self) {
        *self.feed.events.lock().unwrap() = None;
    }
}

impl Watcher for Fed {
    /// Everything is watched from the start.
    fn watch(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }

    /// Only a directory that moved has files without an event at their path: nothing for the
    /// root, which the queue lists first.
    fn list(&mut self, dir: &[u8]) -> io::Result<Vec<(Vec<u8>, bool)>> {
        if dir.is_empty() {
            return Ok(Vec::new());
        }
        let at = self.at(dir);
        if !at.meta()?.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        (fs::read_dir(at.path())?)
            .map(|e| {
                let e = e?;
                Ok((e.file_name().into_vec(), e.file_type()?.is_dir()))
            })
            .filter(|e| !(e.as_ref()).is_ok_and(|(name, _)| name.starts_with(UNION_TEMP)))
            .collect()
    }

    fn changed(&mut self, rel: &[u8]) -> io::Result<i64> {
        Ok(self.stamp(rel)?.ctime)
    }

    /// Not asked: one still open is looked at again when it is due.
    fn at_rest(&mut self, _: &[u8]) -> bool {
        true
    }

    /// Changed since, pages of it may be in the kernel again.
    fn busy(&self, rel: &[u8]) -> bool {
        self.open(rel) || self.stamp(rel).ok().as_ref() != self.settled.get(rel)
    }

    fn events(&mut self) -> Vec<Event> {
        self.settled.clear();
        let mut events = self.feed.events.lock().unwrap();
        events.as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn settle(&mut self, rel: &[u8], links: bool, stop: &dyn Fn() -> bool) -> Result<u64, Offer> {
        let stamp = self.stamp(rel)?;
        // Moved, linked or listed while the build still writes it.
        if self.open(rel) {
            return Err(Offer::Again);
        }
        let pages = self.pages.as_ref().ok_or(Offer::Left)?;
        let files = self.same_file(rel, links).ok_or(Offer::Left)?;
        let (tell, done) = channel();
        let all = files.clone();
        pages.spawn(Box::new(move || {
            let _ = tell.send(files.iter().all(|f| write_back(f).is_ok()));
        }));
        loop {
            match done.recv_timeout(POLL) {
                // Linked or moved meanwhile, it may have a name not opened.
                Ok(done) if !done || self.same_file(rel, links).as_ref() != Some(&all) => {
                    return Err(Offer::Left);
                }
                // The write-back itself changes it: then the next one finds nothing to write.
                Ok(_) if self.open(rel) || self.stamp(rel)? != stamp => return Err(Offer::Again),
                Ok(_) => {
                    self.settled.insert(rel.to_vec(), stamp);
                    return Ok(stamp.size.max(1));
                }
                Err(RecvTimeoutError::Timeout) if !stop() => {}
                Err(_) => break,
            }
        }
        self.pages = None;
        Err(Offer::Left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(n: usize) -> Event {
        Event::File(n.to_string().into_bytes())
    }

    fn fed(feed: &Arc<Feed>, upper: &Path) -> Fed {
        Fed::new(feed.clone(), upper.into(), upper.into()).unwrap()
    }

    #[test]
    fn a_file_settles_unless_the_mount_does_not_answer() {
        let t = tempfile::tempdir().unwrap();
        let mut w = fed(&Arc::default(), t.path());
        std::fs::write(t.path().join("f"), "x").unwrap();
        std::fs::write(t.path().join("empty"), "").unwrap();
        assert!(
            w.settle(b"f", true, &|| false).is_ok() && w.settle(b"empty", true, &|| false).is_ok()
        );
        assert!(w.settle(b"none", true, &|| false).is_err());
        // A thread that does not answer, as on a mount that hangs.
        let (_hang, hung) = channel::<()>();
        let pages = w.pages.as_ref().unwrap();
        pages.spawn(Box::new(move || {
            let _ = hung.recv();
        }));
        assert!(w.settle(b"f", true, &|| true).is_err());
        assert!(w.settle(b"f", true, &|| false).is_err());
    }

    #[test]
    fn a_hard_link_settles_by_all_its_names() {
        let t = tempfile::tempdir().unwrap();
        let (upper, mount) = (t.path().join("upper"), t.path().join("mount"));
        fs::create_dir(&upper).unwrap();
        fs::write(upper.join("a"), "x").unwrap();
        fs::hard_link(upper.join("a"), upper.join("b")).unwrap();
        fs::hard_link(upper.join("b"), upper.join("c")).unwrap();
        let feed = Arc::new(Feed::open());
        let w = Fed::new(feed.clone(), upper.clone(), mount.clone()).unwrap();
        let link = |a: &str, b: &str| feed.linked(a.into(), b.into());
        link("a", "b");
        assert_eq!(w.same_file(b"b", true), None, "c is not known");
        link("b", "c");
        let all = Some(["a", "b", "c"].map(|n| mount.join(n)).to_vec());
        assert_eq!(w.same_file(b"a", true), all);
        assert_eq!(w.same_file(b"c", true), all);
        assert_eq!(w.same_file(b"a", false), None);

        for n in 3..=NAMES {
            let (n, known) = (format!("l{n}"), w.same_file(b"a", true).is_some());
            assert!(known);
            fs::hard_link(upper.join("a"), upper.join(&n)).unwrap();
            link("a", &n);
        }
        assert_eq!(w.same_file(b"a", true), None, "too many");
    }

    #[test]
    fn a_hard_link_that_changes_meanwhile_does_not_settle() {
        let t = tempfile::tempdir().unwrap();
        let feed = Arc::new(Feed::open());
        let mut w = fed(&feed, t.path());
        let at = |n: &str| t.path().join(n);
        fs::write(at("a"), "x").unwrap();
        fs::hard_link(at("a"), at("b")).unwrap();
        feed.linked(b"a".to_vec(), b"b".to_vec());
        assert!(w.settle(b"a", true, &|| false).is_ok());
        let (from, to, new) = (at("b"), at("c"), at("b"));
        // Runs before the names are opened.
        w.pages.as_ref().unwrap().spawn(Box::new(move || {
            std::thread::sleep(POLL);
            fs::rename(from, to).unwrap();
            fs::write(new, "other").unwrap();
        }));
        assert!(w.settle(b"a", true, &|| false).is_err());
        assert!(w.settle(b"b", true, &|| false).is_ok(), "another file");
    }

    #[test]
    fn a_file_open_for_writing_waits_for_its_close() {
        let t = tempfile::tempdir().unwrap();
        let feed = Arc::new(Feed::open());
        let mut w = fed(&feed, t.path());
        let at = |n: &str| t.path().join(n);
        let f = File::create(at("part")).unwrap();
        let (one, two) = (feed.writing(&f), feed.writing(&f));
        // Under any name.
        fs::hard_link(at("part"), at("link")).unwrap();
        fs::rename(at("part"), at("whole")).unwrap();
        fs::remove_file(at("link")).unwrap();
        let mut settle = || w.settle(b"whole", true, &|| false);
        assert_eq!(settle(), Err(Offer::Again));
        drop(one);
        assert_eq!(settle(), Err(Offer::Again));
        drop(two);
        assert_eq!(settle(), Ok(1), "an empty file takes room too");
        assert!(!w.busy(b"whole") && !w.open(b"part"));
        fs::write(at("whole"), "again").unwrap();
        assert!(w.busy(b"whole"), "changed since it settled");
        assert_eq!(w.settle(b"whole", true, &|| false), Ok(5));
        assert!(!w.busy(b"whole"));
        assert_eq!(w.settle(b"part", true, &|| false), Err(Offer::Left));
        assert!(feed.writing.lock().unwrap().is_empty());
    }

    /// The build may put one where a directory was.
    #[test]
    fn nothing_is_looked_up_through_a_symlink() {
        let t = tempfile::tempdir().unwrap();
        let mut w = fed(&Arc::new(Feed::open()), t.path());
        fs::create_dir_all(t.path().join("e/x")).unwrap();
        fs::write(t.path().join("e/f"), "other").unwrap();
        std::os::unix::fs::symlink("e", t.path().join("d")).unwrap();
        assert_eq!(w.settle(b"e/f", true, &|| false), Ok(5));
        assert_eq!(w.settle(b"d/f", true, &|| false), Err(Offer::Left));
        assert!(w.changed(b"d/f").is_err());
        assert!(w.list(b"e/x").is_ok());
        for d in [&b"d"[..], b"d/x"] {
            assert!(w.list(d).is_err());
        }
    }

    #[test]
    fn a_name_known_by_two_paths_counts_once() {
        let t = tempfile::tempdir().unwrap();
        let feed = Arc::new(Feed::open());
        let w = fed(&feed, t.path());
        let at = |n: &str| t.path().join(n);
        fs::create_dir(at("e")).unwrap();
        fs::write(at("e/x"), "x").unwrap();
        fs::hard_link(at("e/x"), at("y")).unwrap();
        fs::hard_link(at("e/x"), at("unknown")).unwrap();
        std::os::unix::fs::symlink("e", at("d")).unwrap();
        for n in ["e/x", "d/x"] {
            feed.linked(n.into(), b"y".to_vec());
        }
        assert_eq!(w.same_file(b"y", true), None);
        // By the case, where the volume ignores it.
        fs::write(at("Name"), "x").unwrap();
        fs::hard_link(at("Name"), at("unknown2")).unwrap();
        feed.linked(b"Name".to_vec(), b"name".to_vec());
        assert_eq!(w.same_file(b"Name", true), None);
        fs::write(at("é"), "x").unwrap();
        fs::hard_link(at("é"), at("z")).unwrap();
        feed.linked("é".into(), b"z".to_vec());
        assert_eq!(w.same_file(b"z", true), None);
    }

    #[test]
    fn a_full_feed_has_lost_events() {
        let feed = Arc::new(Feed::open());
        let mut w = fed(&feed, Path::new(""));
        (0..MAX).for_each(|n| feed.push(file(n)));
        assert_eq!(w.events().len(), MAX);
        (0..=MAX).for_each(|n| feed.push(file(n)));
        assert_eq!(w.events(), [Event::Lost, file(MAX)]);
        assert!(w.events().is_empty());
    }

    #[test]
    fn nothing_is_kept_without_a_watcher() {
        let feed = Arc::new(Feed::open());
        feed.push(file(1));
        let w = fed(&feed, Path::new(""));
        drop(w);
        feed.push(file(2));
        assert!(feed.events.lock().unwrap().is_none());
        let off = Feed::default();
        off.push(file(1));
        assert!(off.events.lock().unwrap().is_none());
    }

    #[test]
    fn a_moved_directory_is_listed_without_the_unions_own_files() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("d");
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("f"), "x").unwrap();
        std::fs::write(d.join(path_of(&[UNION_TEMP, b"1"].concat())), "").unwrap();
        let mut w = fed(&Arc::default(), t.path());
        let mut got = w.list(b"d").unwrap();
        got.sort();
        assert_eq!(got, [(b"f".to_vec(), false), (b"sub".to_vec(), true)]);
        assert!(w.list(b"").unwrap().is_empty());
        assert!(w.changed(b"d/f").unwrap() > 0);
        assert!(w.changed(b"d/none").is_err());
    }
}
