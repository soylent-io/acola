# Design: FUSE dispatch

## Context

The agent serves `/dev/fuse` with `fuser` 0.19 on one thread (`Session::run` with the default
`Config`) [v] (`agent.rs` at aef091c, read 2026-12-14). Most handlers defer their reply in a
callback until what they wait for has arrived (D10), so one thread does not wait on the network,
but every request passes through it. `fuser` 0.19 can run `n_threads` readers, each on a
descriptor cloned with `FUSE_DEV_IOC_CLONE` when `clone_fd` is set, Linux only [v] (`fuser`
0.19.0 `session.rs`, `mnt/mount_options.rs`, read 2026-12-14). A cloned descriptor has its own
queue of requests being processed; the kernel's input queue stays one per connection, so cloned
descriptors spread replies and wake-ups over threads, not the kernel's queueing [?] task 1.4.
Per-CPU queues in the kernel need FUSE over io_uring (D28, task 9.2).

`--stats` counts link messages, misses and store hits (D15); nothing counts FUSE requests.

## Decisions

### F1. Requests per opcode

- The FUSE adapter counts each request by opcode and the time from its arrival to its reply,
  including the time a deferred reply waits on the network. A guard taken when the request
  arrives and moved into the reply callback records on drop, so every path counts once,
  replied, failed or dropped.
- Opcodes counted: every one the adapter implements (lookup, getattr, setattr, readlink, mknod,
  mkdir, unlink, rmdir, symlink, rename, link, open, read, write, flush, release, fsync, opendir,
  readdir, readdirplus, releasedir, statfs, create) and forget, which has no reply and so no
  time; `fuser` passes a BATCH_FORGET to `forget` node by node, so forget counts nodes. The
  others get ENOSYS from `fuser`, after which the kernel stops sending most of them (getxattr,
  access); they are not counted. Counters are atomics in a fixed array, so many readers never
  share a lock for them.
- The agent sends two stats per opcode with a non-zero count in EXIT: `fuse_op <op>` (requests)
  and `fuse_op_ns <op>` (time to reply), prefixes shared with the client as `FUSE_SKIPPED` is,
  and `fuse_queues`. An older client ignores unknown names.
- Each opcode's two counters share a cache line of their own, so readers on several CPUs do not
  contend for one line.
- `--stats` prints one line, opcodes by time, largest first: `fuse: 812340 requests, 41200.0 ms
  to reply (wall 63000.0 ms, queues 2): lookup 402113 (12100.0 ms), read ...`. The wall time is the client's
  from RUN to EXIT; the time to reply is summed over requests, so with parallel requests it can
  exceed it. That ratio is task 9.6's counter. Time a request waits in the kernel's queue before
  a reader takes it, and the kernel's own work, are not in it.

### F2. Queues

- `fuse_queues` in a host's entry of `~/.config/acola/config.toml`: readers of `/dev/fuse`, 1 to
  256; 0 means one per online CPU of the build host. It is a host's property, like
  `store_size`, so `.acola` does not take it. The client refuses other values before
  connecting.
- The client sends it in LocalHello's tagged field 4, `fuse_queues`. Absent: the agent's
  default, 1, which task 1.5 kept. An older agent ignores the tag.
- The agent caps it at its online CPUs and runs that many readers with `clone_fd`; on a system
  other than Linux it uses one (`fuser` refuses more there). `--stats` gives the number used.
- Handlers already run on any thread: callbacks come from the link's thread. Every handler
  takes `Fs`'s one state mutex [v] (`fs.rs` at 242e156), so more readers overlap the reads of
  `/dev/fuse`, the replies and the wake-ups, not the handlers themselves; if queues do not
  scale in task 1.5, that mutex is the first suspect.
- Task 1.5 (2026-12-14) [v]: one queue does not saturate. Linux `defconfig` at `-j32` sent 115k
  requests/s with the agent at 43% of a CPU; with 2, 8 and 32 queues the wall time was
  117.6, 116.7, 120.2 and 124.0 s, the agent's CPU 43%, 55%, 93% and 137%, and the time to reply
  summed 40, 50, 170 and 315 s, nearly all in open and release, the handlers that take the
  mutex. curl did not change (24.6–24.8 s at `-j32`, the agent at 4%). So the default stays 1;
  more queues pay only after the handlers stop sharing one lock.
- Open, release, unlink and setattr may now be handled out of the kernel's queue order. Their
  effects on a node's counts of opens and writers commute, so the state after both is the same
  in either order [v] (`State::open`, `State::release`, read 2026-12-14).
- Each reader has its own 16 MiB request buffer in `fuser` [v] (`read_buf.rs`), touched only as
  far as requests fill it (1 MiB `max_write`).

### F3. Measurements

- Task 9.6 (1.3): each corpus project, clean build cold (no metadata cache, empty store) then
  warm, over a LAN link with `--stats`: the FUSE line, stall and wall time. READDIRPLUS works
  when lookups after a listing are few: lookups against entries listed.
- Task 9.1 (1.4): on a 2-CPU build host, `make -j$(nproc)` on curl (the corpus's
  C project built with make), FUSE requests per second of wall time, with 1 and 2 queues.
- Task 9.9 (1.5): the same on the many-core build host at `-j` = cores and = threads, with 1, 2,
  8 and one queue per CPU, and Linux `defconfig` at `-j` = threads with the same queues, since
  task 9.6 found it at ~116k requests/s where curl sends ~6k/s. Placement across NUMA nodes
  needs a build host whose CPUs span nodes.
- Task 1.7: Linux `defconfig` and `allmodconfig` over the LAN with FLUSH off (F4), against task
  9.6's runs: what a third of the hops cost in wall time.
- Every timed run goes through the benchmark session, which serializes runs on the builder VM.

### F4. No FLUSH

- Task 9.6 found open, flush and release of files already present to be 97–100% of the requests
  on the C, C++ and kernel builds (D28) [v]. The agent's FLUSH did nothing but reply: writes go
  to staging as they come (D13), and a close needs nothing more.
- FLUSH is answered ENOSYS: the kernel then sets `no_flush` for the connection and sends none
  again; it still writes back dirty pages before that check, so the writeback cache (D13) keeps
  its close-time writeback. 200 opens of one file sent 200 FLUSH before, 1 after [v].
- Open and release stay: `NO_OPEN_SUPPORT` holds for every file of the connection, and opens for
  writing need their handle (staging, the direct I/O append of D10).

## Risks / Trade-offs

- [Counting costs time in the hot path] → two relaxed atomic adds and one clock read per
  request; the clock read is the larger, ~20 ns against 5–20 µs a request (D28, est.).
- [Requests in flight on several readers reorder replies] → the kernel matches replies by
  unique id; ordering between requests was never guaranteed with deferred replies.

## Verification

- Unit tests: the meter (counts, time, a reply never sent), the stats list, the `--stats` line, the
  setting's parse and refusal, the HELLO tag, the agent's cap.
- The smoke suite on a Linux build host with `fuse_queues = 1` and `= 2`: same results.
- Tasks 1.3–1.5 are measurements on the corpus, through the benchmark session.
