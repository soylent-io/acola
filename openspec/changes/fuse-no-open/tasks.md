# Tasks

Needs changes fuse-dispatch and fuse-uring. Unit tests on the agent's file system in both
modes; functional checks on a Linux build host; a measurement on the corpus from a client to
a many-core Linux build host over a LAN link.

## 1. FUSE without OPEN and RELEASE

- [ ] 1.1 Writes by inode (design.md N1–N4): the mode from INIT, OPEN answered ENOSYS, no `ATOMIC_O_TRUNC` in it, writes and truncations without a handle (copy-up first, deferred), journaling 100 ms after the last write; verify with acola-remote unit tests in both modes (a write without a handle copies up once, a truncation to 0 copies nothing, journaling after the last write, handles from CREATE keep their release) and `cp` onto an existing file through a Linux build host reading none of the old content
- [ ] 1.2 Appends at a stale size (N5): the end of the staged file, then the kernel's attributes and pages invalidated outside the request; verify with an acola-remote unit test and on a Linux build host D13's case: a file given content locally during the build, two appends in the build (sizes and the local result), and two concurrent appenders whose lines all arrive whole
- [ ] 1.3 Unlinked open files (N6): lookups counted per node, a node without names keeps its staged content until its last FORGET; verify with an acola-remote unit test and on a Linux build host a file opened, unlinked and then read and written through its descriptor
- [ ] 1.4 Listings without a handle (N7): snapshots named by their offsets; verify with an acola-remote unit test (a listing read in two parts across a change lists the names of its first part) and the smoke suite against a Linux build host, with `fuse_uring` off and on
- [ ] 1.5 Measurement: over a LAN link to the many-core Linux build host, Linux `defconfig` and `allmodconfig` warm and curl, against the build before this change (counter: FUSE requests per opcode, wall time); record in native-protocol design.md D28
