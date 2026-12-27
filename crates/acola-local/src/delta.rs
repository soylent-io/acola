//! rsync's algorithm for the delta copy-back (delta-copy-back D1): the client sums the blocks of
//! its file, the agent finds those blocks at any offset of the new content with a rolling sum.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use acola_proto::DeltaPiece;

/// Outputs and client files of at least this size come back as a delta (D2): `HASH_MIN`.
pub const MIN: u64 = 1 << 20;
/// Bytes per block in a signature: 4 of rolling sum, 16 of BLAKE3.
pub const SUM_LEN: usize = 20;
const BLOCK_MIN: u64 = 700;
const BLOCK_MAX: u64 = 128 << 10;
/// Files with more blocks get no signature: it stays well inside a frame.
pub const MAX_BLOCKS: u64 = 1 << 19;
/// Literal bytes per piece at most.
pub const LITERAL_MAX: usize = 256 << 10;
/// Bytes read at once.
const READ: usize = 4 << 20;
/// Added to every byte, as rsync does, so runs of zeros still sum.
const OFFSET: u32 = 31;

/// The block size for a file of `size` bytes: about √size, a multiple of 8.
pub fn block_size(size: u64) -> u32 {
    (size.isqrt() & !7).clamp(BLOCK_MIN, BLOCK_MAX) as u32
}

/// Blocks of `block` bytes in `size`, the last one possibly shorter.
pub fn blocks(size: u64, block: u32) -> u64 {
    size.div_ceil(u64::from(block))
}

/// The rolling sum of a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rolling {
    a: u32,
    b: u32,
}

impl Rolling {
    fn new(w: &[u8]) -> Rolling {
        let n = w.len() as u32;
        let (mut a, mut b) = (0u32, 0u32);
        for (i, &x) in w.iter().enumerate() {
            let x = u32::from(x) + OFFSET;
            a = a.wrapping_add(x);
            b = b.wrapping_add((n - i as u32).wrapping_mul(x));
        }
        Rolling { a, b }
    }

    /// Moves a window of `len` bytes one byte on: `out` leaves, `inn` enters.
    fn roll(&mut self, out: u8, inn: u8, len: u32) {
        let (out, inn) = (u32::from(out), u32::from(inn));
        // OFFSET cancels here.
        self.a = self.a.wrapping_add(inn.wrapping_sub(out));
        let left = len.wrapping_mul(out + OFFSET);
        self.b = self.b.wrapping_add(self.a.wrapping_sub(left));
    }

    fn sum(self) -> u32 {
        (self.a & 0xffff) | (self.b << 16)
    }
}

/// The second bit of a rolling sum in its word of an index's filter.
fn second_bit(sum: u32) -> u64 {
    1 << (sum.wrapping_mul(0x9e37_79b1) >> 26)
}

/// Out of line: inlined, it is computed for every window.
#[cold]
#[inline(never)]
fn has_second_bit(word: u64, sum: u32) -> bool {
    word & second_bit(sum) != 0
}

fn strong(w: &[u8]) -> [u8; 16] {
    blake3::hash(w).as_bytes()[..16].try_into().unwrap()
}

fn push_sums(out: &mut Vec<u8>, w: &[u8]) {
    out.extend_from_slice(&Rolling::new(w).sum().to_le_bytes());
    out.extend_from_slice(&strong(w));
}

