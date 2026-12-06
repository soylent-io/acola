# Tasks

native-protocol task 7.9. Needs metadata breadth (native-protocol 7.8). Unit tests on the client
and the agent; the gate from an older Intel Mac client to a many-core Linux build host over a WAN
link.

## 1. Push

- [x] 1.1 `push_files` in `.acola` (design.md F1): patterns, directory patterns, the check; verify the "Pattern push settings" scenarios and the syntax with acola-tools unit tests (2026-12-06)
- [x] 1.2 The walk pushes matching contents (F2): after the listing, files before directories, not twice, not after the build's read, size limit, the 64 MiB cap, off with the walk; verify with unit tests with a fake tree and transport (2026-12-06)
- [x] 1.3 The agent keeps pushed contents (F3): checks, the store bound, a waiting reader woken; verify with agent tests with a fake upstream for a read with no request, a dropped push of another version, size or piece, and the bound (2026-12-06)
- [x] 1.4 `--stats` (F4), `docs/usage.md`, and `push_files` in the corpus (`**/Kconfig*` for Linux, `**/Makefile* **/*.mk` for FreeBSD; design.md F5); verify with a session test that counts files pushed (2026-12-06)

## 2. Gate

- [ ] 2.1 Cold over a WAN link with `--stats`, with and without `push_files`: Linux `defconfig`, `allmodconfig`'s config step, FreeBSD kernel-toolchain and buildkernel; record the times (FreeBSD's obj stage apart where the logs show it), data misses and read requests in tests/bench/linux-wan.md and BENCHMARKS.md, and check design.md's [?]; the corpus runs wait for the user's confirmation
- [ ] 2.2 The smoke suite with the push on, against a Linux build host
