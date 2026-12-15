# Tasks

native-protocol task 9.2's io_uring part. Needs change fuse-dispatch (`fuse_queues`, the FUSE
line of `--stats`). Unit tests on the client and the agent; functional checks on a Linux build
host whose `fuse` module has `enable_uring` set; a measurement on the corpus from a client to a
many-core Linux build host over a LAN link.

## 1. FUSE over io_uring

- [x] 1.1 `fuse_uring` (design.md U1, U2): `fuser` from the fork by revision with `io-uring`, the host setting, LocalHello tag 5, the agent's `Config::io_uring`, the rings in `--stats`, `docs/usage.md`; verify with acola-link, acola-proto and acola unit tests (parse, the tag, the line) and the smoke suite against a Linux build host with `enable_uring` on, with `fuse_queues` 1 and 2, and with `fuse_uring` off: same results (2026-12-15: 0 failed, 0 skipped in each; with `enable_uring` off, `fuse_uring` fell back to `/dev/fuse`)
- [x] 1.2 Review of the fork's transport (U1): ring buffers and in-flight entries, replies from other threads, request layout, teardown and fallback; record the findings and what acola relies on in this design (2026-12-15: no unsound code or data corruption; two hangs on rare paths, one already covered by the agent's end-of-session handling; U4)
- [x] 1.3 Measurement: over a LAN link to the many-core Linux build host with `enable_uring` set, Linux `defconfig` and curl warm, `fuse_uring` on and off with one queue, alternating (counter: wall time, FUSE time to reply, the agent's CPU); record in native-protocol design.md D28 and decide `fuse_uring`'s default (2026-12-15: the time to reply summed fell to a third, Linux 31 s to 10.6 s and curl 1.5 s to 0.7 s, but wall did not: Linux 115.3–116.1 s off against 116.1–116.6 s on, curl 24.5–24.8 s either way; default stays off; D28, BENCHMARKS.md)
- [x] 1.4 No setting (U2, the maintainer, 2026-12-15): `fuse_uring` and LocalHello tag 5 removed, the agent asks for rings in every session; verify with the workspace tests and the smoke suite against a Linux build host with `enable_uring` on (2026-12-15: workspace tests pass; smoke suite 0 failed, 0 skipped with `enable_uring` on, one ring, and off; other systems than Linux never ask for rings, as `fuser` refuses them there)
- [ ] 1.5 Compiled out (U1, the maintainer, 2026-12-15): `fuser` 0.19 from crates.io, the fork's line commented, the agent's io_uring code behind `acola_fuse_uring`; verify with the workspace tests, clippy and the smoke suite without the cfg, and `cargo publish --dry-run`
