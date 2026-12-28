//! Content store (design.md D10): file content in RAM only, in 256 KiB chunks (a small file is
//! one chunk), evicted least recently used first above a cap.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use acola_proto::MIN_STORE;

/// A file up to this size moves whole; larger files move in chunks of this size (D1).
pub use acola_proto::CHUNK;

/// The cap: the client's `asked` (its `store_size` setting) up to half of RAM, else min(25% of
/// RAM, 4 GiB); at least [`MIN_STORE`] either way.
pub fn cap(asked: Option<u64>) -> u64 {
    cap_for(asked, physical_ram().unwrap_or(4 << 30))
}

fn cap_for(asked: Option<u64>, ram: u64) -> u64 {
    asked
        .map_or((ram / 4).min(4 << 30), |a| a.min(ram / 2))
        .max(MIN_STORE)
}

fn physical_ram() -> Option<u64> {
    // SAFETY: sysconf has no preconditions.
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    (pages > 0 && size > 0).then(|| pages as u64 * size as u64)
}

/// A chunk's key: the file's inode on the build host and the chunk's index.
pub type Key = (u64, u64);

struct Chunk {
    bytes: Arc<[u8]>,
    /// The file's version (D3) the bytes were read at.
    version: u64,
    /// Its key in `unread` or `lru`.
    tick: u64,
}

/// Why [`Store::insert_pushed`] refused a push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The chunk is there already, at that version.
    Held,
    /// It does not fit without evicting.
    Full,
}

pub struct Store {
    chunks: HashMap<Key, Chunk>,
    /// Pushed chunks (D12) not read yet, by arrival: evicted before `lru`'s.
    unread: BTreeMap<u64, Key>,
    /// The other chunks in use order: tick → key. A chunk is in one of the two.
    lru: BTreeMap<u64, Key>,
    tick: u64,
    bytes: u64,
    cap: u64,
    pub evicted: u64,
    /// Pushed chunks read for the first time.
    pub pushed_read: u64,
    /// Pushed chunks evicted before their first read.
    pub pushed_evicted: u64,
}

