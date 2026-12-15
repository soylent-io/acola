# Tasks

Needs changes fuse-dispatch and fuse-uring. Unit tests on the agent's file system in both
modes; functional checks on a Linux build host; a measurement on the corpus from a client to
a many-core Linux build host over a LAN link.

## 1. FUSE without OPEN and RELEASE

- [x] 1.1 Writes by inode (design.md N1–N4): the mode from INIT, OPEN answered ENOSYS, no `ATOMIC_O_TRUNC` in it, writes and truncations without a handle (copy-up first, deferred), journaling 100 ms after the last write; verify with acola-remote unit tests in both modes (a write without a handle copies up once, a truncation to 0 copies nothing, journaling after the last write, CREATE gives handle 0 in the mode) and `cp` onto an existing file through a Linux build host reading none of the old content (2026-12-15: 85 acola-remote tests pass; on the development host `cp /bin/ls` onto a 1 MiB local file moved none of its content, one OPEN and no RELEASE per session; CREATE's handle got no RELEASE either once the kernel knew the mode, so CREATE gives handle 0)
- [x] 1.2 Appends at a stale size (N5): the end of the staged file, then the kernel's attributes and pages invalidated outside the request; verify with an acola-remote unit test and on a Linux build host D13's case: a file given content locally during the build, two appends in the build (sizes and the local result), and two concurrent appenders whose lines all arrive whole (2026-12-15: sizes 7 and 9 in the build, the build's result `abcdex\ny\n`; the client kept its local file as changed during the build, as the build before this change does; two concurrent appenders: 1000 of 1000 lines whole)
- [x] 1.3 Unlinked open files (N6): lookups counted per node, a node without names keeps its staged content until its last FORGET; verify with an acola-remote unit test and on a Linux build host a file opened, unlinked and then read and written through its descriptor (2026-12-15: read `hello`, then `hello more`, through the descriptor after the unlink; nothing on the client)
- [x] 1.4 The smoke suite against a Linux build host whose kernel offers `NO_OPEN_SUPPORT`, with io_uring (`enable_uring`) off and on: same results, at most one OPEN per session (2026-12-15: 0 failed, 0 skipped, with io_uring on and off)
- [ ] 1.5 Measurement: over a LAN link to the many-core Linux build host, Linux `defconfig` and `allmodconfig` warm and curl, against the build before this change (counter: FUSE requests per opcode, wall time, and the results line: journal ops, uploads, bytes); record in native-protocol design.md D28
