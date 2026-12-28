# Design: FUSE without OPEN and RELEASE

## Context

- Linux sends OPEN once after `NO_OPEN_SUPPORT`: on ENOSYS it opens files of the connection
  itself from then on, with handle 0, sends no RELEASE for them, and keeps the page cache
  across opens [v] (native-protocol D10, task 1.2). It sends no RELEASE for CREATE's handle
  either once it knows [v] (task 1.1: three files created, one RELEASE, for the file created
  before the first OPEN). OPENDIR has its own flag (`NO_OPENDIR_SUPPORT`).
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

- At INIT, where the kernel offers `NO_OPEN_SUPPORT` and the build host runs Linux, where the
  behaviour below is verified, the agent answers OPEN with ENOSYS and leaves `ATOMIC_O_TRUNC` out. Elsewhere
  every request keeps today's path. Passthrough, which needs the open reply, is not used
  (D28); FUSE over io_uring carries the same requests. `--stats` gives `fuse_no_open`.
- OPENDIR stays: it was a few thousand requests per build against millions of opens (task
  9.6), and a listing read in parts keeps the snapshot its handle names.

### N2. Writes by inode

- A WRITE with no handle of the agent's writes `ino`: the first makes the file writable as an
  open for writing did (a copy-up of local content, or a copy of a frozen file), and its reply
  waits for that copy. The kernel checked the open's access mode.
- SETATTR with a size works without a handle already; a size of 0 copies nothing, so `cp` onto
  an existing file reads none of the old content.
- CREATE answers with handle 0 in this mode: no RELEASE would end a handle. The new file is
  staged with no writer and journaled as in N3. A RELEASE of handle 0, for a file created
  before the kernel learned the mode, changes nothing.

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
- The same thread sends the invalidations of files edited on the client (native-protocol D10).
- Appenders through the one kernel append at its size, which is the file's: their offsets
  match the end and nothing changes for them.

### N6. Files without names

- The agent counts the kernel's lookups of each node: every entry reply (LOOKUP, CREATE,
  MKDIR, SYMLINK, LINK, each READDIRPLUS entry but `.` and `..`; MKNOD is refused) adds one;
  FORGET takes its count off. The kernel holds a lookup while any descriptor is open.
- A node without names keeps its staged content while it has lookups or handles, in both
  modes; at the last FORGET (or RELEASE) it goes. A lookup missed would drop the content of
  an unlinked open file early; one counted that the kernel never took only keeps a staged
  file until the session ends.

## Risks / Trade-offs

- [Kernel behaviour assumed: CREATE's RELEASE, SETATTR for `O_TRUNC`, lookups held while
  open] → checked on a Linux build host in tasks 1.1–1.3 before the measurement.
- [A file written with pauses over 100 ms is journaled more than once, each time sending its
  content again and copying it at the next write (D13's write during an upload)] → only files
  in the tree that come back to the client; outputs in remote output directories are never
  journaled. Task 1.5 compares the results line of `--stats` (journal ops, uploads, bytes)
  with the build before.
- [The stale-append window (N5)] → only for files changed locally during the build.

## Verification

- acola-remote unit tests run the file system in both modes.
- On a Linux build host: `cp` onto an existing file, D13's appends and concurrent appenders,
  an unlinked open file, and the smoke suite with io_uring on and off (`enable_uring`).
- Task 1.5 measures the corpus through the benchmark session.
