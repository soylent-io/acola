//! Git's index as the build reads it (change git-index): entries that match the client's file
//! get the inode and owner the mount shows, so git finds unchanged files unchanged.

use std::ops::Range;

use aws_lc_rs::digest::{Algorithm, SHA1_FOR_LEGACY_USE_ONLY, SHA256, digest};

const HEADER: usize = 12;
/// An entry's fields before the object id: ctime, mtime (seconds and nanoseconds), device,
/// inode, mode, uid, gid and size, 4 bytes each.
const STAT: usize = 40;
const CTIME: usize = 0;
const MTIME: usize = 8;
pub(crate) const INO: usize = 20;
const UID: usize = 28;
const GID: usize = 32;
const SIZE: usize = 36;
/// Two more bytes of flags follow (version 3 and later).
const EXTENDED: u16 = 0x4000;
const NAME_MASK: u16 = 0x0fff;
/// No file has a longer path: Linux's PATH_MAX.
const PATH_LEN: usize = 4096;

pub(crate) fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}

/// A tracked file as the mount shows it, and its inode on the client.
#[derive(Debug, Clone, Copy)]
pub struct Shown {
    pub client_ino: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
}

/// Where an entry starts. Its path is the one before it without its last `strip` bytes, then
/// the bytes at `suffix`.
struct Entry {
    at: usize,
    strip: usize,
    suffix: Range<usize>,
}

/// User and group.
pub type Owner = (u32, u32);

/// An index as the build reads it.
pub struct Matched {
    pub bytes: Vec<u8>,
    /// Entries that matched.
    pub n: usize,
    /// The owner the matched entries had, if it was one.
    pub owner: Option<Owner>,
}

/// A parsed index.
pub struct Index {
    bytes: Vec<u8>,
    /// The checksum's algorithm; none: `index.skipHash` left zeros.
    sum: Option<&'static Algorithm>,
    entries: Vec<Entry>,
}

