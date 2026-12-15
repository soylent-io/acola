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

- The workspace depends on the fork by full git revision, with `io-uring`, for every build of
  the agent; D14's rule. Its code was reviewed before adoption (task 1.2). When a `fuser` release
  has the transport, the dependency goes back to crates.io.
- Its API is used as it is: acola sets `Config::io_uring` and keeps `io_uring_rings` at its
  default, so a session has as many rings as `/dev/fuse` readers (`fuse_queues`), and reads the
  count back for `--stats`.

### U2. Opt in per host

- `fuse_uring = true` in a host's entry: off by default until task 1.3's measurement. It is a
  host's property, like `fuse_queues`, so `.acola` does not take it.
- The client sends it in LocalHello's tagged field 5; absent means off, so an older client never
  turns it on.
- Where the kernel offers no rings, the session runs over `/dev/fuse` and `--stats` gives no
  rings, so a build never fails for it.

### U3. Memory

- Each ring reserves an entry buffer of `max_write` (1 MiB) per queue entry: possible CPUs ×
  depth 8 entries, reserved with `MAP_NORESERVE` and resident only as replies touch it. The
  development host has 64 possible CPUs: up to 512 MiB per ring, resident as used.

## Risks / Trade-offs

- [A fork outside `fuser`] → pinned by revision and reviewed; replaced by a release when one has
  the transport.
- [Only hosts where root set `enable_uring`] → the session falls back to `/dev/fuse`.

## Verification

- Unit tests: the setting's parse, the HELLO tag, the stats line with rings.
- The smoke suite on a Linux build host with `enable_uring` on, with 1 and 2 rings, and with
  `fuse_uring` off: same results.
- Task 1.3 measures the corpus through the benchmark session.