/// The sums of the first `size` bytes of `file` in blocks of `block`; `None` once `stopped`
/// says so. A file shorter than `size` is an error.
pub fn signature(
    file: &File,
    size: u64,
    block: u32,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Option<Vec<u8>>> {
    let block = block as usize;
    let mut sums = Vec::with_capacity(blocks(size, block as u32) as usize * SUM_LEN);
    let mut buf = vec![0; READ.div_ceil(block) * block];
    let mut at = 0u64;
    while at < size {
        if stopped() {
            return Ok(None);
        }
        let n = (size - at).min(buf.len() as u64) as usize;
        file.read_exact_at(&mut buf[..n], at)?;
        for w in buf[..n].chunks(block) {
            push_sums(&mut sums, w);
        }
        at += n as u64;
    }
    Ok(Some(sums))
}

/// A signature, checked, with its full blocks indexed by rolling sum.
pub struct Index<'a> {
    size: u64,
    block: u32,
    sums: &'a [u8],
    /// The rolling sums of the full blocks with their indices, in order.
    by_sum: Vec<(u32, u32)>,
    /// The blocks' rolling sums, two bits of one word each ([`Index::bit`], [`second_bit`]):
    /// most windows match no block and end here.
    filter: Vec<u64>,
    mask: usize,
}

impl<'a> Index<'a> {
    /// `None` when the sums do not fit a file of `size` in blocks of `block`, or `block` is
    /// out of range.
    pub fn new(size: u64, block: u32, sums: &'a [u8]) -> Option<Index<'a>> {
        if !(1..=BLOCK_MAX).contains(&u64::from(block)) {
            return None;
        }
        let n = blocks(size, block);
        if n > MAX_BLOCKS || sums.len() as u64 != n * SUM_LEN as u64 {
            return None;
        }
        let words = (n as usize * 2).next_power_of_two();
        let mut ix = Index {
            size,
            block,
            sums,
            by_sum: Vec::with_capacity(n as usize),
            filter: vec![0; words],
            mask: words * 64 - 1,
        };
        for i in 0..ix.full_blocks() {
            let sum = ix.sum(i);
            let k = ix.bit(sum);
            ix.filter[k >> 6] |= 1 << (k & 63) | second_bit(sum);
            ix.by_sum.push((sum, i as u32));
        }
        ix.by_sum.sort_unstable();
        Some(ix)
    }

    /// The first bit of a rolling sum in the filter.
    fn bit(&self, sum: u32) -> usize {
        // Brings both halves of the sum into the low bits; cheaper than a multiplication.
        (sum ^ (sum >> 11)) as usize & self.mask
    }

    /// False when no full block has this rolling sum.
    fn may_have(&self, sum: u32) -> bool {
        let k = self.bit(sum);
        let w = self.filter[k >> 6];
        w & 1 << (k & 63) != 0 && has_second_bit(w, sum)
    }

    /// Rolls `r` on until a block may match, at least once: bytes of `out` leave, those of
    /// `inn` enter. Returns the bytes moved, all of them when no block may match.
    #[inline(never)] // Inlined, its values do not fit in registers.
    fn skip(&self, r: &mut Rolling, out: &[u8], inn: &[u8]) -> usize {
        // A local copy stays in registers.
        let (mut roll, mut n) = (*r, 0);
        for (&o, &i) in out.iter().zip(inn) {
            roll.roll(o, i, self.block);
            n += 1;
            if self.may_have(roll.sum()) {
                break;
            }
        }
        *r = roll;
        n
    }

    fn full_blocks(&self) -> u64 {
        self.size / u64::from(self.block)
    }

    fn sum(&self, i: u64) -> u32 {
        let at = i as usize * SUM_LEN;
        u32::from_le_bytes(self.sums[at..at + 4].try_into().unwrap())
    }

    fn strong(&self, i: u64) -> &[u8] {
        let at = i as usize * SUM_LEN + 4;
        &self.sums[at..at + 16]
    }

    /// The full block whose content `w` is, preferring `next`.
    fn find(&self, w: &[u8], sum: u32, next: u64) -> Option<u64> {
        if !self.may_have(sum) {
            return None;
        }
        let from = self.by_sum.partition_point(|&(s, _)| s < sum);
        let same = &self.by_sum[from..];
        let to = same.partition_point(|&(s, _)| s == sum);
        if to == 0 {
            return None;
        }
        let h = strong(w);
        let hit = |i: u64| self.strong(i) == h;
        if next < self.full_blocks() && self.sum(next) == sum && hit(next) {
            return Some(next);
        }
        same[..to].iter().map(|&(_, i)| i.into()).find(|&i| hit(i))
    }

    /// The short last block, if the file has one: its index and length.
    fn tail(&self) -> Option<(u64, usize)> {
        let r = (self.size % u64::from(self.block)) as usize;
        (r > 0).then(|| (self.full_blocks(), r))
    }
}

/// What a scan finds: bytes the client lacks, or a block of its file.
#[derive(Debug, PartialEq, Eq)]
pub enum Piece<'b> {
    Literal(&'b [u8]),
    Block(u64),
}

/// The new content: a file and its size, read in windows.
struct Window<'f> {
    file: &'f File,
    size: u64,
    buf: Vec<u8>,
    /// File offset of `buf[0]`.
    start: u64,
}