impl Index {
    /// None for a form this does not know whole: the file is served as it is.
    pub fn parse(bytes: Vec<u8>) -> Option<Index> {
        let mut unsummed = None;
        for hash in [&SHA1_FOR_LEGACY_USE_ONLY, &SHA256] {
            let end = bytes.len().checked_sub(hash.output_len())?;
            let (b, sum) = bytes.split_at(end);
            let skipped = sum.iter().all(|&b| b == 0);
            if !skipped && digest(hash, b).as_ref() != sum {
                continue;
            }
            let Some(entries) = entries(b, hash.output_len()) else {
                continue;
            };
            if !skipped {
                let sum = Some(hash);
                return Some(Index {
                    bytes,
                    sum,
                    entries,
                });
            }
            // Without a checksum an index with no entries fits both; there is nothing to match.
            if unsummed.replace(entries).is_some() {
                return None;
            }
        }
        Some(Index {
            entries: unsummed?,
            sum: None,
            bytes,
        })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Runs `f` with each entry's path.
    pub fn each(&self, mut f: impl FnMut(&[u8])) {
        let mut path = Vec::new();
        for e in &self.entries {
            e.path(&self.bytes, &mut path);
            f(&path);
        }
    }

    /// The index with `owner` and the mount's inode in each entry that matches the file `shown`
    /// gives for its path (GI2).
    pub fn matched(self, owner: Owner, mut shown: impl FnMut(&[u8]) -> Option<Shown>) -> Matched {
        let mut client = None;
        let mut mixed = false;
        let (bytes, n) = self.rewrite(|path, e| {
            let s = shown(path).filter(|s| matches(e, s, s.client_ino))?;
            let theirs = (be32(e, UID), be32(e, GID));
            mixed |= *client.get_or_insert(theirs) != theirs;
            Some((s.ino, owner))
        });
        Matched {
            bytes,
            n,
            owner: client.filter(|_| !mixed),
        }
    }

    /// The way back (GI5): `client`'s owner and the client's inode in each entry that records
    /// the file `shown` gives as the mount shows it, with `owner`. And how many did.
    pub fn returned(
        self,
        owner: Owner,
        client: Owner,
        mut shown: impl FnMut(&[u8]) -> Option<Shown>,
    ) -> (Vec<u8>, usize) {
        self.rewrite(|path, e| {
            let s = shown(path).filter(|s| matches(e, s, s.ino))?;
            ((be32(e, UID), be32(e, GID)) == owner).then_some((s.client_ino, client))
        })
    }

    /// Sets the inode and owner `new` gives for an entry's path and fields, and the checksum;
    /// returns how many entries it gave them for.
    fn rewrite(
        mut self,
        mut new: impl FnMut(&[u8], &[u8]) -> Option<(u64, Owner)>,
    ) -> (Vec<u8>, usize) {
        let mut n = 0;
        let mut path = Vec::new();
        for e in &self.entries {
            e.path(&self.bytes, &mut path);
            let b = &mut self.bytes[e.at..e.at + STAT];
            let Some((ino, (uid, gid))) = new(&path, b) else {
                continue;
            };
            for (at, v) in [(INO, ino as u32), (UID, uid), (GID, gid)] {
                b[at..at + 4].copy_from_slice(&v.to_be_bytes());
            }
            n += 1;
        }
        if let Some(hash) = self.sum {
            let end = self.bytes.len() - hash.output_len();
            let sum = digest(hash, &self.bytes[..end]);
            self.bytes[end..].copy_from_slice(sum.as_ref());
        }
        (self.bytes, n)
    }
}

impl Entry {
    /// Turns the path of the entry before into this one's.
    fn path(&self, bytes: &[u8], path: &mut Vec<u8>) {
        path.truncate(path.len() - self.strip);
        path.extend_from_slice(&bytes[self.suffix.clone()]);
    }
}

/// The entries of an index without its checksum, whose object ids have `id` bytes.
fn entries(b: &[u8], id: usize) -> Option<Vec<Entry>> {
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
        if !head[0].is_ascii_uppercase() {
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

/// The entry records the file as it is on the client now, with the inode `ino`.
fn matches(e: &[u8], s: &Shown, ino: u64) -> bool {
    let time = |at: usize, ns: i64| {
        be32(e, at) == ns.div_euclid(1_000_000_000) as u32
            && matches!(be32(e, at + 4), n if n == 0 || n == ns.rem_euclid(1_000_000_000) as u32)
    };
    time(CTIME, s.ctime)
        && time(MTIME, s.mtime)
        && be32(e, INO) == ino as u32
        && be32(e, SIZE) == s.size as u32
}

#[cfg(test)]
pub(crate) mod tests {
    use acola_proto::fuzz::Rng;
    use std::os::unix::fs::MetadataExt;

    use super::*;
    use crate::git::test_server::{git, has};

    const SHA1_LEN: usize = 20;
    /// An entry up to its path, version 2 with SHA-1.
    const FIXED: usize = STAT + SHA1_LEN + 2;

    pub(crate) const T: i64 = 1_700_000_000_000_000_007;

    /// An index as git writes it: entries of (path, inode, size), all with the times `T`.
    pub(crate) fn index(entries: &[(&str, u32, u32)], ext: &[u8]) -> Vec<u8> {
        let mut b = b"DIRC\0\0\0\x02".to_vec();
        b.extend((entries.len() as u32).to_be_bytes());
        for &(path, ino, size) in entries {
            for _ in 0..2 {
                b.extend(((T / 1_000_000_000) as u32).to_be_bytes());
                b.extend(((T % 1_000_000_000) as u32).to_be_bytes());
            }
            for v in [9, ino, 0o100644, 501, 20, size] {
                b.extend(v.to_be_bytes());
            }
            b.extend([0xab; 20]);
            b.extend((path.len().min(0xfff) as u16).to_be_bytes());
            b.extend(path.as_bytes());
            b.resize(b.len() + 8 - (FIXED + path.len()) % 8, 0);
        }
        b.extend(ext);
        sign(&mut b, &SHA1_FOR_LEGACY_USE_ONLY);
        b
    }

    fn sign(b: &mut Vec<u8>, hash: &'static Algorithm) {
        let sum = digest(hash, b);
        b.extend(sum.as_ref());
    }

    fn paths(i: &Index) -> Vec<Vec<u8>> {
        let mut v = Vec::new();
        i.each(|p| v.push(p.to_vec()));
        v
    }

    fn shown() -> Shown {
        Shown {
            client_ino: (7 << 32) | 77,
            ino: 5,
            size: 10,
            mtime: T,
            ctime: T,
        }
    }

    fn count(bytes: &[u8], s: Shown) -> usize {
        Index::parse(bytes.to_vec())
            .unwrap()
            .matched((0, 0), |_| Some(s))
            .n
    }

    #[test]
    fn only_inode_owner_and_checksum_change() {
        let names = ["a", "dir/bb", "dir/ccc.txt", &"n".repeat(PATH_LEN)];
        let entries: Vec<_> = names.iter().map(|p| (*p, 77, 10)).collect();
        let b = index(&entries, b"TREE\0\0\0\x03abc");
        let i = Index::parse(b.clone()).unwrap();
        assert!(paths(&i).iter().eq(names.iter().map(|p| p.as_bytes())));
        let m = i.matched((3, 4), |p| (p != b"a").then(shown));
        let out = m.bytes;
        assert_eq!((m.n, m.owner, out.len()), (3, Some((501, 20)), b.len()));
        let j = Index::parse(out.clone()).expect("a valid checksum");
        for (k, &Entry { at, .. }) in j.entries.iter().enumerate() {
            let e = &out[at..];
            let want = if k == 0 { (77, 501, 20) } else { (5, 3, 4) };
            assert_eq!((be32(e, INO), be32(e, UID), be32(e, GID)), want);
        }
        let mut back = out.clone();
        for &Entry { at, .. } in &j.entries {
            back[at + INO..at + INO + 4].copy_from_slice(&b[at + INO..at + INO + 4]);
            back[at + UID..at + GID + 4].copy_from_slice(&b[at + UID..at + GID + 4]);
        }
        assert_eq!(back[..b.len() - SHA1_LEN], b[..b.len() - SHA1_LEN]);
        // GI5 undoes it whole, and changes nothing the second time.
        for from in [out, b.clone()] {
            let i = Index::parse(from).unwrap();
            assert_eq!(i.returned((3, 4), (501, 20), |_| Some(shown())).0, b);
        }
    }

    /// What the build recorded of a file that is not the client's, or under another owner,
    /// stays; owners that differ give none to go back to.
    #[test]
    fn the_way_back_leaves_other_entries() {
        let b = index(&[("a", 5, 10), ("b", 5, 11), ("c", 6, 10)], b"");
        let back = |owner| {
            let i = Index::parse(b.clone()).unwrap();
            i.returned(owner, (1, 2), |_| Some(shown()))
        };
        assert_eq!(back((0, 0)), (b.clone(), 0));
        let (out, n) = back((501, 20));
        let inos: Vec<u32> = (Index::parse(out.clone()).unwrap().entries.iter())
            .map(|e| be32(&out[e.at..], INO))
            .collect();
        assert_eq!((n, inos), (1, vec![77, 5, 6]));

        let mut b = index(&[("a", 77, 10), ("b", 77, 10)], b"");
        b[HEADER + UID + 3] ^= 1;
        b.truncate(b.len() - SHA1_LEN);
        sign(&mut b, &SHA1_FOR_LEGACY_USE_ONLY);
        let m = Index::parse(b).unwrap().matched((3, 4), |_| Some(shown()));
        assert_eq!((m.n, m.owner), (2, None));
    }

    #[test]
    fn any_difference_leaves_the_entry() {
        let b = index(&[("a", 77, 10)], b"");
        assert_eq!(count(&b, shown()), 1);
        for f in [
            |s: &mut Shown| s.client_ino += 1,
            |s: &mut Shown| s.size += 1,
            |s: &mut Shown| s.mtime += 1,
            |s: &mut Shown| s.ctime += 1,
            |s: &mut Shown| s.ctime += 1_000_000_000,
        ] {
            let mut s = shown();
            f(&mut s);
            assert_eq!(count(&b, s), 0, "{s:?}");
        }
        // Nanoseconds recorded as 0 are not compared (a git built without them).
        let mut b = b[..b.len() - SHA1_LEN].to_vec();
        for at in [CTIME + 4, MTIME + 4] {
            b[HEADER + at..HEADER + at + 4].fill(0);
        }
        sign(&mut b, &SHA1_FOR_LEGACY_USE_ONLY);
        assert_eq!(count(&b, shown()), 1);
        // Git empties the size of an entry it must read again.
        assert_eq!(count(&index(&[("a", 77, 0)], b""), shown()), 0);
    }

    #[test]
    fn unknown_forms_are_refused() {
        let good = index(&[("a", 77, 10)], b"");
        assert!(Index::parse(good.clone()).is_some());
        for n in 0..good.len() {
            assert!(Index::parse(good[..n].to_vec()).is_none(), "cut at {n}");
        }
        for at in 0..good.len() {
            let mut b = good.clone();
            b[at] ^= 1;
            assert!(Index::parse(b).is_none(), "changed at {at}");
        }
        assert!(Index::parse(index(&[], b"link\0\0\0\0")).is_none());
        assert!(Index::parse(index(&[], b"TREE\0\0\0\x09abc")).is_none());
    }

    /// Indexes git wrote, in every form: rewritten with other numbers git reads them, and with
    /// the files' own they do not change.
    #[test]
    fn every_form_git_writes() {
        if !has("git", "--version") {
            eprintln!("skipped: git missing");
            return;
        }
        for hash in [&SHA1_FOR_LEGACY_USE_ONLY, &SHA256] {
            for version in [2, 3, 4] {
                for skip in [false, true] {
                    form_git_writes(hash, version, skip);
                }
            }
        }
    }

    fn form_git_writes(hash: &'static Algorithm, version: u32, skip: bool) {
        let form = format!("{hash:?}, version {version}, skipHash {skip}");
        let format = if hash.output_len() == SHA1_LEN {
            "sha1"
        } else {
            "sha256"
        };
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        git(d, &["init", "-q", &format!("--object-format={format}")]);
        git(d, &["config", "index.skipHash", &skip.to_string()]);
        let names = ["a", "dir/one", "dir/one-more", "dir/two/x", "z"];
        std::fs::create_dir_all(d.join("dir/two")).unwrap();
        // Older than the index: git empties the size of an entry as new as that.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for n in names {
            std::fs::write(d.join(n), n).unwrap();
            let f = std::fs::File::options()
                .write(true)
                .open(d.join(n))
                .unwrap();
            f.set_modified(old).unwrap();
        }
        git(d, &["add", "."]);
        if version == 3 {
            // An extended flag: git writes version 3 only where one is set.
            git(d, &["update-index", "--skip-worktree", "dir/one"]);
        } else {
            git(
                d,
                &["update-index", "--index-version", &version.to_string()],
            );
        }
        let file = d.join(".git/index");
        let b = std::fs::read(&file).unwrap();
        assert_eq!(be32(&b, 4), version, "{form}");

        let parsed = || Index::parse(b.clone()).expect(&form);
        assert_eq!(parsed().sum.is_none(), skip, "{form}");
        assert!(
            paths(&parsed())
                .iter()
                .eq(names.iter().map(|n| n.as_bytes())),
            "{form}"
        );
        let shown = |ino: Option<u64>| {
            move |p: &[u8]| {
                let m = d.join(std::str::from_utf8(p).unwrap()).metadata().unwrap();
                Some(Shown {
                    client_ino: m.ino(),
                    ino: ino.unwrap_or(m.ino()),
                    size: m.size(),
                    mtime: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
                    ctime: m.ctime() * 1_000_000_000 + m.ctime_nsec(),
                })
            }
        };
        let m = d.join("a").metadata().unwrap();
        let same = parsed().matched((m.uid(), m.gid()), shown(None));
        assert_eq!((same.bytes, same.n), (b.clone(), names.len()), "{form}");

        let other = parsed().matched((3, 4), shown(Some(123_456_789))).bytes;
        let back = Index::parse(other.clone()).expect(&form);
        let back = back.returned((3, 4), (m.uid(), m.gid()), shown(Some(123_456_789)));
        assert_eq!(back, (b.clone(), names.len()), "{form}");
        std::fs::write(&file, &other).unwrap();
        let debug = git(d, &["ls-files", "--debug"]);
        assert_eq!(
            debug.matches("ino: 123456789").count(),
            names.len(),
            "{form}"
        );
        assert_eq!(
            debug.matches("uid: 3\tgid: 4").count(),
            names.len(),
            "{form}"
        );
        git(d, &["fsck"]);
    }

    /// An index of random entries in a random form, unsigned.
    fn random(rng: &mut Rng) -> (Vec<u8>, &'static Algorithm) {
        let hash = [&SHA1_FOR_LEGACY_USE_ONLY, &SHA256][rng.below(2)];
        let version = 2 + rng.below(3);
        let count = rng.below(6);
        let mut b = b"DIRC".to_vec();
        b.extend((version as u32).to_be_bytes());
        b.extend((count as u32).to_be_bytes());
        let mut before = 0;
        for _ in 0..count {
            let start = b.len();
            b.extend(rng.bytes(STAT + hash.output_len()));
            let extended = version > 2 && rng.below(4) == 0;
            let strip = if version == 4 {
                rng.below(before + 1)
            } else {
                before
            };
            let suffix = "x/y".repeat(1 + rng.below(60)).into_bytes();
            before = before - strip + suffix.len();
            let flags = before as u16 | if extended { EXTENDED } else { 0 };
            b.extend(flags.to_be_bytes());
            if extended {
                b.extend([0, 0]);
            }
            if version == 4 {
                if strip >= 128 {
                    b.push(((strip - 128) >> 7) as u8 | 128);
                }
                b.push((strip & 127) as u8);
            }
            b.extend(suffix);
            b.push(0);
            while version < 4 && !(b.len() - start).is_multiple_of(8) {
                b.push(0);
            }
        }
        if rng.below(2) == 0 {
            b.extend(b"TREE\0\0\0\x05");
            b.extend(rng.bytes(5));
        }
        (b, hash)
    }

    /// Mutated indexes with a right or an absent checksum, for `time`: no panic, and a rewrite
    /// parses again with the same paths.
    fn fuzz(time: std::time::Duration, seed: u64) -> (u64, u64) {
        let mut rng = Rng(seed);
        let (mut inputs, mut parsed) = (0, 0);
        let start = std::time::Instant::now();
        while start.elapsed() < time {
            for _ in 0..1000 {
                let (mut b, hash) = random(&mut rng);
                let mutations = rng.below(4);
                for _ in 0..mutations {
                    let at = rng.below(b.len());
                    match rng.below(5) {
                        0 => b[at] ^= 1 << rng.below(8),
                        1 => b[at] = [0, 1, 0x7f, 0x80, 0xff][rng.below(5)],
                        2 => b.truncate(at.max(1)),
                        3 => {
                            let n = rng.below(16);
                            b.splice(at..at, rng.bytes(n));
                        }
                        _ => {
                            let to = (at + rng.below(32)).min(b.len() - 1);
                            b.drain(at..to);
                        }
                    }
                }
                if rng.below(2) == 0 {
                    sign(&mut b, hash);
                } else {
                    b.resize(b.len() + hash.output_len(), 0);
                }
                inputs += 1;
                let Some(i) = Index::parse(b.clone()) else {
                    assert!(mutations > 0 || be32(&b, 8) == 0, "refused {b:?}");
                    continue;
                };
                parsed += 1;
                let (len, before) = (i.len(), paths(&i));
                let m = i.matched((1, 2), |_| {
                    Some(Shown {
                        client_ino: 0,
                        ino: 5,
                        size: 0,
                        mtime: 0,
                        ctime: 0,
                    })
                });
                assert!(m.n <= len && m.bytes.len() == b.len());
                assert_eq!(paths(&Index::parse(m.bytes).unwrap()), before);
            }
        }
        (inputs, parsed)
    }

    #[test]
    fn mutated_indexes_do_no_harm() {
        fuzz(std::time::Duration::from_millis(500), 1);
    }

    /// `cargo test --release -p acola-remote -- --ignored --nocapture index_fuzz`
    #[test]
    #[ignore = "runs 10 minutes"]
    fn index_fuzz() {
        let (inputs, parsed) = fuzz(std::time::Duration::from_secs(600), 7);
        println!("{inputs} inputs, {parsed} parsed");
    }
}
