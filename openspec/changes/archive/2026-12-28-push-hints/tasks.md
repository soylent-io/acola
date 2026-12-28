# Tasks

native-protocol task 7.12. Needs file push (native-protocol 7.9). Unit tests on the client and
the agent; the gate from an older Intel Mac client to a many-core Linux build host over a WAN
link.

## 1. Hints

- [x] 1.1 The agent's wait log and EXIT's `waits` (design.md H1, H2); verify with an agent test with a fake upstream (a read on the link logged, a store hit not, the cap counted) and proto tests (round trip, skipped by a decoder that lacks the field)
- [x] 1.2 Serial shares, candidates and ranking (H3, H4) in acola-tools; verify with unit tests on a fake log and file list: a chain of reads suggests its stem, parallel reads suggest little, a costly pattern is skipped, overlapping candidates are ranked greedily, counts agree with the `push_files` matcher
- [x] 1.3 The node table's paths and files, the session's waits and time, `--stats` and `--trace-out` (H5, H6), `docs/usage.md`; verify with a session test that EXIT's waits reach the outcome and with the smoke suite against a Linux build host

## 2. Gate

- [x] 2.1 Linux `defconfig` cold over a WAN link with `--stats`, without and with `push_files`: without, `**/Kconfig*` is the first hint and its estimate is within 25% of the measured gain of file push (219 s → 11 s); with, no hint saves more than 10 s of the config step; recorded in tests/bench/linux-wan.md
- [x] 2.2 FreeBSD kernel-toolchain and buildkernel cold over a WAN link without `push_files`: record the hints in tests/bench/linux-wan.md and in native-protocol task 7.11's notes
