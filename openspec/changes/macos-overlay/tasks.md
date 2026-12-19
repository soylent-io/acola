# Tasks

Step S22. Needs S21 (fuse-outputs). Unit tests on any Unix; the smoke suite from a Mac client to a
macOS build host over ssh; the comparison (2.3) on a macOS build host on real hardware.

## 1. Agent

- [x] 1.1 The upper layer on macOS (design.md U2): whiteouts and opacity as extended attributes in `overlay.rs`'s disk; verify with unit tests on a temporary directory (meta, set_opaque, remove)
- [x] 1.2 The union (U3–U6): lookups, attributes, copy-up, writes, removals, renames and listings over a fake lower layer and a temporary upper directory; verify with unit tests of each operation, asserting the upper layout the copy-back reads
- [x] 1.3 The union's adapter and the mode on macOS (U1, U7): `macos.sh` reports the mode, the agent serves the union, the mode sends no invalidations; verify with the macOS platform test and the smoke suite's overlay checks against a macOS build host

## 2. Checks

- [x] 2.1 The smoke suite from a Mac client to a macOS build host with the overlay checks on: 0 failed, no skip for the overlay mode; verify with the suite's output and `--stats`
- [x] 2.2 Linux and FreeBSD unchanged: the smoke suite against a Linux build host passes in the overlay mode on overlayfs
- [x] 2.3 A C project of the corpus on a macOS build host on real hardware: wall time of a clean and a no-op build in the overlay mode against plain mode; waits for the user's confirmation; record in design.md Risks (2026-12-19, on a macOS VM, from a Linux client VM: git clean 29.4–31.8 s against 24.6–25.9 s plain, no-op 8.4–9.3 s against 5.6–6.1 s; the agent's open files limit raised for it)

## 3. Docs

- [x] 3.1 overlay-mode design.md Non-goals, macos-host design.md M4, native-protocol design.md D23, `docs/usage.md` (macOS section); verify with `openspec validate --all --strict`

## 4. Later environments

- [ ] 4.1 An Apple Silicon macOS build host: the smoke suite as in 2.1; blocks nothing
