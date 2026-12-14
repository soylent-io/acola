# Tasks

native-protocol tasks 9.1, 9.6 and 9.9. Needs the remote file system (native-protocol S5).
Unit tests on the client and the agent; functional checks on a Linux build host; measurements
on the corpus from a client to a many-core Linux build host over a LAN link, and on a 2-CPU
build host.

## 1. FUSE dispatch

- [x] 1.1 Requests per opcode (design.md F1): the agent counts FUSE requests and time to reply per opcode and sends them in EXIT; `--stats` prints the FUSE line with the wall time; verify with acola-remote unit tests (counts, time, a dropped reply counted once, opcodes that did not occur left out) and an acola unit test for the line; and a `--stats` run of the smoke suite's workspace against a Linux build host (2026-12-14)
- [x] 1.2 `fuse_queues` (F2): host setting, LocalHello tag 4, the agent's readers with cloned descriptors capped at its CPUs, the number in `--stats`, `docs/usage.md`; verify with acola-link, acola and acola-remote unit tests (parse and refusal, the tag, the cap), and the smoke suite against a Linux build host with `fuse_queues = 1` and `fuse_queues = 2`: same results (2026-12-14: 23 ok, 0 failed, 0 skipped with each)
- [ ] 1.3 native-protocol 9.6: over a LAN link to a many-core Linux build host, each corpus project clean, cold then warm, with `--stats` (counter: FUSE requests per opcode, time to reply against wall time; lookups against entries listed for READDIRPLUS); record the table in tests/bench and the result in native-protocol design.md D28, with the decision which of tasks 9.7, 9.8, 9.10 and 9.11 get a prototype
- [ ] 1.4 native-protocol 9.1: on a 2-CPU Linux build host, curl's `make -j$(nproc)` warm with `fuse_queues = 1` and `= 2` (counter: wall time, FUSE requests per second); record in native-protocol design.md D10 as the 2-CPU baseline. Waits for a 2-CPU VM on the performance host (unpinned vCPUs, recorded with the result), which the user sets up (2026-12-14); no cpuset stand-in
- [ ] 1.5 native-protocol 9.9: on the many-core Linux build host over a LAN link, curl's build warm at `-j` = physical cores and = threads, with `fuse_queues` 1, 2, 8 and 0 (counter: wall time, FUSE requests per second); record cores and threads; placement across NUMA nodes is not measurable here, since the builder VM is pinned to one node (recorded as such, 2026-12-14); set `fuse_queues`' default from the result (D10, F2)
