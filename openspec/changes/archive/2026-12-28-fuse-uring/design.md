# Design: FUSE over io_uring

## Context

- The kernel (6.14+, `CONFIG_FUSE_IO_URING`) offers `FUSE_OVER_IO_URING` at INIT only while the
  `fuse` module's `enable_uring` is set, which needs root [v] (the development host, kernel 7.0:
  built in, off by default). The server then registers entries with `IORING_OP_URING_CMD` on an
  SQE128 ring, for every possible CPU's queue; the kernel puts a request into an entry and the
  reply goes back into it with `COMMIT_AND_FETCH`. FORGET, INTERRUPT and notifications stay on
  `/dev/fuse`.
- Registering needs no capability: inside the agent script's user namespace, 1 and 2 rings
  served a build [v] (2026-12-15).
- The fork [v] (github.com/Skory/fuser at 842615a, 2026-12-03): `fuser` 0.19.0 with the
  transport behind the `io-uring` feature, `Config::io_uring`, `io_uring_rings` (default:
  `n_threads`), `io_uring_queue_depth` (default 8) and `Session::io_uring_rings()`; it falls back
  to `/dev/fuse` with a warning where the kernel offers no rings. Its pull requests are not in
  `fuser` (issue #380).

## Decisions

### U1. The fork, pinned

- The fork by full git revision, with `io-uring`; D14's rule. Its code was reviewed before
  adoption (task 1.2).
- Compiled out (the maintainer, 2026-12-15): crates.io refuses to publish a crate with a git
  dependency, even an optional one. The workspace depends on `fuser` 0.19 from crates.io; the
  fork's line stays commented in the workspace `Cargo.toml`, and the agent's io_uring code is
  behind the `acola_fuse_uring` cfg, off by default. To build an agent with it: swap in the
  fork's line and build with `RUSTFLAGS='--cfg acola_fuse_uring'`. Without the cfg, the agent
  serves `/dev/fuse` only. When a `fuser` release has the transport, the cfg goes.
- Its API is used as it is: acola sets `Config::io_uring` and keeps `io_uring_rings` at its
  default, so a session has as many rings as `/dev/fuse` readers (`fuse_queues`), and reads the
  count back for `--stats`.

### U2. Always where offered

- An agent built with the transport (U1) asks for rings in every session; no setting. First a host setting `fuse_uring`,
  off by default until task 1.3's measurement; dropped by the maintainer on 2026-12-15 after it
  (no wall-time change, a third of the time to reply).
- Where the kernel offers no rings, the session runs over `/dev/fuse` and `--stats` gives no
  rings, so a build never fails for it. Other systems than Linux never ask: `fuser` refuses
  io_uring there.
- Accepted with it: U4's hang when the kernel refuses a ring's registration after INIT now
  reaches every Linux host with `enable_uring` set that runs an agent built with the transport,
  not only those that opted in.

### U3. Memory

- Each ring reserves an entry buffer of `max_write` (1 MiB) per queue entry: possible CPUs ×
  depth 8 entries, reserved with `MAP_NORESERVE` and resident only as replies touch it. The
  development host has 64 possible CPUs: 512 MiB reserved, resident as used.

### U4. Review of the fork (task 1.2)

Read 2026-12-15 (`src/uring/`, the io_uring parts of `session.rs`, `reply.rs`, `request.rs`,
`mount_options.rs` at 842615a). No unsound `unsafe` and no path that corrupts data was found:
- Sound: entry memory is unmapped only once the kernel holds no entry, and a late reply holds
  the ring alive; the kernel writes an entry only inside its ring thread's `io_uring_enter`
  (`SINGLE_ISSUER`, `DEFER_TASKRUN`); a reply from another thread is handed to the ring thread,
  one writer at a time; the commit id is the request's `unique`, so a stale or second reply is
  dropped; requests are rebuilt as `in.len` − 40 − payload for the op header; replies too large
  for an entry fail with EINVAL, never overflow; setup failures before the INIT reply fall back
  to `/dev/fuse`; FORGET and INTERRUPT have their own `/dev/fuse` reader.
- Hangs on rare paths: a REGISTER the kernel rejects after the INIT reply leaves the mount's
  requests waiting; the agent already handles a FUSE session that ends during the build by
  closing its descriptor, which aborts the connection, and killing the build (`agent.rs`).
  A commit that fails to submit (EBUSY with a full queue) loses that entry and its request.
- What acola relies on: each CPU's queue has 8 entries (`io_uring_queue_depth`), and a request
  beyond them waits in the kernel on that queue. acola's deferred replies wait on the network
  or the copy thread, never on a later FUSE request, so this throttles and cannot deadlock.
  With `max_write` at 1 MiB, resident entry memory is at most online CPUs × 8 MiB. `forget`
  may run beside other handlers even with one queue; `Fs` takes its lock for each.
- To raise with the fork: the hang after a rejected REGISTER, the lost entry on a failed
  commit, and two stale doc comments (notify replies, the ring count).

## Risks / Trade-offs

- [A fork outside `fuser`] → pinned by revision and reviewed, and compiled out of released
  builds; replaced by a release when one has the transport.
- [Only hosts where root set `enable_uring`] → the session falls back to `/dev/fuse`.

## Verification

- Unit tests: the stats line with rings.
- The smoke suite on a Linux build host with `enable_uring` on, with 1 and 2 rings, and with
  it off: same results.
- Task 1.3 measures the corpus through the benchmark session.