impl Window<'_> {
    /// Where the bytes read so far end.
    fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }

    /// Makes `[keep, end)` readable, dropping what is before `keep`.
    fn cover(&mut self, keep: u64, end: u64) -> io::Result<()> {
        if end <= self.end() {
            return Ok(());
        }
        self.buf.drain(..(keep - self.start) as usize);
        self.start = keep;
        let have = self.end();
        let want = (end.max(have + READ as u64)).min(self.size);
        let old = self.buf.len();
        self.buf.resize(old + (want - have) as usize, 0);
        self.file.read_exact_at(&mut self.buf[old..], have)
    }

    fn at(&self, from: u64, to: u64) -> &[u8] {
        &self.buf[(from - self.start) as usize..(to - self.start) as usize]
    }
}

/// Scans the first `size` bytes of `file` against `ix`, giving each piece to `emit` in order;
/// `emit` answers false to stop. Literals come in pieces of at most [`LITERAL_MAX`] bytes.
/// True when the scan reached the end.
pub fn scan(
    ix: &Index<'_>,
    file: &File,
    size: u64,
    emit: &mut dyn FnMut(Piece<'_>) -> bool,
) -> io::Result<bool> {
    let bs = u64::from(ix.block);
    let mut w = Window {
        file,
        size,
        buf: Vec::new(),
        start: 0,
    };
    // Literal bytes start at `lit`; the window at `pos`.
    let (mut lit, mut pos, mut next) = (0u64, 0u64, 0u64);
    let flush = |w: &Window<'_>, from: u64, to: u64, emit: &mut dyn FnMut(Piece<'_>) -> bool| {
        let mut at = from;
        while at < to {
            let end = to.min(at + LITERAL_MAX as u64);
            if !emit(Piece::Literal(w.at(at, end))) {
                return false;
            }
            at = end;
        }
        true
    };
    'scan: while pos + bs <= size {
        w.cover(lit, pos + bs)?;
        let mut roll = Rolling::new(w.at(pos, pos + bs));
        loop {
            let win = w.at(pos, pos + bs);
            if let Some(b) = ix.find(win, roll.sum(), next) {
                if !flush(&w, lit, pos, emit) || !emit(Piece::Block(b)) {
                    return Ok(false);
                }
                pos += bs;
                (lit, next) = (pos, b + 1);
                continue 'scan;
            }
            if pos + bs >= size {
                break 'scan;
            }
            if pos - lit >= LITERAL_MAX as u64 {
                if !flush(&w, lit, pos, emit) {
                    return Ok(false);
                }
                lit = pos;
            }
            w.cover(lit, pos + bs + 1)?;
            let n = (w.end() - (pos + bs)).min(lit + LITERAL_MAX as u64 - pos);
            let (out, inn) = (w.at(pos, pos + n), w.at(pos + bs, pos + bs + n));
            pos += ix.skip(&mut roll, out, inn) as u64;
        }
    }
    w.cover(lit, size)?;
    // The client file's short last block, at the end of the content.
    let mut end = size;
    if let Some((b, r)) = ix.tail()
        && size - lit >= r as u64
    {
        let t = w.at(size - r as u64, size);
        if Rolling::new(t).sum() == ix.sum(b) && strong(t) == ix.strong(b) {
            end = size - r as u64;
        }
    }
    if !flush(&w, lit, end, emit) {
        return Ok(false);
    }
    Ok(end == size || emit(Piece::Block(ix.full_blocks())))
}

