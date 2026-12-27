# Design: delta copy-back

## Context

- [v] Every copy-back goes through one path: the agent journals CLOSE_WRITE, with the output's
  BLAKE3 hash when it has at least `HASH_MIN` = 1 MiB, waits for the client's answer in APPLIED's
  `hashed` list, and sends WDATA only after `have = false` (native-protocol D13; `fs.rs`
  `upload_step`, `apply.rs` `take_content`; read 2026-12-21). The overlay mode's copy-back
  writes through the same file system (`replay.rs` `write_file`).
- [v] The client writes WDATA to a temporary file next to the target and renames it over the
  target once all of it is there (`apply.rs`), so the old file stays readable until then.
- [v] An incremental build of a Swift package (19 steps, the build itself 121 s) took 10 min 18 s
  in total over the WAN link while another build of the same tree's sibling worktree ran; most of
  it was the copy-back of the relinked 146 MB test binary (reported by the session that ran it,
  2026-12-21; no `--stats`).
- [v] A delta sends 0.2% to 15% of the bytes of the large outputs an incremental build
  changes; a relinked executable alone 36% (task 1.1, Measurements).

## D1. The algorithm

- rsync's: the client splits its file into blocks of size b and sends, per block, a weak rolling
  checksum (32 bits) and a strong hash (BLAKE3, truncated). The agent slides a window of b bytes
  over the new file one byte at a time, updating the weak checksum in constant time; on a weak
  match it checks the strong hash, and on a match emits a reference to that block and jumps
  ahead b bytes. Bytes between matches go as literals.
- Inserted or removed bytes: the window finds the blocks after an insertion at their new
  offsets, so an insertion costs its own bytes plus up to about one block around each edge. A
  scheme that compares blocks at fixed offsets loses every block after the first insertion.
- What it does not find: content changed throughout, such as absolute addresses that a linker
  rewrites in every block. Task 1.1 measures how often outputs are like that.
- Block size as rsync's: about √size, rounded to a multiple of 8, between 700 B and 128 KiB. A
  146 MB file gets about 12 KiB blocks, about 12,000 of them, a signature of about 240 KB with
  4-byte weak and 16-byte strong sums: 0.16% of the file, sent toward the build host.
- The whole-file BLAKE3 from CLOSE_WRITE checks the result; the truncated strong sums only need
  to make a false match unlikely, and a false match costs a whole upload, not a wrong file.

## D2. When a delta is used

- rsync has no size threshold: over a network it always sends a delta when the destination
  exists (whole files only for local copies or with `--whole-file`).
- acola uses a delta only for outputs of at least `HASH_MIN` that replace a regular file of at
  least `HASH_MIN` on the client. Those already wait one round trip for the hash answer, which
  now carries the signature, so the delta adds no round trip. Below `HASH_MIN` a delta would add
  one: on the WAN link (110 ms, about 6 MB/s) a round trip costs as much time as sending about
  0.66 MB, so most such files gain nothing.
- The base is the file at the output's path when the client answers: the target of an in-place
  rewrite, or the file a new output's name replaces. An output written under a temporary name
  and renamed later has no base unless a file already has that name. [v] Linkers and archivers
  that write under a temporary name rename it within 7 ms of its close, inside `UPLOAD_DELAY`
  (100 ms), so the applier already has the final name when CLOSE_WRITE arrives; GNU ld and ar
  unlink the old file and create a new one, whose base is gone in plain mode (task 1.1).
- The link-rate rule, as for compression (native-protocol D6): a delta only when the link is
  slower than the agent can compute it. The agent's scan runs at 370 to 410 MB/s per
  core in the worst case on a Linux build host (task 1.2), so the delta is used below
  `DELTA_MAX_RATE` = 185 MB/s of link rate (the pacer's estimate, as for the codec rule): a WAN
  link gets deltas, a LAN link whole files.

## D3. Protocol

- HELLO gains a feature flag; a delta is used only when both sides offer it.
- APPLIED's `hashed` answer with `have = false` gains an optional signature: block size, block
  count, then the weak and strong sums. Without a signature the agent sends WDATA as now.
- The agent then sends the delta as DELTA frames in the upload class U4: a sequence of copies
  (block index, block count) and literals (bytes, compressed per frame as WDATA is, D6). The
  copies refer to the signature's blocks, so the agent needs nothing else from the client.
- The client writes the new file into its temporary file from its base and the literals, then
  checks the whole-file hash. On a mismatch, or when the base changed since the signature (its
  size, mtime or ctime differ), it answers with a refetch for that content, and the agent sends
  the whole file as WDATA.

- As built (2026-12-25):
  - Feature bit `DELTA` = `1 << 8`. The agent asks for a signature with CLOSE_WRITE's tagged
    field 1 `delta`, set only under `DELTA` and below `DELTA_MAX_RATE`; a client that may build
    on a file answers with SIGNATURE (local → remote `0x38`, class C4, optional) in place of
    the `hashed` answer, else with `have = false` as before. Without the field a client sends
    no signature, so neither side needs the other's link rate.
  - SIGNATURE: content, the client file's size and block size, and 20 bytes of sums per
    block. DELTA (remote → local `0x48`, U4, optional): content, the offset of its first
    piece, and pieces of literal bytes followed by a run of blocks. Each frame carries its
    offset, so frames on several lanes may arrive in any order.
  - DELTA_END (local → remote `0x39`, C0, optional) ends every signature once: the file was
    built and matched its hash, it was dropped (the build removed it), or `refetch`. The agent
    keeps the upload until then, so the session does not end while a refetch may come; after
    a refetch, DELTA frames still on the way are ignored and WDATA fills an emptied
    temporary file.

## D4. Where the work runs

- The client reads its base once for the signature and once for the copies. As built, both
  run on the applier's thread, where the `keep_same` hash of D13 already runs (the applier has
  no pool); the signature reads at about 1.4 GB/s on the older Intel Mac (task 1.2), and the
  base stays open from the signature to the end of the delta.
