# Tasks: a git index that matches the mount

Environment: a client and a Linux build host; group 4 also a WAN link, emulated or real.

## 1. Prototype

- [x] 1.1 Serve a version 2, SHA-1 `.git/index` rewritten (GI1, GI2), without the way back; verify on a Linux build host over an emulated 100 ms link that a no-op build of a project whose build script runs `git status` reads no unchanged tracked file, that an edit keeping size and mtime is reported, and that Nushell's no-op build waits less than 40 s for reads; if not, stop and take the numbers to the maintainer

## 2. Serving the index

- [x] 2.1 The index parser and in-place rewrite for versions 2–4, SHA-1, SHA-256 and `skipHash`, with every refusal of GI4; verify with unit tests on indexes written by git in each form, a round trip that changes only the named fields, and 10 minutes of fuzzing without a crash
- [x] 2.2 The matching rule (GI2); verify with unit tests that change one field at a time, zero nanoseconds, size 0, a hard link, a symlink, a submodule entry, and a file the build wrote
- [x] 2.3 The read path: whole file, listings first and checked again (GI3), one rewritten copy per version, only on Linux build hosts; verify with fake-transport tests for an index of several chunks, a missing and a failing listing, concurrent readers and a client edit between two reads
- [x] 2.4 `git_index` in `.acola`, its RUN field and the `--stats` line (GI6), with `docs/usage.md` and `docs/protocol.md`; verify with unit tests of the setting, and the compatibility tests with an older client and an older agent

## 3. The way back

- [x] 3.1 The reverse rewrite (GI5) in plain mode, before the hash; verify with unit tests, and on a Linux build host that after a build's `git add` the client's `git status` reads no other file (traced)
- [x] 3.2 The same in the overlay mode, through the same uploader; verify the same way, and with a build killed after `git add`, that the next session brings the index back valid and with the file staged

## 4. Checks

- [ ] 4.1 Every scenario of the `git-index` spec against a Linux build host, in the overlay mode and with `overlay = false`, from a client with another user id too; the smoke suite with a new check that counts reads of a `git status` in an unchanged tree
- [ ] 4.2 Gate, once the maintainer confirms, over a WAN link (counters: wall time, reads, serial wait): no-op builds of Nushell and Prometheus, and Nushell one commit later, against the release before; at least 200 s less on Nushell's no-op; the time to serve the Linux kernel's index; recorded in design.md and `tests/bench/BENCHMARKS-32cpu.md`

## 5. Later environments

- [ ] 5.1 A Mac client against a Linux build host: task 4.1's scenarios
