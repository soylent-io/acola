# Tasks

Step S23. Group 1 decides whether groups 2 and 3 are built. Unit tests on any Unix; the smoke
suite on a Linux build host.

## 1. Measurements

- [ ] 1.1 The bytes a delta would send (design.md D1, D2): pairs of consecutive outputs of incremental builds, each after a one-line source change, measured with `rsync --no-whole-file --stats` between two local copies: a Swift package's debug test binary cross-built for macOS, a Rust workspace's test binaries and rlibs, and a C project's objects and linked binary; also how many outputs of 1 MiB or more are written under a temporary name; record in design.md; the user decides whether groups 2 and 3 are built
- [ ] 1.2 Rolling checksum and signature speed (D2, D4) on a many-core Linux build host, a 2-CPU build host and an older Intel Mac client; record in design.md and set the link-rate threshold

## 2. Implementation

- [ ] 2.1 Protocol (D3): HELLO feature, signature in APPLIED's `hashed` answer, DELTA frames and the refetch; verify with wire property tests and compatibility tests both ways (an older peer gets whole files)
- [ ] 2.2 Client (D2–D4): signature of the base, reconstruction into the temporary file, the hash check, a changed base and a mismatch answered with a refetch; verify with applier unit tests (a block inserted and removed, a changed base, a corrupted literal)
- [ ] 2.3 Agent (D1, D4): the delta off the upload thread and the link-rate rule; verify with unit tests over a fake upstream (matches at shifted offsets, no signature sends WDATA, a refetch sends WDATA) and `--stats` counters for delta bytes saved
- [ ] 2.4 The smoke suite on a Linux build host, with a check that a rewritten 2 MiB output whose first byte changed comes back with fewer than 64 KiB of literals: 0 failed

## 3. Gate

- [ ] 3.1 Over a WAN link: copy-back time and bytes of an incremental build of the corpus's Rust workspace after a one-line change, with and without the delta, from `--stats`; waits for the user's confirmation; record in design.md

## 4. Later environments

- [ ] 4.1 A macOS and a FreeBSD build host: the smoke suite (2.4); blocks nothing
