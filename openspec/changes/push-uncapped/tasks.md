# Tasks

native-protocol task 7.13. Needs file push (native-protocol 7.9) and push hints (7.12). Unit
tests on the client; the gate from an older Intel Mac client to a many-core Linux build host over
a WAN link.

## 1. No cap

- [x] 1.1 The walk queues every named file with no cap a session (design.md U1); verify with acola-local unit tests: files past 64 MiB are queued, size limit and once-only kept (2026-12-07)
- [x] 1.2 Hints rank without a room (U2), `docs/usage.md`; verify with acola-tools unit tests: a hint after `push_files` naming over 64 MiB, a costly pattern still skipped on its push time, counts agree with the matcher; and with the smoke suite against a Linux build host (2026-12-07)
- [x] 1.3 Drops by reason (U3): the agent counts each dropped push under its reason and `--stats` names the reasons after `dropped`; verify with acola-remote unit tests for every reason and an acola unit test for the line (2026-12-08)

## 2. Gate

- [ ] 2.1 FreeBSD kernel-toolchain and buildkernel cold over a WAN link with `--stats` and `push_files = ["**/Makefile*", "**/*.mk", "contrib/bmake/**", "sys/sys/**"]`: no pushed file dropped; record total, serial wait, the push line and hints in tests/bench/linux-wan.md against the rows without `push_files` (532 s and 218 s). The list names 17.6 MB, under the old cap (design.md, Verification), so the row records the presets' gain, not the cap's removal
- [ ] 2.2 Linux `defconfig` cold over a WAN link with `--stats` and `push_files = ["**/Kconfig*", "include/**", "**/Makefile*", "arch/**/include/**"]` (69.7 MB, over the old cap): bytes pushed over 64 MiB unless the build read the rest first, no pushed file dropped, serial wait below the `**/Kconfig*` row's (220.5 s); record total, serial wait and the push line in tests/bench/linux-wan.md
