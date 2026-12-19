# Tasks

Needs native-protocol S5 (results, D13) and, for task 2.2's lookups without round trips, D11's
cache (S6). Group 4 waits for overlay-mode to be merged. The smoke suite runs against a Linux
build host; task 6.1 needs a Mac client (the older Intel Mac client) and a Linux build host with
the SwiftPM toolchain and macOS SDK for cross builds. Everything else is unit tests with fakes.

## 1. Settings

- [x] 1.1 `pull_files` in `.acola` and presets (design.md P1, P2): replaces `returns` and `fetch` (both refused with an error naming `pull_files`), patterns from the tree root compiled as `push_files`, a pattern naming a directory names every file below it, `kind` per file, `!` exclusions with the last match deciding (presets' entries before the tree's), `keep` refused with an error naming `!`, `!` in `push_files` too, the warning for a pattern that can match nothing in an output directory, top-level rules applying to every output directory and a preset's to its own, presets' patterns rewritten from the tree root; verify with acola-tools unit tests (bundles, kinds below a directory, an exclusion inside a pulled directory and a positive pattern after it, a tree's `!` over a preset's pull, `push_files` with `!`, the refusals' and the warning's text, each preset's pattern against its old `returns` on sample paths)
- [x] 1.2 Rules to the agent (P6): RUN carries the tree's pull rules; the capability bit; the client stops before the build with an agent that lacks it and a non-empty `pull_files`; verify with acola-proto round-trip and compatibility tests (an older agent, an older client) and an acola unit test of the refusal's message (as implemented: no capability bit, design.md)

## 2. Build host

- [x] 2.1 End scan (P4): the walk of output directories, pruning by pattern prefixes, symlinks not followed, a warning for a pulled symlink pointing into the mount path; verify with acola-remote unit tests on a fake filesystem (pruned subtrees not listed, `**` never pruned, a symlinked directory pulled as a symlink)
- [x] 2.2 Manifest and skip rules (P5): host key, content id and the client's version per entry, the lookup of the client's version, hashing only on a changed key, replacement by temporary file after the last APPLIED, an unreadable manifest taken as empty; verify with acola-remote unit tests (unchanged on both sides skipped without reading the file; a relink with equal bytes skipped after one hash; a deleted or changed local copy sent again; a torn manifest sends small files once) (as implemented: size, mtime and mode, no hashing, design.md)
- [x] 2.3 Replay as results (P6): the staging snapshot by reflink, else copy; CREATE or a write over the node, CLOSE_WRITE with the hash for 1 MiB or more, WDATA; the base for the conflict check from 2.2's lookup; not added to kept outputs; verify with acola-remote unit tests behind the fake link (a rewrite of the host file during the upload does not change what is sent; a large file the client has is not uploaded) and acola-local tests (an edit after the lookup is kept and set aside, exit 70) (as implemented: staged by the file system's writes, design.md; conflicts are D13's, no acola-local test of their own)
- [x] 2.4 Removals (P7): UNLINK only for a local copy equal to the manifest's version, a line on stderr otherwise, empty directories below the output directory removed, entries dropped without local changes when a pattern, an output directory or the host state goes; verify with acola-remote unit tests for each case and the order (removals only at the end scan)
- [ ] 2.5 Streaming (P4): the inotify watcher on output directories a pattern can reach, a file pulled 100 ms after its last close or move, overflow to the end scan; shared with overlay-mode task 3.3, whichever lands first; verify with acola-remote unit tests behind a fake watcher and a fake clock (a rewrite is pulled again, an overflow loses nothing), and on a Linux build host a build whose pulled file is local before it exits

## 3. Client and reporting

- [x] 3.1 `--stats` and `--trace-out` (P9); verify with acola unit tests on the lines from a fake session's counters (as implemented: `--stats` only, design.md)
- [x] 3.2 `docs/usage.md`: `pull_files` under output directories with the Cargo, Maven and SwiftPM examples, the output directories table's last column as `pull_files`, removals and the host-path limit (P10); verify every example parses with `Plan::load` in an acola-tools test

## 4. Overlay mode (after overlay-mode is merged)

- [x] 4.1 One walk and the exclusions (P8): pulled host outputs never journaled or removed from the upper layer, overlay-mode's end scan visiting host outputs a pattern can reach, V6's host-output check comparing with the manifest before dropping a kept file, overlay-mode's `returns` renamed; verify with acola-remote unit tests on the fake upper layer (a pulled file survives the clean end and the next start's check, a file the user changed locally is still dropped) (2026-12-18, as implemented: two scans, not one walk, design.md; `glob_kept_files_come_back_in_the_mode_and_survive_plain_sessions`, `a_pulled_copy_does_not_drop_its_kept_file`, `pull_rules_reach_files_kept_by_globs`)
- [x] 4.2 Switch between modes with pulls: verify with acola-remote unit tests that a plain build then an overlay build (and back) with no local change sends no pulled bytes (2026-12-18: `glob_kept_files_come_back_in_the_mode_and_survive_plain_sessions`; output directories need nothing, as both modes read `upper/`)

## 5. Smoke suite and measurement

- [x] 5.1 Cargo tree (`tests/smoke/workspace`): its `.acola` gains `pull_files = ["target/debug/smoke"]`, and the build command drops the `cp` into `dist/` (copying is the local side's job, after acola) and runs `target/debug/smoke` on the host; checks: the local `target/debug/smoke` is the build's executable (ELF), nothing else is in the local `target/` but its directories, a second unchanged build pulls no bytes (`--stats`), a build whose command removes the executable on the host (`rm target/debug/smoke`) removes the local copy; verify with `tests/smoke/smoke.sh` against a Linux build host, every check passing
- [x] 5.2 make tree (the smoke suite's copy of the prototype's `output-c`, its `.acola` rewritten in the temporary copy): `output_dirs = ["obj", "bin"]` and `pull_files = [{ pattern = "bin/app", kind = "executable" }]`; checks: `bin/app` is local and the build's executable, `obj/` stays empty, the incremental build is up to date; then the overlay mode on the same tree once group 4 is done; verify with `tests/smoke/smoke.sh` against a Linux build host. Count the lookups of 2.2 per pulled file over a WAN link on the Cargo tree (counter: round trips at the end scan) and record them in design.md P5 (2026-12-18: the make tree checks pass in plain mode and in the overlay mode, smoke suite 0 failed; round trips at the end scan, now in `--stats`: 0 cold and 2 warm for 4 pulled files over a ~155 ms link, recorded in P5)

## 6. SwiftPM from a Mac client

- [x] 6.1 From the older Intel Mac client to a Linux build host that cross-builds SwiftPM packages for macOS: a package with a test target that has resources, `.build` in `output_dirs` and P2's SwiftPM `pull_files`; then `swift test --skip-build` locally; record in design.md Context which files under `.build` it needs besides the bundles (adding them to P2's example), whether `Bundle.module` finds the resources (expected not, P10), and the bytes pulled against the size of `.build`; verify by the recorded results, with the test target without resources passing (2026-12-19: a package with a Swift Testing target that reads a resource through `Bundle.module` and one that does not, cross-built with the Linux host's macOS Swift SDK, which has no XCTest; both pass locally; only the `.xctest` and the resource bundle are needed; `Bundle.module` finds the resources through the build path, which `same_path` made the client's; 2.2 MB pulled, 9 files, of a 158 MB `.build`)

## 7. Later environments

- [x] 7.1 FreeBSD and macOS build hosts (no inotify; end scan only): verify the smoke suite's checks of 5.1 and 5.2 pass there (2026-12-19: all pull_files checks pass on a FreeBSD 15.2 and a macOS 26 build host)