/// A piece of DELTA, owned: literal bytes, then `blocks` blocks of the base from `block` on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Part {
    pub literal: Vec<u8>,
    pub block: u64,
    pub blocks: u64,
}

impl Part {
    /// The part as DELTA carries it.
    pub fn piece(&self) -> DeltaPiece<'_> {
        DeltaPiece {
            literal: &self.literal,
            block: self.block,
            blocks: self.blocks,
        }
    }
}

impl From<&DeltaPiece<'_>> for Part {
    fn from(p: &DeltaPiece<'_>) -> Part {
        Part {
            literal: p.literal.to_vec(),
            block: p.block,
            blocks: p.blocks,
        }
    }
}

/// Adds a piece of a scan to `parts`, joined to the last part where it can be.
pub fn add(parts: &mut Vec<Part>, piece: Piece<'_>) {
    match (piece, parts.last_mut()) {
        (Piece::Block(i), Some(l)) if l.blocks == 0 => (l.block, l.blocks) = (i, 1),
        (Piece::Block(i), Some(l)) if l.block + l.blocks == i => l.blocks += 1,
        (Piece::Block(i), _) => parts.push(Part {
            literal: Vec::new(),
            block: i,
            blocks: 1,
        }),
        (Piece::Literal(b), _) => parts.push(Part {
            literal: b.to_vec(),
            ..Part::default()
        }),
    }
}

/// Where block `i` of a file of `size` in blocks of `block` is: offset and length; `None` past
/// the end.
pub fn block_at(size: u64, block: u32, i: u64) -> Option<(u64, u64)> {
    span(size, block, i, 1)
}

