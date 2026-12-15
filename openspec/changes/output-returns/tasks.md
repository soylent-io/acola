# Tasks

Needs native-protocol S5 (results, D13) and, for task 2.2's lookups without round trips, D11's
cache (S6). Group 4 waits for overlay-mode to be merged. The smoke suite runs against a Linux
build host; task 6.1 needs a Mac client (the older Intel Mac client) and a Linux build host with
the SwiftPM toolchain and macOS SDK for cross builds. Everything else is unit tests with fakes.

## 1. Settings

- [ ] 1.1 Directory patterns and the root-prefix warning (design.md R2): a `returns` pattern that names a directory names every file below it, `kind` tested per file, `keep` still excluding; `.acola`'s check warns for a top-level pattern whose first component is the output directory's own name and names the relative form; patterns relative to the tree root for files kept only by a file glob; verify with acola-tools unit tests (`comes_back` on bundles, kinds below a directory, `keep` inside a returned directory, the warning's text, a glob-kept file)
- [ ] 1.2 Rules to the agent (R6): RUN carries the tree's return rules; the capability bit; the client stops before the build with an agent that lacks it and a non-empty `returns`; verify with acola-proto round-trip and compatibility tests (an older agent, an older client) and an acola unit test of the refusal's message

## 2. Build host

- [ ] 2.1 End scan (R4): the walk of output directories with return rules, pruning by pattern prefixes, symlinks not followed, a warning for a returned symlink pointing into the mount path; verify with acola-remote unit tests on a fake filesystem (pruned subtrees not listed, `**` never pruned, a symlinked directory returned as a symlink)
- [ ] 2.2 Manifest and skip rules (R5): host key, content id and the client's version per path, the lookup of the client's version, hashing only on a changed key, replacement by temporary file after the last APPLIED, an unreadable manifest taken as empty; verify with acola-remote unit tests (unchanged on both sides skipped without reading the file; a relink with equal bytes skipped after one hash; a deleted or changed local copy resent; a torn manifest resends once)
- [ ] 2.3 Replay as results (R6): the staging snapshot by reflink, else copy; CREATE or a write over the node, CLOSE_WRITE with the hash for 1 MiB or more, WDATA; the base for the conflict check from 2.2's lookup; not added to kept outputs; verify with acola-remote unit tests behind the fake link (a rewrite of the host file during the upload does not change what is sent; a large file the client has is not uploaded) and acola-local tests (an edit after the lookup is kept and set aside, exit 70)
- [ ] 2.4 Removals (R7): UNLINK only for a local copy equal to the manifest's version, a line on stderr otherwise, empty directories below the output directory removed, entries dropped without local changes when a pattern, an output directory or the host state goes; verify with acola-remote unit tests for each case and the order (removals only at the end scan)
- [ ] 2.5 Streaming (R4): the inotify watcher on output directories a pattern can reach, returns 100 ms after the last close or move, overflow to the end scan; shared with overlay-mode task 3.3, whichever lands first; verify with acola-remote unit tests behind a fake watcher and a fake clock (a rewrite returns again, an overflow loses nothing), and on a Linux build host a build whose returned file is local before it exits

## 3. Client and reporting

- [ ] 3.1 `--stats` and `--trace-out` (R9); verify with acola unit tests on the lines from a fake session's counters
- [ ] 3.2 `docs/usage.md`: `returns` under output directories with the Cargo, Maven and SwiftPM examples, the output directories table's last column as `returns`, removals and the host-path limit (R10); verify every example parses with `Plan::load` in an acola-tools test

## 4. Overlay mode (after overlay-mode is merged)

- [ ] 4.1 One walk and the exclusions (R8): returned host outputs never journaled or removed from the upper layer, overlay-mode's end scan visiting directory host outputs with return rules, V6's host-output check comparing with the manifest before dropping a kept file; verify with acola-remote unit tests on the fake upper layer (a returned file survives the clean end and the next start's check, a file the user changed locally is still dropped)
- [ ] 4.2 Switch between modes with returns: verify with acola-remote unit tests that a plain build then an overlay build (and back) with no local change sends no returned bytes

## 5. Smoke suite and measurement

- [ ] 5.1 Cargo tree (`tests/smoke/workspace`): its `.acola` gains `returns` for `debug/smoke`, and the build command drops the `cp` into `dist/` and runs `target/debug/smoke`; checks: the executable runs locally, nothing else is in the local `target/` but the returned file's directories, a second unchanged build returns no bytes (`--stats`), a build whose command removes the executable on the host (`rm target/debug/smoke`) removes the local copy; verify with `tests/smoke/smoke.sh` against a Linux build host, every check passing
- [ ] 5.2 make tree (the smoke suite's copy of the prototype's `output-c`, its `.acola` rewritten in the temporary copy): `output_dirs = ["obj", "bin"]` and `returns = [{ pattern = "app", kind = "executable" }]`; checks: `bin/app` is local and runs, `obj/` stays empty, the incremental build is up to date; then the overlay mode on the same tree once group 4 is done; verify with `tests/smoke/smoke.sh` against a Linux build host. Count the lookups of 2.2 per returned file over a WAN link on the Cargo tree (counter: round trips at the end scan) and record them in design.md R5

## 6. SwiftPM from a Mac client

- [ ] 6.1 From the older Intel Mac client to a Linux build host that cross-builds SwiftPM packages for macOS: a package with a test target that has resources, `.build` in `output_dirs` and R2's SwiftPM `returns`; then `swift test --skip-build` locally; record in design.md Context which files under `.build` it needs besides the bundles (adding them to R2's example), whether `Bundle.module` finds the resources (expected not, R10), and the bytes returned against the size of `.build`; verify by the recorded results, with the test target without resources passing

## 7. Later environments

- [ ] 7.1 FreeBSD and macOS build hosts (no inotify; end scan only): verify the smoke suite's checks of 5.1 and 5.2 pass there