- The agent computes the delta off the upload thread, so other files keep moving while a large
  one is scanned. The staged file or the upper layer's copy is read once. As built: one
  `acola-delta` thread scans in arrival order and queues frames while the upload class holds
  less than 2 MiB, so a scan never runs far ahead of the link.

## Alternatives

- Fixed-offset block hashes: simpler, but an insertion loses everything after it (D1).
- A base on the build host: the agent keeps the client's last version of each large output and
  sends a delta without a signature. Saves the signature, but keeps a second copy of every large
  output on the host, and the kernel overlay rewrites files in place, so the agent cannot keep
  the old one. Not now.
- Content-defined chunks with an index on both sides (casync, FastCDC): finds content across
  files and renames, such as the same binary in sibling worktrees, but needs a chunk store on
  both sides. Worth a look if task 1.1 finds that renamed outputs dominate.

## Measurements

### Task 1.1: bytes a delta sends (2026-12-25)

Pairs of consecutive outputs on the development host (Ubuntu 26.04, 16 vCPUs), each pair
after a one-line change of an error message, compared with
`rsync -I --no-whole-file --stats NEW OLD-COPY` (rsync 3.5.2, its block size of about √size);
every reconstruction matched the new file. Outputs of 1 MiB or more that the build changed:

| Project (change) | Outputs changed | Whole | Literal (delta) | Share |
|---|---|---|---|---|
| Swift package, debug tests cross-built for macOS (a source of the main module) | 9 | 696.7 MB | 103.2 MB | 14.8% |
| — its three relinked executables, test binary included | 3 | 261.6 MB | 93.9 MB | 35.9% |
| — their DWARF in the dSYM bundles | 3 | 422.5 MB | 7.2 MB | 1.7% |
| — the test bundle (`*.xctest`, what its `.acola` brings back) | 2 | 264.7 MB | 39.4 MB | 14.9% |
| Rust workspace, `cargo test --no-run` (a source of a mid-level crate) | 8 | 401.8 MB | 18.2 MB | 4.5% |
| — its test binaries | 4 | 317.2 MB | 17.9 MB | 5.6% |
| — its rlibs and rmeta | 4 | 84.5 MB | 0.3 MB | 0.4% |
| C project, Debug, static library and program (one library source) | 2 | 17.0 MB | 0.04 MB | 0.2% |

- The C project's objects stay below 1 MiB; only the archive and the program qualify.
- Files the build writes under new names (Rust's incremental session directories, 248 MB)
  have no base and are not counted; they stay on the host with `!target/`.
- Temporary names, from `strace -f` of the second build: every output of 1 MiB or more written
  under a temporary name (rustc's and lld's `*.tmpXXXX`, rustc's `temp-archive`, SwiftPM's
  `.dat.nosync*`; 9 in the Rust build, 5 in the Swift build) was renamed over its final name at
  most 6.7 ms after its last close. GNU ld and ar (the C project) unlink the old file and create
  a new one: in the overlay mode and for pulled files the copy-back writes into the client's
  file, so the base stays; in plain mode the UNLINK reaches the client first and the file comes
  back whole.

### Task 1.2: speed (2026-12-25)

A throwaway program with D1's algorithm (block size √size, 4-byte rolling sum, BLAKE3 truncated
to 16 bytes), on 256 MiB of random data, one core:

| Machine | BLAKE3 whole | Signature | Scan, no block matches | Scan, all match | One byte inserted |
|---|---|---|---|---|---|
| Development host (16 vCPUs of the many-core host) | 5.8 GB/s | 2.0 GB/s | 470 MB/s | 1.95 GB/s | 1.9 GB/s |
| Older Intel Mac client | 2.4 GB/s | 1.4 GB/s | 200 MB/s | 1.35 GB/s | 1.0 GB/s |

