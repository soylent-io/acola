# Tasks

Needs native-protocol S5 (and D11's delta for task 3.5). Kernel checks need a Linux build host
with kernel 5.11 or later that allows unprivileged user namespaces; crash checks need a client
and a build host that can be hard-reset (VMs); the measurement runs from a client to a
many-core Linux build host over a LAN link. Everything else is unit tests with fakes.

## 1. Kernel checks

- [ ] 1.1 Overlay over acola's FUSE mount in the agent's user namespace (design.md Context, V1, V12): mount it with `userxattr`, read the options in effect from `/proc/self/mountinfo` (`redirect_dir`, `metacopy`, `index`, `xino`), then in the build: create, rewrite, append to and `chmod` a lower file (FUSE requests per case: does `O_TRUNC` skip the data copy, does `chmod` copy it), remove a lower file and a lower directory (whiteout and opaque xattr as seen in the upper directory), rename a lower directory (EXDEV expected), write one name of a hard-linked lower file; list what the unprivileged overlay leaves in the upper directory (the whiteout's file type and device, every `user.overlay.*` xattr on files and directories); verify by recording each result in design.md Context with [v]
- [ ] 1.2 Lower changes while mounted (V9): on the same host, change a local file the build has cached, one it has not, and one it copied up, with FUSE invalidations held and with them sent; verify what the build reads in each case and that nothing hangs or fails; record in V9 and decide whether invalidations can be sent
- [ ] 1.3 Upper file systems and unclean ends (V1, V7): mount with the upper layer on ext4, XFS and tmpfs where available; kill the agent with SIGKILL during writes and mount again over the same upper and work directories, with and without emptying the work directory first; verify which file systems work and that a second mount succeeds after the agent's cleanup; record in design.md Context
- [ ] 1.4 inotify on the upper layer (V3): during a build, the events a copy-up, a new file, a rename, a whiteout and an opaque directory raise on the upper directories, and their order against the build's close; verify with a recorded event log per case in V3

## 2. Settings

- [ ] 2.1 `overlay` and `host_outputs` in `.acola` (V2): file globs with `**`, `output_dirs` as an alias adding up with it, presets filling it, the warning for file globs in staging mode; verify with acola-tools unit tests (parsing, matching paths against globs and directory entries, alias and preset merging)
- [ ] 2.2 Compatibility (V11): a new client with an older agent and an older client with a new agent, with the settings present; verify that neither builds with globs taken as directories and that the mode is off with a notice, with acola-proto compatibility tests and one run against an older agent on a Linux build host

## 3. Build host

- [ ] 3.1 Mount stack and fallback (V1): read-only FUSE lower at `lower`, the overlay at `src`, the work directory emptied before mounting, directory host outputs created opaque, staging on any mount failure with the reason in `--stats`; verify with acola-remote unit tests behind a fake mounter (each failure falls back, the options passed) and the smoke suite with the mode on against a Linux build host
- [ ] 3.2 Journal, phases and session marker (V4, V5, V7): records fsynced before acting, length and checksum per record, compaction, the marker with boot id and start time, `syncfs` before its removal; verify with acola-remote unit tests on a fake filesystem that drops unsynced writes (a torn last record is dropped, every phase survives a simulated power loss, the marker's boot id decides interrupt or power loss)
- [ ] 3.3 Streaming (V3, V4): watches on upper directories outside directory host outputs, bases recorded from the node table at the event, sends 100 ms after the last close, a resend when the file moved during the read, all at the end after an overflow; verify with acola-remote unit tests behind a fake watcher and a fake clock, and on a Linux build host a build whose results arrive locally before it exits
- [ ] 3.4 End of build (V3): unmount, scan the upper layer, send what is missing or stale (files, symlinks, new directories, whiteouts, opaque directories, hard links), remove on confirmation, take the opaque xattr off directories that stay, remove empty directories; verify with acola-remote unit tests on a fake upper layer (each kind of entry, a rename as a new file and a deletion, host outputs left in place) and on a Linux build host that the upper layer holds only host outputs after a clean end
- [ ] 3.5 Reconcile and host-output checks at start (V6): the pending list with bases and hashes, verdicts applied, kept files changed locally since the last session dropped, kept entries without a local parent dropped, `reconciled` and `conflicts` in `--stats`; verify with acola-remote unit tests covering every row of V6's table for files and deletions, and an unknown base
- [ ] 3.6 Lock and held invalidations (V8, V9): the tree's overlay lock from reconcile to the last removal, a second session waiting with a message, invalidations held while mounted; verify with acola-remote unit tests (two sessions of one tree, an invalidation during the mount sent to no kernel)
- [ ] 3.7 One host state for both modes (V12): `upper/` for both, plain mode's bind mounts from it, `output/` renamed to `upper/` once, the start order (locks, marker, staging, reconcile, then the mode), the marker in plain mode, whiteouts removed from bind-mount targets, dormant file globs dropped at the switch back where the delta says they changed or cannot tell; verify with acola-remote unit tests on the fake filesystem: switches both ways after a clean end, after an interrupt in each phase and after a simulated power loss in each mode, each leaving the same state as a build without a switch

## 4. Client

- [ ] 4.1 Durable apply (V5): `fsync` and directory `fsync` on Linux, `F_BARRIERFSYNC` and one `F_FULLFSYNC` per batch on macOS, confirmation after them, the temp-file list in the data directory and its cleanup at start; verify with acola-local unit tests on a fake filesystem (a confirmation never precedes the sync, listed temporary files go at start) and measure on an older Intel Mac client the cost of 10,000 small results with and without the syncs (counter: apply time); record in V5
- [ ] 4.2 Verdicts (V6): the client's comparison per entry, setting the build's file aside on a conflict, removal of deleted files that equal their base only, the report on stderr; verify with acola-local unit tests for every row of V6's table
- [ ] 4.3 Power loss reporting and the cleanup offer (V7, V10): the list of dropped results, the warning about host outputs, the printed command after a failed build, `--drop-outputs`; verify with acola unit tests on the messages and with acola-remote tests that the drop takes the tree's lock

## 5. Crash injection

- [ ] 5.1 Simulated (V5–V7): with the fake filesystem, clock and boot id, run a build's copy-back and stop it at every step of every phase by killing the agent, killing the client, dropping unsynced writes on the host, on the client, and on both; verify for each that the next session's reconcile leaves every local file whole (the build's version, the earlier one, or set aside and reported), no torn file applied, and the upper layer holding only host outputs (acola-remote and acola-local tests)
- [ ] 5.2 Real kills: on a Linux build host, SIGKILL the agent and the client during the build, during copy-back and during removal, and Ctrl-C at each; verify that the next build reconciles as 5.1 says and the smoke suite passes after each
- [ ] 5.3 Real power loss: with the client and the build host as VMs, hard-reset the build host mid-build while a lockfile and a large output are being written, then the client mid-apply, then both; verify that the next build sends none of the lost session's results, lists them, leaves no temporary file locally, and applies nothing torn
- [ ] 5.4 Switching on a real host (V12): on a Linux build host, a Cargo tree and an in-tree make tree switched overlay → plain → overlay after a clean build, after Ctrl-C during copy-back, and (with the build host as a VM) after a hard reset mid-build; verify the remote-build results and the "Switching modes between builds" scenarios: `target` warm across each switch, pending results reconciled before the next mode mounts, nothing of the lost session applied, and the smoke suite passing in the mode switched to

## 6. Smoke suite, measurement and docs

- [ ] 6.1 The smoke suite with `overlay = true` against a Linux build host that allows the mode, and against one that does not; verify the same results as without it (0 failed)
- [ ] 6.2 Measurement, native-protocol task 9.5: over a LAN link to a many-core Linux build host, the Rust workspace (cold, then warm) with `target` as a host output, and an in-tree build (Linux `defconfig`) with `**/*.o` and the kernel's generated dot files as host outputs, each with staging and with the mode (counter: wall time, bytes back to the client, the results line, FUSE requests; failures); record in native-protocol D23 and decide whether presets turn the mode on where it is faster with no failures
- [ ] 6.3 Docs: the mode, `host_outputs`, reconcile messages and `--drop-outputs` in `docs/usage.md`; D13, D23 and D24 updated to point here; verify the examples run as written against a Linux build host

## 7. Later environments (blocks nothing)

- [ ] 7.1 Task 6.2 over a WAN link from the same client
- [ ] 7.2 Task 4.1's apply cost on an Apple Silicon client