/// Where `n` blocks from block `first` are, as [`block_at`]: `None` unless all are in the file.
pub fn span(size: u64, block: u32, first: u64, n: u64) -> Option<(u64, u64)> {
    let at = first.checked_mul(u64::from(block))?;
    let end = first.checked_add(n)?.checked_mul(u64::from(block))?;
    (n > 0 && at < size && end - u64::from(block) < size).then(|| (at, end.min(size) - at))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn bytes(n: usize, seed: u64) -> Vec<u8> {
        acola_proto::fuzz::Rng(seed).bytes(n)
    }

    fn file(b: &[u8]) -> File {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(b).unwrap();
        f
    }

    fn sums(old: &[u8], block: u32) -> Vec<u8> {
        signature(&file(old), old.len() as u64, block, &|| false)
            .unwrap()
            .unwrap()
    }

    /// The delta of `new` against `old`: the rebuilt content and its literal bytes.
    fn delta(old: &[u8], new: &[u8], block: u32) -> (Vec<u8>, usize) {
        let sums = sums(old, block);
        let ix = Index::new(old.len() as u64, block, &sums).unwrap();
        let (mut out, mut lit) = (Vec::new(), 0);
        let done = scan(&ix, &file(new), new.len() as u64, &mut |p| {
            match p {
                Piece::Literal(b) => {
                    assert!(!b.is_empty() && b.len() <= LITERAL_MAX);
                    lit += b.len();
                    out.extend_from_slice(b);
                }
                Piece::Block(i) => {
                    let (at, len) = block_at(old.len() as u64, block, i).unwrap();
                    out.extend_from_slice(&old[at as usize..(at + len) as usize]);
                }
            }
            true
        })
        .unwrap();
        assert!(done);
        (out, lit)
    }

    #[test]
    fn parts_join_runs_of_blocks() {
        let mut parts = Vec::new();
        for p in [
            Piece::Block(3),
            Piece::Block(4),
            Piece::Literal(b"ab"),
            Piece::Block(9),
            Piece::Block(10),
            Piece::Block(2),
            Piece::Literal(b"c"),
        ] {
            add(&mut parts, p);
        }
        let part = |l: &[u8], block, blocks| Part {
            literal: l.to_vec(),
            block,
            blocks,
        };
        assert_eq!(
            parts,
            [
                part(b"", 3, 2),
                part(b"ab", 9, 2),
                part(b"", 2, 1),
                part(b"c", 0, 0)
            ]
        );
    }

    #[test]
    fn block_sizes() {
        assert_eq!(block_size(0), 700);
        assert_eq!(block_size(1 << 20), 1024);
        assert_eq!(block_size(146_000_000), 12_080);
        assert_eq!(block_size(1 << 40), 128 << 10);
        assert_eq!(block_size(2_000_000) % 8, 0);
    }

    #[test]
    fn rolling_matches_a_fresh_sum() {
        let b = bytes(5000, 3);
        let n = 700;
        let mut r = Rolling::new(&b[..n]);
        for i in 0..b.len() - n {
            r.roll(b[i], b[i + n], n as u32);
            assert_eq!(r, Rolling::new(&b[i + 1..i + 1 + n]), "at {i}");
        }
    }

    #[test]
    fn same_content_is_all_blocks() {
        let old = bytes(1 << 20, 1);
        let (out, lit) = delta(&old, &old, 1024);
        assert_eq!((out, lit), (old, 0));
    }

    #[test]
    fn a_block_inserted_and_one_removed() {
        let old = bytes(2 << 20, 1);
        let mut new = old.clone();
        new.splice(1 << 20..1 << 20, bytes(4096, 9));
        new.drain(300_000..300_000 + 5000);
        let b = block_size(old.len() as u64);
        let (out, lit) = delta(&old, &new, b);
        assert_eq!(out, new);
        // The inserted bytes and about a block around each edit.
        assert!(lit <= 4096 + 4 * b as usize, "{lit}");
    }

    #[test]
    fn first_byte_changed() {
        let old = bytes(2 << 20, 1);
        let mut new = old.clone();
        new[0] ^= 1;
        let b = block_size(old.len() as u64);
        let (out, lit) = delta(&old, &new, b);
        assert_eq!(out, new);
        assert_eq!(lit, b as usize);
    }

    #[test]
    fn short_last_block_and_short_tails() {
        let old = bytes(1_000_003, 1);
        let b = 1000;
        for new in [
            old.clone(),
            old[..old.len() - 1].to_vec(),
            [&old[..], b"more"].concat(),
            [b"head", &old[..]].concat(),
            old[..500].to_vec(),
            Vec::new(),
        ] {
            let (out, _) = delta(&old, &new, b);
            assert_eq!(out, new, "len {}", new.len());
        }
        // The short last block is found at the end.
        let (_, lit) = delta(&old, &[b"head", &old[..]].concat(), b);
        assert_eq!(lit, 4);
    }

    #[test]
    fn unrelated_content_is_literal_in_bounded_pieces() {
        let old = bytes(1 << 20, 1);
        let new = bytes(3 << 20, 2);
        let (out, lit) = delta(&old, &new, 1024);
        assert_eq!((out.len(), lit), (new.len(), new.len()));
        assert_eq!(out, new);
    }

    #[test]
    fn repeated_blocks_stay_in_order() {
        // Every block alike: a match prefers the block after the last one.
        let old = vec![7u8; 64 * 1000];
        let mut blocks = Vec::new();
        let ix_sums = sums(&old, 1000);
        let ix = Index::new(old.len() as u64, 1000, &ix_sums).unwrap();
        scan(&ix, &file(&old), old.len() as u64, &mut |p| {
            if let Piece::Block(i) = p {
                blocks.push(i);
            }
            true
        })
        .unwrap();
        assert_eq!(blocks, (0..64).collect::<Vec<_>>());
    }

    #[test]
    fn finds_what_a_plain_search_finds() {
        // Few byte values and short blocks: equal blocks and equal sums of unlike windows.
        const B: usize = 8;
        let few = |n, seed| -> Vec<u8> { bytes(n, seed).iter().map(|b| b & 1).collect() };
        for seed in 0..20 {
            let old = few(400, seed);
            let mut new = few(3000, seed + 100);
            new.extend_from_slice(&old[..200]);
            new.extend_from_slice(&old[210..]);

            // The index of each block found, and each literal byte.
            let blocks = old.as_chunks::<B>().0;
            let (mut want, mut pos, mut next) = (Vec::new(), 0, 0);
            while pos + B <= new.len() {
                let same = |b: &[u8; B]| b == &new[pos..pos + B];
                let found = if blocks.get(next).is_some_and(same) {
                    Some(next)
                } else {
                    blocks.iter().position(same)
                };
                if let Some(i) = found {
                    want.push(Ok(i as u64));
                    (pos, next) = (pos + B, i + 1);
                } else {
                    want.push(Err(new[pos]));
                    pos += 1;
                }
            }
            want.extend(new[pos..].iter().map(|&b| Err(b)));

            let sums = sums(&old, B as u32);
            let ix = Index::new(old.len() as u64, B as u32, &sums).unwrap();
            let mut got = Vec::new();
            scan(&ix, &file(&new), new.len() as u64, &mut |p| {
                match p {
                    Piece::Block(i) => got.push(Ok(i)),
                    Piece::Literal(l) => got.extend(l.iter().map(|&b| Err(b))),
                }
                true
            })
            .unwrap();
            assert_eq!(got, want, "seed {seed}");
        }
    }

    #[test]
    fn a_stopped_scan_says_so() {
        let old = bytes(1 << 20, 1);
        let sums = sums(&old, 1024);
        let ix = Index::new(old.len() as u64, 1024, &sums).unwrap();
        let done = scan(&ix, &file(&old), old.len() as u64, &mut |_| false).unwrap();
        assert!(!done);
        assert!(
            signature(&file(&old), old.len() as u64, 1024, &|| true)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn bad_signatures_are_refused() {
        let sums = vec![0; 2 * SUM_LEN];
        assert!(Index::new(2000, 1000, &sums).is_some());
        assert!(Index::new(2001, 1000, &sums).is_none());
        assert!(Index::new(2000, 0, &sums).is_none());
        assert!(Index::new(2000, u32::MAX, &sums[..SUM_LEN]).is_none());
        assert!(Index::new(2000, 1000, &sums[1..]).is_none());
    }

    #[test]
    fn short_files_and_reads() {
        // The new file is shorter than the size given: an error, not a panic.
        let old = bytes(10_000, 1);
        let sums = sums(&old, 1000);
        let ix = Index::new(old.len() as u64, 1000, &sums).unwrap();
        assert!(scan(&ix, &file(&old[..5000]), 10_000, &mut |_| true).is_err());
        assert!(signature(&file(&old[..5000]), 10_000, 1000, &|| false).is_err());
        assert_eq!(block_at(10_000, 1000, 9), Some((9000, 1000)));
        assert_eq!(block_at(10_001, 1000, 10), Some((10_000, 1)));
        assert_eq!(block_at(10_000, 1000, 10), None);
        assert_eq!(block_at(10_000, 1000, u64::MAX), None);
        assert_eq!(span(10_001, 1000, 9, 2), Some((9000, 1001)));
        assert_eq!(span(10_001, 1000, 9, 3), None);
        assert_eq!(span(10_001, 1000, 9, 0), None);
        assert_eq!(span(10_001, 1000, u64::MAX - 1, 3), None);
    }
}
