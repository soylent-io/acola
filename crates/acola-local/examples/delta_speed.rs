//! Speed of the delta copy-back's signature and scan (delta-copy-back task 1.2), one thread:
//! `cargo run --release -p acola-local --example delta_speed [MiB [ROUNDS [CASE]]]`.
//! Prints the median and the best rate per case, and a hash of the pieces to compare results by.

use std::fs::File;
use std::io::{self, Write};
use std::time::Instant;

use acola_local::delta::{self, Index, Piece};
use acola_proto::fuzz::Rng;

fn file(b: &[u8]) -> io::Result<File> {
    let mut f = tempfile::tempfile()?;
    f.write_all(b)?;
    Ok(f)
}

/// The median and the best rate of `rounds` runs of `f` over `len` bytes.
fn rate(len: usize, rounds: usize, mut f: impl FnMut()) -> String {
    let mut secs: Vec<f64> = (0..rounds)
        .map(|_| {
            let t = Instant::now();
            f();
            t.elapsed().as_secs_f64()
        })
        .collect();
    secs.sort_by(f64::total_cmp);
    let mb = |s: f64| len as f64 / 1e6 / s;
    format!(
        "{:>5.0} MB/s, best {:>5.0}",
        mb(secs[rounds / 2]),
        mb(secs[0])
    )
}

fn main() -> io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let num = |i: usize, d: usize| args.get(i).map_or(d, |a| a.parse().expect("a number"));
    let (len, rounds) = (num(0, 256) << 20, num(1, 7).max(1));
    let wanted = |name: &str| args.get(2).is_none_or(|c| c == name);

    let old = Rng(1).bytes(len);
    let base = file(&old)?;
    let size = len as u64;
    let block = delta::block_size(size);
    let sign = || delta::signature(&base, size, block, &|| false).map(Option::unwrap);
    let sums = sign()?;
    println!("{} MiB, blocks of {block}, {rounds} rounds", len >> 20);
    if wanted("signature") {
        let r = rate(len, rounds, || drop(sign().unwrap()));
        println!("{:<10} {r}", "signature");
    }

    let ix = Index::new(size, block, &sums).unwrap();
    for name in ["no-match", "sparse", "all-match", "inserted"] {
        if !wanted(name) {
            continue;
        }
        let mut new = old.clone();
        match name {
            "no-match" => new = Rng(2).bytes(len),
            // Mostly zero bits: rolling sums less spread than those of random bytes.
            "sparse" => {
                new = Rng(3).bytes(len);
                for (x, y) in new.iter_mut().zip(Rng(4).bytes(len)) {
                    *x &= y & (*x >> 4);
                }
            }
            "inserted" => new.insert(len / 2, 7),
            _ => {}
        }
        let (f, n) = (file(&new)?, new.len() as u64);
        let r = rate(new.len(), rounds, || {
            assert!(delta::scan(&ix, &f, n, &mut |_| true).unwrap());
        });
        let (mut h, mut literal) = (blake3::Hasher::new(), 0);
        delta::scan(&ix, &f, n, &mut |p| {
            match p {
                Piece::Literal(b) => {
                    literal += b.len();
                    h.update(&(b.len() as u64).to_le_bytes()).update(b);
                }
                Piece::Block(i) => {
                    h.update(&(!i).to_le_bytes());
                }
            }
            true
        })?;
        let h = &h.finalize().to_hex()[..16];
        println!("{name:<10} {r}, {literal} literal bytes, pieces {h}");
    }
    Ok(())
}
