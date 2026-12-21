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
- [?] How much of a relinked binary, an object file or an archive the rsync algorithm finds in
  its previous version (task 1.1).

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
  and renamed later has no base unless a file already has that name. [?] How many large outputs
  are written under a temporary name (task 1.1).
- The link-rate rule, as for compression (native-protocol D6): a delta only when the link is
  slower than the agent can compute it. At several hundred MB/s per core for the rolling
  checksum (task 1.2 measures it), a LAN or faster link gets whole files.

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

## D4. Where the work runs

- The client reads its base once for the signature and once for the copies, on the applier's
  thread pool, off the thread that applies journal operations (as hashing is now, D13).
- The agent computes the delta off the upload thread, so other files keep moving while a large
  one is scanned. The staged file or the upper layer's copy is read once.

## Alternatives

- Fixed-offset block hashes: simpler, but an insertion loses everything after it (D1).
- A base on the build host: the agent keeps the client's last version of each large output and
  sends a delta without a signature. Saves the signature, but keeps a second copy of every large
  output on the host, and the kernel overlay rewrites files in place, so the agent cannot keep
  the old one. Not now.
- Content-defined chunks with an index on both sides (casync, FastCDC): finds content across
  files and renames, such as the same binary in sibling worktrees, but needs a chunk store on
  both sides. Worth a look if task 1.1 finds that renamed outputs dominate.
