//! The entries of git's index (gitformat-index), for the agent's view of it (change git-index)
//! and the executable bits of a Windows client (change windows-client W4).

use std::ops::Range;

pub const HEADER: usize = 12;
/// An entry's fields before the object id: ctime, mtime (seconds and nanoseconds), device,
/// inode, mode, uid, gid and size, 4 bytes each.
pub const STAT: usize = 40;
const MODE: usize = 24;
/// Two more bytes of flags follow (version 3 and later).
pub const EXTENDED: u16 = 0x4000;
const NAME_MASK: u16 = 0x0fff;
/// No file has a longer path: Linux's PATH_MAX.
pub const PATH_LEN: usize = 4096;

pub fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

/// Where an entry starts. Its path is the one before it without its last `strip` bytes, then
/// the bytes at `suffix`.
pub struct Entry {
    pub at: usize,
    strip: usize,
    suffix: Range<usize>,
}

impl Entry {
    /// Turns the path of the entry before into this one's.
    pub fn path(&self, bytes: &[u8], path: &mut Vec<u8>) {
        path.truncate(path.len() - self.strip);
        path.extend_from_slice(&bytes[self.suffix.clone()]);
    }
}

/// The entries of an index without its checksum, whose object ids have `id` bytes; `None` for a
/// form this does not know whole. `sparse`: also an index that has directories for what is not
/// checked out.
pub fn entries(b: &[u8], id: usize, sparse: bool) -> Option<Vec<Entry>> {
    if b.len() < HEADER || !b.starts_with(b"DIRC") {
        return None;
    }
    let version = be32(b, 4);
    if !(2..=4).contains(&version) {
        return None;
    }
    let fixed = STAT + id + 2;
    let count = be32(b, 8) as usize;
    if count > b.len() / fixed {
        return None;
    }
    let mut entries = Vec::with_capacity(count);
    let mut at = HEADER;
    // The length of the path before.
    let mut before = 0;
    for _ in 0..count {
        let e = b.get(at..)?;
        let flags = u16::from_be_bytes([*e.get(fixed - 2)?, *e.get(fixed - 1)?]);
        let extended = flags & EXTENDED != 0;
        if extended && version == 2 {
            return None;
        }
        let mut name = fixed + if extended { 2 } else { 0 };
        let strip = if version == 4 {
            let (strip, n) = varint(e.get(name..)?)?;
            name += n;
            strip
        } else {
            before
        };
        let suffix = e.get(name..)?.iter().position(|&b| b == 0)?;
        let len = before.checked_sub(strip)? + suffix;
        if !(1..=PATH_LEN).contains(&len)
            || usize::from(flags & NAME_MASK) != len.min(usize::from(NAME_MASK))
        {
            return None;
        }
        before = len;
        let used = name + suffix;
        // Versions 2 and 3 pad with 1 to 8 NULs to a multiple of 8.
        let padded = if version == 4 {
            used + 1
        } else {
            (used + 8) & !7
        };
        if e.get(used..padded)?.iter().any(|&b| b != 0) {
            return None;
        }
        entries.push(Entry {
            at,
            strip,
            suffix: at + name..at + used,
        });
        at += padded;
    }
    // Extensions: one whose signature starts with a small letter changes what entries mean.
    while at < b.len() {
        let head = b.get(at..at + 8)?;
        if !head[0].is_ascii_uppercase() && !(sparse && head.starts_with(b"sdir")) {
            return None;
        }
        at = (at + 8).checked_add(be32(head, 4) as usize)?;
    }
    (at == b.len()).then_some(entries)
}

/// Git's offset varint, and its length.
fn varint(b: &[u8]) -> Option<(usize, usize)> {
    let mut v = 0usize;
    for (i, &c) in b.iter().enumerate() {
        v = v.checked_mul(128)?.checked_add(usize::from(c & 127))?;
        if c & 128 == 0 {
            return Some((v, i + 1));
        }
        v = v.checked_add(1)?;
    }
    None
}

/// Runs `f` with the path and mode of each entry of an index file; false for a form this does not
/// know whole. The checksum is not checked.
pub fn modes(index: &[u8], mut f: impl FnMut(&[u8], u32)) -> bool {
    // Object ids and the checksum are SHA-1, or SHA-256 in a repository that has those.
    for id in [20, 32] {
        let Some(end) = index.len().checked_sub(id) else {
            return false;
        };
        let b = &index[..end];
        if let Some(entries) = entries(b, id, true) {
            let mut path = Vec::new();
            for e in &entries {
                e.path(b, &mut path);
                f(&path, be32(b, e.at + MODE));
            }
            return true;
        }
    }
    false
}
