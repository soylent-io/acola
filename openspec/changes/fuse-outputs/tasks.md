# Tasks

Step S21. Needs S20 (macos-host). Unit tests on any Unix; the smoke suite from a Mac client to a
macOS build host over ssh; the comparison (2.2) on a macOS build host on real hardware.

## 1. Agent

- [x] 1.1 The list of output directories (design.md O2): compare `Run.outputs` with the scripts' `agent --output-dirs` for a tree with a preset's directory and a glob; record the difference and the list host nodes use in O2 with [v]; verify with a unit test of that list (2026-12-19: the lists match, design.md O2; no test needed)
- [x] 1.2 The platform constant (O1) and host nodes in `Fs` (O3): every operation of O3 on host nodes beneath `upper/<dir>`, `EXDEV` across the boundary, inode numbers from `Fs`'s counter; record how local work runs on the FUSE thread in O3 with [v]; verify with unit tests on temporary directories and the fake client, asserting that no message reaches the client for any operation under an output directory and that no operation leaves `upper/` through a symlink (2026-12-19: host nodes beside `Fs`, design.md O3; `outdirs/tests.rs`)
- [x] 1.3 The output directory's entry (O4, O6): created on the client when missing, the client's contents hidden, a client entry that is not a directory left with the notice; `macos.sh` creates nothing and prints no come-back notice; verify with unit tests and the macOS platform test, then the smoke suite against a macOS build host (2026-12-19)

## 2. Checks

- [x] 2.1 The smoke suite from a Mac client to a macOS build host with the kept-output checks on for Darwin (`tests/smoke/smoke.sh`): 0 failed, and no skip for output directories; a `cargo build` twice leaves the client's `target/` empty and the second build compiles nothing; verify with the suite's output and `--stats` (bytes sent to the client) (2026-12-19: 0 failed against a Mac and a macOS 26 VM; skipped only the mount namespace, the overlay mode, Go and Java; the pull checks show only `pull_files` come back)
- [ ] 2.2 A target-heavy project of the corpus (a Rust workspace) on a macOS build host on real hardware: wall time and bytes sent to the client for a clean and a no-op build, against the same build with output directories coming back (the build before this change); waits for the user's confirmation; record in design.md Risks
- [x] 2.3 Linux and FreeBSD unchanged: the smoke suite against a Linux build host passes with output directories bind-mounted (O1) (2026-12-19: 0 failed, 0 skipped)

## 3. Docs

- [x] 3.1 native-protocol design.md D23 (macOS "Output directories"), macos-host design.md M4, its proposal and task 4.2 (pointing here), `docs/usage.md` (macOS section); verify with `openspec validate --all --strict`

## 4. Later environments

- [ ] 4.1 An Apple Silicon macOS build host: the smoke suite as in 2.1; blocks nothing
