# Design: FUSE without OPEN and RELEASE

## Context

- Linux sends OPEN and OPENDIR once each after `NO_OPEN_SUPPORT`: on ENOSYS it opens files
  (directories) of the connection itself from then on, with handle 0, sends no RELEASE
  (RELEASEDIR) for them, and keeps the page cache across opens [v] (native-protocol D10, task
  1.2). CREATE still opens a handle, which gets its RELEASE [?] task 1.1.
- The agent keys write access, journaling and appends to handles today (D13): an open for
  writing copies the file up, a file is journaled 100 ms after its last writer's close, a
  direct I/O append handle writes at the end of the staged file, and a file without names
  keeps its staged content while a handle is open.
- `ATOMIC_O_TRUNC` makes the kernel truncate in OPEN; without OPEN the kernel's setattr skips
  the truncation it believes OPEN did, so the mode must not ask for it. Without it an
  `O_TRUNC` open sends SETATTR with size 0 [?] task 1.1.
- No writeback cache: writes go through, and the kernel takes sizes from replies (D13).

## Decisions

### N1. The mode

- At INIT, where the kernel offers `NO_OPEN_SUPPORT` (Linux; not macFUSE or FreeBSD's
  `fusefs`), the agent answers OPEN and OPENDIR with ENOSYS and leaves `ATOMIC_O_TRUNC` out.
  Elsewhere every request keeps today's path. Passthrough, which needs the open reply, is not
  used (D28); FUSE over io_uring carries the same requests.

### N2. Writes by inode

- A WRITE with no handle of the agent's writes `ino`: the first makes the file writable as an
  open for writing did (a copy-up of local content, or a copy of a frozen file), and its reply
  waits for that copy. The kernel checked the open's access mode.
- SETATTR with a size works without a handle already; a size of 0 copies nothing, so `cp` onto
  an existing file reads none of the old content.
- CREATE keeps its handle, its RELEASE and today's accounting.

### N3. Journaling without a close

- A write or truncation without a handle sets the file's last close to now. With no handle
  writing, the file is journaled 100 ms after it (D13's delay): write-then-rename still sends
  the content once. A writer pausing longer than that gets its file journaled again, as a
  file reopened for writing does now; the write after a CLOSE_WRITE goes to a copy (D13).

### N4. Handle 0

- Read, write, fsync and setattr take the inode; a handle number of 0 is never one of the
  agent's, whose numbers start at 1.

### N5. Appends at a stale size

- A WRITE with `O_APPEND` in its flags and no handle of the agent's whose offset is not the
  staged file's end means the kernel holds a stale size (D13): the bytes go to the end, and
  after the reply the agent invalidates the kernel's attributes and pages of the file
  (notify inval inode). The next `stat` or read past the old end takes the size again. Sent
  from the agent's notify thread: inside the request the kernel holds the pages being written.
- Between the reply and the invalidation a reader can see the bytes at the stale offset in the
  page cache; D13's direct I/O had the same window for a reader that cached the last page
  before 6.6.
- Appenders through the one kernel append at its size, which is the file's: their offsets
  match the end and nothing changes for them.

### N6. Files without names

- The agent counts the kernel's lookups of each node: every entry reply (LOOKUP, CREATE,
  MKDIR, MKNOD, SYMLINK, LINK, each READDIRPLUS entry but `.` and `..`) adds one; FORGET takes
  its count off. The kernel holds a lookup while any descriptor is open.
- A node without names keeps its staged content while it has lookups or handles; at the last
  FORGET it goes, as at the last RELEASE now.

### N7. Listings without a handle

- A READDIRPLUS with no handle of the agent's at offset 0 fetches the listing as OPENDIR does
  and keeps a snapshot; each entry's offset carries the snapshot's number and the entry's
  index, so the next request continues in that snapshot. At most 4096 snapshots are kept,
  oldest dropped first; a request naming a dropped one continues in a new snapshot at that
  index.

## Risks / Trade-offs

- [Kernel behaviour assumed: CREATE's RELEASE, SETATTR for `O_TRUNC`, lookups held while
  open] → checked on a Linux build host in tasks 1.1–1.3 before the measurement.
- [A file written slowly is journaled more than once] → only files written without a handle,
  that is ones the build did not create; each extra journaling sends the content again.
- [The stale-append window (N5)] → only for files changed locally during the build.

## Verification

- acola-remote unit tests run the file system in both modes.
- On a Linux build host: `cp` onto an existing file, D13's appends, an unlinked open file, and
  the smoke suite with `fuse_uring` off and on.
- Task 1.5 measures the corpus through the benchmark session.