- No 2-CPU build host is available now: that row is open; the rate is per core, so a second
  core does not change it.
- `DELTA_MAX_RATE` was 100 MB/s, half of the slowest worst-case scan measured: on a WAN link
  (about 6 MB/s) the scan of a 146 MB file takes at most 0.7 s of the 24 s its whole upload
  takes; on the LAN link (about 1 GB/s) whole files go.

The shipped code (`acola_local::delta`, 26.12.7, release build, static on Linux), 2026-12-27, same
data, block size 16 KiB, one thread, medians of 7 (Mac: 5, with other programs running):

| Machine | BLAKE3 whole | Signature | Scan, no block matches | Scan, all match | One byte inserted |
|---|---|---|---|---|---|
| Many-core Linux build host (32 CPUs) | 3.5 GB/s | 1.4 GB/s | 45 MB/s | 1.28 GB/s | 1.28 GB/s |
| The same, pinned to 2 CPUs (an approximation of a 2-CPU host) | 3.5 GB/s | 1.4 GB/s | 45 MB/s | 1.29 GB/s | 1.28 GB/s |
| Older Intel Mac client | 1.8 GB/s | 1.2 GB/s | 34 MB/s | 1.08 GB/s | 1.03 GB/s |

- `DELTA_MAX_RATE` = 100 MB/s did not fit this scan: with no matching block it was about 10
  times slower than the throwaway program's, and slower than the link from 45 MB/s up.

The faster scan, 2026-12-27, against 26.12.8's in the same runs: `cargo run --release -p acola-local
--example delta_speed`, which adds a case of mostly zero bits without a match ("sparse"). One
thread; medians, as ranges over 3 runs of 7 rounds (Mac: 2 of 3, with other programs running). The
Linux host now has 16 CPUs, so its rows do not compare with the table above.

| Machine, file | Scan | Signature | No match | Sparse | All match | One byte inserted |
|---|---|---|---|---|---|---|
| Linux build host, 256 MiB | before | 1.12 GB/s | 45 MB/s | 45 MB/s | 1.04 GB/s | 1.04 GB/s |
| the same | after | 1.12 GB/s | 409–410 MB/s | 418–419 MB/s | 1.05–1.06 GB/s | 1.05–1.06 GB/s |
| the same, pinned to 2 CPUs (1 run) | after | 0.80 GB/s | 406 MB/s | 417 MB/s | 1.03 GB/s | 1.03 GB/s |
| the same, 1 GiB (1 run of 5 rounds) | after | 1.14 GB/s | 370 MB/s | 372 MB/s | 1.08 GB/s | 1.08 GB/s |
| Older Intel Mac client, 256 MiB | before | 0.97–0.99 GB/s | 20–23 MB/s | 21–22 MB/s | 0.84–0.86 GB/s | 0.71–0.80 GB/s |
| the same | after | 0.83–0.97 GB/s | 145–157 MB/s | 133–167 MB/s | 0.79–0.89 GB/s | 0.80–0.96 GB/s |

- [v] Both scans give the same pieces in every case at 256 MiB, by a hash of them.
- [v] Cause, from a profile on the Mac: 95% of the time was in the scan's own loop, most of it in
  two binary searches for the 1 window in 16 that passed the bitmap. Now the filter has two bits
  per block in one word, with at least 128 bits of filter per block, and the bytes between two
  candidates are rolled over in a loop on plain slices.
- `DELTA_MAX_RATE` = 185 MB/s: half of the slowest worst case on a build host, the 1 GiB file's
  370 MB/s (a larger file has a larger filter). At that link rate a scan without a match takes at
  most half as long as sending the file.
- The older Mac's worst case was 133 MB/s while busy: as a build host on a link of 133 to
  185 MB/s, it could scan such a file slower than the link sends it.

### Task 2.4: smoke suite (2026-12-25)

From the older Intel Mac client to the development host over the WAN link: 0 failed, 0
skipped. The new check rewrote the first byte of a 2 MiB file on the host; it came back as a
delta of 1448 literal bytes and matched the build's file.

### Task 3.1: an incremental build over a WAN link (2026-12-25)

The corpus's Rust workspace after a one-line change, client VM to builder VM over a link shaped to
100 ms and 48 Mbit/s each way, overlay mode, medians of 3 rounds: copy-back takes 13.2 s instead of
26.12.6's 74.1 s (dev) and 3.7 s instead of 15.4 s (release), wall 656.0 instead of 718.0 s and
638.9 instead of 650.4 s. 22 and 18 files came as deltas, none was fetched again, and every output
matched the host's hash. The client sent 3.35 MB and 1.24 MB of signatures and other pushed data.
The builds themselves take 631–642 s on both, most of it serial waits for file data. The table is
in `tests/bench/BENCHMARKS-32cpu.md`.
