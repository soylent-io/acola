# Tasks

native-protocol task 7.13. Needs file push (native-protocol 7.9) and push hints (7.12). Unit
tests on the client; the gate from an older Intel Mac client to a many-core Linux build host over
a WAN link.

## 1. No cap

- [x] 1.1 The walk queues every named file with no cap a session (design.md U1); verify with acola-local unit tests: files past 64 MiB are queued, size limit and once-only kept (2026-12-07)
- [x] 1.2 Hints rank without a room (U2), `docs/usage.md`; verify with acola-tools unit tests: a hint after `push_files` naming over 64 MiB, a costly pattern still skipped on its push time, counts agree with the matcher; and with the smoke suite against a Linux build host (2026-12-07)

## 2. Gate

- [ ] 2.1 FreeBSD kernel-toolchain and buildkernel cold over a WAN link with `--stats` and the presets of tests/bench/linux-wan.md's whole-corpus section: waits on files a preset names fewer than 10% of the 1,947 (kernel-toolchain) and 174 (buildkernel) of fe633f9's rows, pushed files dropped counted; record total, serial wait and hints in tests/bench/linux-wan.md
- [ ] 2.2 Linux `defconfig` cold over a WAN link with `--stats` and `push_files = ["**/Kconfig*", "include/**", "arch/x86/**"]`: serial wait below the `**/Kconfig*` row's, pushed files dropped none; record total and serial wait in tests/bench/linux-wan.md