impl Store {
    pub fn new(cap: u64) -> Store {
        Store {
            chunks: HashMap::new(),
            lru: BTreeMap::new(),
            unread: BTreeMap::new(),
            tick: 0,
            bytes: 0,
            cap,
            evicted: 0,
            pushed_read: 0,
            pushed_evicted: 0,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn cap(&self) -> u64 {
        self.cap
    }

    /// The chunk at `version`, marked used.
    pub fn get(&mut self, key: Key, version: u64) -> Option<Arc<[u8]>> {
        let c = self.chunks.get_mut(&key)?;
        if c.version != version {
            return None;
        }
        if self.unread.remove(&c.tick).is_some() {
            self.pushed_read += 1;
        } else {
            self.lru.remove(&c.tick);
        }
        self.tick += 1;
        c.tick = self.tick;
        self.lru.insert(self.tick, key);
        Some(c.bytes.clone())
    }

    pub fn contains(&self, key: Key, version: u64) -> bool {
        self.chunks.get(&key).is_some_and(|c| c.version == version)
    }

    /// Keeps `bytes` unless a newer version of the chunk is there (versions are ctimes): a reply
    /// may arrive after a newer one on another lane.
    pub fn insert(&mut self, key: Key, version: u64, bytes: Arc<[u8]>) {
        if !self.newer(key, version) {
            self.put(key, version, bytes, false);
        }
    }

    fn newer(&self, key: Key, version: u64) -> bool {
        self.chunks.get(&key).is_some_and(|c| c.version > version)
    }

    /// Inserts pushed bytes unless the chunk is there already or they do not fit without
    /// evicting; copies them only once they are taken.
    pub fn insert_pushed(&mut self, key: Key, version: u64, bytes: &[u8]) -> Result<(), Refused> {
        if self.contains(key, version) || self.newer(key, version) {
            return Err(Refused::Held);
        }
        if self.bytes + bytes.len() as u64 > self.cap {
            return Err(Refused::Full);
        }
        self.put(key, version, bytes.into(), true);
        Ok(())
    }

    fn put(&mut self, key: Key, version: u64, bytes: Arc<[u8]>, pushed: bool) {
        self.remove(key);
        self.tick += 1;
        self.bytes += bytes.len() as u64;
        if pushed {
            &mut self.unread
        } else {
            &mut self.lru
        }
        .insert(self.tick, key);
        self.chunks.insert(
            key,
            Chunk {
                bytes,
                version,
                tick: self.tick,
            },
        );
        while self.bytes > self.cap {
            let Some(((_, oldest), unread)) = (self.unread.pop_first().map(|e| (e, true)))
                .or_else(|| self.lru.pop_first().map(|e| (e, false)))
            else {
                break;
            };
            if let Some(c) = self.chunks.remove(&oldest) {
                self.bytes -= c.bytes.len() as u64;
                self.evicted += 1;
                self.pushed_evicted += u64::from(unread);
            }
        }
    }

    /// Drops the chunks of `ino`, a file of `size` bytes, that are not of `version`.
    pub fn drop_other_versions(&mut self, ino: u64, size: u64, version: u64) {
        for c in 0..size.div_ceil(CHUNK).max(1) {
            if !self.contains((ino, c), version) {
                self.remove((ino, c));
            }
        }
    }

    pub fn remove(&mut self, key: Key) {
        if let Some(c) = self.chunks.remove(&key) {
            if self.unread.remove(&c.tick).is_none() {
                self.lru.remove(&c.tick);
            }
            self.bytes -= c.bytes.len() as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(n: usize) -> Arc<[u8]> {
        vec![7u8; n].into()
    }

    #[test]
    fn evicts_least_recently_used_above_the_cap() {
        let mut s = Store::new(300);
        s.insert((1, 0), 1, bytes(100));
        s.insert((2, 0), 1, bytes(100));
        s.insert((3, 0), 1, bytes(100));
        assert!(s.get((1, 0), 1).is_some()); // 2 is now the oldest
        s.insert((4, 0), 1, bytes(100));
        assert!(!s.contains((2, 0), 1));
        assert!(s.contains((1, 0), 1) && s.contains((3, 0), 1) && s.contains((4, 0), 1));
        assert_eq!((s.bytes(), s.evicted), (300, 1));
    }

    #[test]
    fn another_version_is_a_miss() {
        let mut s = Store::new(1000);
        s.insert((1, 0), 5, bytes(10));
        assert!(s.get((1, 0), 6).is_none());
        s.insert((1, 0), 6, bytes(20));
        assert_eq!(s.get((1, 0), 6).unwrap().len(), 20);
        assert_eq!(s.bytes(), 20);
    }

    #[test]
    fn pushed_chunks_fill_the_store_and_count_their_first_read() {
        let mut s = Store::new(200);
        let b = bytes(100);
        assert_eq!(s.insert_pushed((1, 0), 1, &b), Ok(()));
        assert_eq!(s.insert_pushed((1, 0), 1, &b), Err(Refused::Held));
        assert_eq!(s.insert_pushed((2, 0), 1, &b), Ok(()));
        assert_eq!(s.insert_pushed((3, 0), 1, &b), Err(Refused::Full));
        s.get((1, 0), 1);
        s.get((1, 0), 1);
        assert_eq!((s.bytes(), s.pushed_read, s.evicted), (200, 1, 0));
    }

    #[test]
    fn a_read_evicts_unread_pushes_first_oldest_first() {
        let mut s = Store::new(400);
        s.insert((1, 0), 1, bytes(100)); // read, least recently used
        s.insert_pushed((2, 0), 1, &bytes(100)).unwrap();
        s.insert_pushed((3, 0), 1, &bytes(100)).unwrap();
        s.insert_pushed((4, 0), 1, &bytes(100)).unwrap();
        s.get((2, 0), 1); // read: an ordinary chunk from now on
        s.insert((5, 0), 1, bytes(100));
        assert!(!s.contains((3, 0), 1));
        s.insert((6, 0), 1, bytes(100));
        assert!(!s.contains((4, 0), 1));
        assert_eq!((s.pushed_evicted, s.evicted), (2, 2));
        // No unread push left: least recently used, the read 1 before the read push 2.
        s.insert((7, 0), 1, bytes(100));
        assert!(!s.contains((1, 0), 1) && s.contains((2, 0), 1));
        assert_eq!((s.pushed_evicted, s.evicted, s.bytes()), (2, 3, 400));
    }

    #[test]
    fn a_replaced_or_removed_push_leaves_the_unread_order() {
        let mut s = Store::new(200);
        s.insert_pushed((1, 0), 1, &bytes(100)).unwrap();
        s.insert((1, 0), 2, bytes(100)); // a newer version read on demand
        s.insert_pushed((2, 0), 1, &bytes(100)).unwrap();
        s.remove((2, 0));
        s.insert((3, 0), 1, bytes(100));
        s.insert((4, 0), 1, bytes(100));
        assert!(!s.contains((1, 0), 2));
        assert_eq!((s.pushed_evicted, s.evicted), (0, 1));
    }

    #[test]
    fn the_cap_follows_the_setting_within_its_bounds() {
        let ram = 64 << 30;
        assert_eq!(cap_for(None, ram), 4 << 30);
        assert_eq!(cap_for(None, 1 << 30), 256 << 20);
        assert_eq!(cap_for(None, 128 << 20), MIN_STORE);
        assert_eq!(cap_for(Some(16 << 30), ram), 16 << 30);
        assert_eq!(cap_for(Some(48 << 30), ram), 32 << 30);
        assert_eq!(cap_for(Some(1 << 20), ram), MIN_STORE);
    }
}
