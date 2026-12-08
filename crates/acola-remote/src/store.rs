//! Content store (design.md D10): file content in RAM only, in 256 KiB chunks (a small file is
//! one chunk), evicted least recently used first above a cap.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// A file up to this size moves whole; larger files move in chunks of this size (D1).
pub use acola_proto::CHUNK;

/// The default cap: min(25% of RAM, 4 GiB), at least 64 MiB.
pub fn default_cap() -> u64 {
    let ram = physical_ram().unwrap_or(4 << 30);
    (ram / 4).clamp(64 << 20, 4 << 30)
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
    tick: u64,
    /// Pushed (D12) and not read yet.
    pushed: bool,
}

/// Why [`Store::insert_pushed`] refused a push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The chunk is there already, at that version.
    Held,
    /// It does not fit in half the store.
    Full,
}

pub struct Store {
    chunks: HashMap<Key, Chunk>,
    /// Use order: tick → key.
    lru: BTreeMap<u64, Key>,
    tick: u64,
    bytes: u64,
    cap: u64,
    pub evicted: u64,
    /// Pushed chunks read for the first time.
    pub pushed_read: u64,
}

impl Store {
    pub fn new(cap: u64) -> Store {
        Store {
            chunks: HashMap::new(),
            lru: BTreeMap::new(),
            tick: 0,
            bytes: 0,
            cap,
            evicted: 0,
            pushed_read: 0,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// The chunk at `version`, marked used.
    pub fn get(&mut self, key: Key, version: u64) -> Option<Arc<[u8]>> {
        let c = self.chunks.get_mut(&key)?;
        if c.version != version {
            return None;
        }
        if std::mem::take(&mut c.pushed) {
            self.pushed_read += 1;
        }
        self.tick += 1;
        self.lru.remove(&c.tick);
        c.tick = self.tick;
        self.lru.insert(self.tick, key);
        Some(c.bytes.clone())
    }

    pub fn contains(&self, key: Key, version: u64) -> bool {
        self.chunks.get(&key).is_some_and(|c| c.version == version)
    }

    pub fn insert(&mut self, key: Key, version: u64, bytes: Arc<[u8]>) {
        self.put(key, version, bytes, false);
    }

    /// Inserts pushed bytes unless the chunk is there already or they do not fit without
    /// evicting and leaving the store at most half full; copies them only once they are taken.
    pub fn insert_pushed(&mut self, key: Key, version: u64, bytes: &[u8]) -> Result<(), Refused> {
        if self.contains(key, version) {
            return Err(Refused::Held);
        }
        if self.bytes + bytes.len() as u64 > self.cap / 2 {
            return Err(Refused::Full);
        }
        self.put(key, version, bytes.into(), true);
        Ok(())
    }

    fn put(&mut self, key: Key, version: u64, bytes: Arc<[u8]>, pushed: bool) {
        self.remove(key);
        self.tick += 1;
        self.bytes += bytes.len() as u64;
        self.lru.insert(self.tick, key);
        self.chunks.insert(
            key,
            Chunk {
                bytes,
                version,
                tick: self.tick,
                pushed,
            },
        );
        while self.bytes > self.cap {
            let Some((_, oldest)) = self.lru.pop_first() else {
                break;
            };
            if let Some(c) = self.chunks.remove(&oldest) {
                self.bytes -= c.bytes.len() as u64;
                self.evicted += 1;
            }
        }
    }

    pub fn remove(&mut self, key: Key) {
        if let Some(c) = self.chunks.remove(&key) {
            self.lru.remove(&c.tick);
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
    fn pushed_chunks_fill_half_and_count_their_first_read() {
        let mut s = Store::new(300);
        let b = bytes(100);
        assert_eq!(s.insert_pushed((1, 0), 1, &b), Ok(()));
        assert_eq!(s.insert_pushed((1, 0), 1, &b), Err(Refused::Held));
        assert_eq!(s.insert_pushed((2, 0), 1, &b), Err(Refused::Full));
        s.get((1, 0), 1);
        s.get((1, 0), 1);
        assert_eq!((s.pushed_read, s.evicted), (1, 0));
    }
}
