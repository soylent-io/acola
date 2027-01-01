# Tasks

Needs native-protocol S5 and overlay-mode's session marker, both in place. No performance gate and
no corpus run. After every task that changes behaviour the smoke suite runs from the client at hand
to a Linux build host.

## 1. Client

- [x] 1.1 Deleted trees of the registry (design.md C1, C2): a function in `acola-local` over the entries, with path lookup and volume id behind a trait; verify with unit tests on a fake file system: deleted, its parents deleted too, present, another directory at the path, a parent on another volume (unmounted disk, empty mount point), EACCES, EIO, ENOTDIR, a volume id that cannot be read, unused for over 31 days; and one test on real temporary directories. Verified 2027-01-01: `deleted.rs` with a fake file system and one test on real directories; also run on macOS
- [x] 1.2 The message (C4): `DELETED_TREES`, optional, at most 1024 ids each; the check on its own thread after RUN, sent once done to an agent that decodes it; verify with the round-trip and compatibility tests, `docs/protocol.md` regenerated, and session tests against the fake agent: ids sent, 1025 ids in two messages, nothing sent to an agent without the code, a check that never returns delays neither the build nor the exit. Verified 2027-01-01: session tests against the fake agent; on a Linux client with a stopped FUSE server below a registry path the build exits as fast as without (1.10 s and 1.09 s)

## 2. Agent

- [x] 2.1 Removal by setting aside (C5) for expiry and `--forget`; verify with `acola-remote` unit tests: today's `workdir.rs` tests pass, a session opening the tree during the deletion does not wait for it, a deletion stopped halfway leaves a `gone-*` and no tree, a mount among the entries leaves the tree in place, `gone-*` is not taken for a tree by expiry and the git caches. Verified 2027-01-01: `workdir.rs` tests, on Linux and macOS
- [x] 2.2 Which reported trees go (C3); verify with unit tests with a given clock: a day and 7 days, just below and above each, with and without a session marker, a tree in use, an unknown id, another tree at the same `mount-path` stays. Verified 2027-01-01: `sweep.rs` tests, also for the log of streamed results and `pull/unsent`
- [x] 2.3 `acola-agent sweep` (C6): ids on stdin, the lock, the pace, the repository cache; verify with unit tests with a fake clock and sleep (at most a fifth of the time deleting), a second sweep ending at the lock with its trees set aside and the first deleting them, a `gone-*` of an earlier sweep removed, a cache removed only with its last tree. Verified 2027-01-01: `sweep.rs` tests; what cannot be deleted waits a day
- [x] 2.4 The start of the sweep at the end of a session, also a lost one, and the statistic with its `--stats` line (C7); verify with agent tests with a fake process launcher (started once, after the build, not at all without work) and a unit test of the line, absent for 0 and for an agent that sends none; `docs/usage.md` ("Host state", statistics) and native-protocol design.md D24 updated. Verified 2027-01-01: `agent.rs` and `lib.rs` tests; the reported trees are checked on a thread of their own

## 3. On a build host

- [x] 3.1 The smoke suite gets a check: a tree is built and its folder deleted, its `used` file on the host is set two days back, another tree builds with `--stats`; verify against a Linux build host that the line says 1, acola exits, and the deleted tree's state is gone within 30 s while the other's stays; and the same with a second tree deleted but not set back, which stays. Verified 2027-01-01: the smoke suite from a macOS client to a Linux host: 0 failed, 0 skipped
- [x] 3.2 A large tree: on a Linux build host, a deleted tree with 100,000 files reported by a build; verify that acola's exit takes no longer than without it (3 runs each), the sweep outlives the ssh connection and uses at most a fifth of one CPU, a kill of the sweep followed by another session ends the removal, and a new build at the tree's path starts while the removal runs. Verified 2027-01-01: on a Linux host with the client on it, as the link was never quiet, 100,000 files, 8 runs each: median exit 420 ms without and 406 ms with the tree reported, the removal still running after each; a build at the path started during it (410 to 419 ms, 3 of 3) with the same id. From a macOS client: nice 19, 12 to 17 % of a CPU, alive after the ssh connections were closed; killed with about half of the entries left, and ended by a later session
- [x] 3.3 On a macOS client, a tree on a disk image, detached before another tree builds: its state stays on the host; the image attached again and the tree built: nothing recompiled. Verified 2027-01-01: the mount point left empty and removed: not reported, same id, nothing recompiled

## 4. Later environments

- [ ] 4.1 3.1 against a FreeBSD and a macOS build host, and from a Linux client
