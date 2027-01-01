# acola design

How acola works as built (milestone M1): the agent's FUSE file system on the build host, the
native protocol between the client and the agent, and how results come back. The decisions,
the alternatives rejected and the measurements behind them are in
[native-protocol's design.md](../openspec/changes/native-protocol/design.md) (D-numbers below are
its decisions); every message and field is in [protocol.md](protocol.md), generated
from the code.

## Overview

```text
 your machine                                   build host
 ┌────────────────────────────┐   one ssh      ┌──────────────────────────────────────────┐
 │ acola (client)             │   session      │ acola-agent                              │
 │  local tree server ────────┼── requests ◄───┼─ FUSE file system  ◄── build's syscalls  │
 │  (listings, file content)  │── replies  ───►│   ~/.acola/work/<tree id>/src            │
 │  applier ◄─────────────────┼── journal, ◄───┼─ staging (build's writes, on disk)       │
 │  (results into your tree)  │   file data    │                                          │
 │  stdout/stderr ◄───────────┼── output  ◄────┼─ build: sh -c CMD in its namespaces      │
 └────────────────────────────┘                └──────────────────────────────────────────┘
```

One binary, `acola`, plays both roles: the client on your machine, and the agent when it runs as
`acola-agent` on the build host (installed in `~/.acola/bin/` by `acola --install HOST`). The
crates (D14): `acola-proto` (wire format, no I/O), `acola-link` (lanes, scheduler, pacing,
compression), `acola-local` (tree server, platform layer, applier), `acola-remote` (FUSE file
system, content store, staging) and `acola` (the binary). Threads and channels, no async runtime.

A run:

1. The client finds the tree root (the nearest directory up with a regular file `.acola` or
   with `.git`, else the current directory) and its tree id, a random 128-bit id
   kept in the client's registry by the root's volume and file id, so a moved tree keeps it
   (D24). Nothing is written into the tree.
2. It starts `ssh -T HOST .acola/bin/acola-agent` over its own ssh master (`ControlPersist=10m`,
   `Compression=no`, the cheapest cipher your ssh configuration allows: D4, D20), so a second run
   starts in about a quarter of a second.
3. Both sides send HELLO at once; the client then pushes the listings from the root down to the
   working directory and sends RUN. Nothing is copied first: the build starts after the
   handshake and one round trip of listings (D2).
4. The agent mounts the tree, starts the build and serves its file system calls, fetching what it
   needs from the client on demand.
5. The build's output streams back as it is written; its file writes come back in the
   background; at the end the client applies the last of them and exits with the build's code.

## The agent and its file system

### Namespaces and the mount

The agent starts the build in its own user, mount and PID namespaces (`unshare --user
--map-root-user --mount --pid --fork`), without root on the host (D23):

- `/dev/fuse` is opened inside the namespace, the file system `fuse.acola` is mounted at
  `~/.acola/work/<tree id>/src` (`nosuid`, `nodev`), and the descriptor is handed to the agent,
  which serves it with the [`fuser`](https://crates.io/crates/fuser) crate (pure Rust, no
  libfuse).
- The mount is visible to the build only. The path is the same on every run of a tree, so
  absolute paths in outputs and in tools' caches stay valid.
- Output directories from `.acola` (`!DIR/` entries of `pull_files`) are bind mounts in the
  namespace from `~/.acola/work/<tree id>/output/`: on the host's disk, kept between builds,
  never sent back.
- The PID namespace ends every process of the build when the session ends. Ctrl-C, SIGTERM and
  SIGHUP go to the build's process group as SIGNAL; whatever still runs 1 s later is killed
  (D21). A second one ends the session at once and stops applying results.
- If the agent's FUSE session ends while the build runs, the build's file system calls fail,
  whatever still runs 1 s later is killed, and the agent says why on stderr (D21).
- If `~/.acola/env/profile` is readable, the build runs as `sh -c` that sources it, then execs
  the command in the working directory below the mount, with standard input from `/dev/null`.
  The client's umask is applied, so new files get the modes a local run would give.

The host needs Linux with `/dev/fuse` usable by the user, unprivileged user namespaces, util-linux
`unshare` and `sh`. FreeBSD and macOS hosts come later behind the same platform layer.

### What the file system serves

The build sees your tree as it is on your machine, fetched lazily (D1, D10):

- **Whole directory listings.** The first lookup in a directory fetches its whole listing, every
  entry with its attributes (paged above 4096 entries, the wanted name's page first). With the
  complete listing the agent answers lookups of missing names itself, and those dominate include
  paths and module searches: 50 lookups in a new directory, 40 of them missing, send one request.
- **Kernel caching.** Entries, attributes and negative entries (names that do not exist) get
  kernel timeouts of an hour, so a known file's system calls never reach the agent. `open` never
  goes over the network, the page cache is kept across opens, and `readdir` is answered from the
  listing and cached by the kernel. READDIRPLUS is always on, so a listing's `stat`s need no
  lookups.
- **Content on demand.** A file up to 256 KiB comes whole on its first read; a larger one in
  256 KiB chunks, with a sequential readahead window that doubles up to 32 chunks. Concurrent
  reads of one file are coalesced into one request. A request is answered once all its
  pieces have arrived, in whatever order. The client reads and sends a reply one chunk at a
  time, so a large file never sits whole in its memory. Content lives in a RAM store with LRU
  eviction; source content is never written to the host's disk.
- **Edits during a session.** Content that arrives at another version than the attributes makes
  the agent ask for the new attributes before any reader gets it, and the kernel drops what it
  held of the file. If its size changed, or its old content was partly read, its reads fail with an
  I/O error for about a second and acola names it: a program that took the old size could read a
  cut file. A session that waited for another build of the tree asks for its listings again.
- **Symlinks** travel with the attributes; hard links are two names with one file id.
- **Requests answered later.** A request whose data has not arrived waits for it without holding
  up the others (replies are deferred, directory operations run in parallel).
- **The build's own changes.** Outside the overlay mode (the default on Linux build hosts, where
  writes go to an overlay's upper layer and come back at the build's end), writes go to staging
  on the host's disk (below) and are read back from there; listings show the session's creates,
  renames and unlinks over the local listing. Link counts, ctimes, atimes and the 255-byte name
  limit behave as on a local disk.

FUSE options the kernel offers are used, and a missing one is skipped, never failing the mount
(D10). Writeback caching, passthrough, FUSE over io_uring and cloned queues are later work (M6).

## The native protocol

### Frames, messages and compatibility

The client and the agent talk over one byte stream, the ssh session's stdin and stdout (D4).
Each direction is a stream of frames:

```text
len varint | type u8 | flags u8 | body
```

- Bodies are a message's fields in a fixed order, as varints and length-prefixed bytes, encoded
  by code generated from one message table in `acola-proto`; the same table generates the
  property tests, the fuzzed decoder and [protocol.md](protocol.md). Malformed input is
  an error, never a panic.
- Paths never travel. Objects are NodeRefs: the local file id (the inode number), or a remote id
  with the top bit set for objects the build created and the client has not applied yet. The
  client opens a name relative to its parent without following links or crossing mounts, so
  nothing outside the tree can be addressed (D3).
- A release works with every peer release of the past 12 months, older or newer, in both
  directions: the client and the agent are installed at different times. Fixed fields never
  change; new fields are tagged fields an older peer skips; new messages and capabilities are
  agreed in HELLO, which carries the protocol version, each side's message codes, capabilities
  and the host's system and architecture (D5).

The messages by direction and priority class (D7):

| Class | Local → remote | Purpose |
|---|---|---|
| C0 control | HELLO, ACK, PING, PONG, RUN, SIGNAL, APPLIED, BYE | session, pacing, the command |
| C1 demand metadata | DIR, ENTRY, ATTR, VALID, ERR | a build process is blocked |
| C2 demand data | DATA | a build process is blocked |
| C3–C5 pushes | DIR without a request, PLAN, pushed DATA | the listings before RUN; predictions later (M3, M4) |

| Class | Remote → local | Purpose |
|---|---|---|
| U0 control | HELLO, ACK, PING, PONG, EXIT, BYE | session, pacing, the exit code |
| U1 demand | GETDIR, LOOKUP, GETATTR, READ, IO | the build's requests, and its stdout and stderr |
| U2 hints | TOUCH, HAVE, DECLINE | steering pushes (M3, M4) |
| U3 journal | CREATE, MKDIR, SYMLINK, LINK, UNLINK, RMDIR, RENAME, SETATTR, CLOSE_WRITE | the build's changes, in order |
| U4 result data | WDATA | content of the build's writes |

CACHE_DELTA, INVAL, PROMOTE and VALIDATE belong to the metadata cache and predictive push (M2–M4);
CONNECT and AUTH to direct sockets without ssh (M5).

### Scheduling, pacing and compression

The link layer (`acola-link`) keeps a WAN link full without making the build wait behind it:

- **Priority classes** (D7) are strictly ordered, so demand always goes before bulk. Within a
  class the shortest remaining job goes first, with aging and round-robin across files, so one
  large file cannot starve the others. File data is cut into bulk frames of 8–256 KiB (about 4 ms
  of link time); a demand frame waits behind at most the one bulk frame being written. The DATA
  messages answering one read leave in offset order.
- **Pacing** (D8) is BBR-like and runs above ssh. The receiver acknowledges bytes received every
  16 KiB or 5 ms; the sender keeps the minimum round trip and the delivery rate, allows bulk
  classes at most twice the bandwidth-delay product in flight (control and demand 64 KiB more),
  and probes for more bandwidth every 8 round trips. With no standing queue in ssh's or TCP's
  buffers, a demand request costs about half a round trip plus one bulk frame.
- **Compression** (D6) is decided per frame: a zstd stream per direction (level 1, 3 or 6) on
  slow links, LZ4 per frame on fast ones, raw where compressing would not shorten delivery,
  from the measured link rate and codec speeds.

### Command and output

RUN carries the command's arguments, the working directory as a NodeRef, the variables your ssh
configuration sends (`SendEnv`) and the umask (D21). IO frames carry stdout and stderr as two
streams in class U1, in the order the agent read them; acola writes them to its own stdout and
stderr, on a thread of its own with up to 1 MiB queued. The agent stops reading the build's pipes
while 1 MiB of output waits, as a slow terminal would, and a stdout that blocks stops the reading
of further output, so the agent waits too; Ctrl-C still reaches the build. A stream that fails
takes no more output and the build goes on; a closed pipe is not a failure. EXIT, with the exit
code and the statistics, leaves only after the last output frame and the last result. acola's
exit code is the build's, 128 + N for signal N, 70 when a result could not be sent back or
applied or the output could not be written, 255 when the connection was lost or EXIT carries a
code outside 0–255 (or none).

## Results: copying back

The build's writes complete on the host's disk and stream back while it runs. In the overlay mode,
the default on Linux build hosts, files do on Linux and FreeBSD hosts, and the rest comes back at
the build's end. acola exits only
once your tree has them all, unless a result cannot be applied (70) or the connection is lost
(255) (D13).

### On the build host

- Writes go to the session's staging directory, `~/.acola/work/<tree id>/staging/<session>/`
  (mode 0700, files created with `O_EXCL`, opened with `O_NOFOLLOW`); the first write to an
  existing file copies it there, and goes on once every byte of the file has arrived. A file
  listed as empty is copied too, unless the open truncates it: it may have content by now.
  Appends (`O_APPEND`) go to the end of the staged file. One at a size the kernel may have
  wrong goes with direct I/O; the agent cannot always tell, so it errs towards direct I/O (D13
  says what that leaves). `write` and `close` never wait on the network.
- Every change goes into an ordered journal: CREATE, MKDIR, SYMLINK, LINK, UNLINK, RMDIR, RENAME,
  SETATTR. A file is journaled 100 ms after its last close with CLOSE_WRITE, which refers to its
  staged content. So write-then-rename journals CREATE, RENAME, CLOSE_WRITE, then SETATTR with
  the build's mtime, and the content travels once.
- An upload is cancelled when the build unlinks the file, or renames another file over it, before
  it has gone; a write during its upload goes to a copy.
- That copy, and a copy-up from content already in the agent's store, run on a thread of their
  own: the open that needs it waits, the build's other requests do not.
- A file of 1 MiB or more carries its BLAKE3 hash in CLOSE_WRITE. The client keeps the file it
  would replace when size and hash match, and answers in APPLIED; content follows only for a
  file the client does not have. This is the only per-file round trip, and those round trips
  overlap with each other and with other uploads.

### Streaming

Uploads are streamed, not acknowledged file by file. An upload thread tops class U4 up to at
least 2 MiB of WDATA, in pieces of 1 MiB, and does so again as soon as less than 1 MiB is left,
woken by the lane's writer as it cuts frames; the link layer paces them by the byte-level ACKs
above, so results fill the link's spare capacity while the build's demand requests and output
keep going first. A file's content may be split across many frames and interleaved with other
files' (round-robin within the class).

### On your machine

The applier (`acola-local`) applies the journal in order:

- Content goes to a temporary file `.acola-<content id>-<random>.tmp` in the target directory.
  Once all of it has arrived, the mode and mtime are set and it is renamed into place (with
  `RENAME_NOREPLACE`, `RENAME_EXCL` on macOS, for a new name), so a new or replaced file is
  either complete or absent (a file with other hard links is rewritten in place, below).
  Listings and lookups leave the temporary files out.
- A file still waiting for content does not hold up the journal: later renames, mode changes and
  times are recorded and applied when it lands. APPLIED reports progress back to the agent.
- A directory the build gives a mode without the owner's read, write or search permission keeps
  all three until the end of the run, so files still on their way into it can be placed; it gets
  its mode then, also after a second Ctrl-C.
- The applier runs on a thread of its own, in the order results arrive, so hashing a large output
  or rewriting a file in place does not hold up the build's requests or its output. Only when
  64 MiB of results wait for it does reading from the agent pause, requests included.
- Times pass through unchanged in both directions, so git, make and other tools that compare
  them see the build's times.
- Setuid and setgid are dropped from the modes the build sets, and from a file whose content the
  build replaces, unless the user runs with `--keep-setid`. A file whose content stays as it is
  keeps the bits it already has, unless the build removes them. Setgid stays on a directory,
  where it only gives new files the directory's group. The option is the client's alone, never `.acola`,
  which is in the tree the build writes.
- A rewritten file with other hard links is written in place once all its content is there, so
  every name gets it.
- A file changed here during the build is kept. The client remembers each file's mtime and size as
  it first showed them to the agent, or as it left them itself after changing a file that had not
  changed; showing an edited file again does not replace that, so the build's content for it is
  refused even if the build read the edit. Only the listings a session asks for again after waiting
  for another build, before its own starts, replace it. When the build rewrites, truncates, sets the times of,
  removes or renames over a file that now differs, or one the agent was never shown, the operation
  fails and acola exits 70: the file stays as it is. Content the build wrote for it goes beside it
  as `<name>.acola-build-<content id>`, also after a refused removal; after a refused truncation or
  time change the build's later changes to it, content included, are skipped. A file the build
  renamed over it stays at its old name.
- Results that cannot be applied are collected, not fatal on the spot: two names differing only
  in case on a case-insensitive volume, a path over the Mac's PATH_MAX, a name the local system
  rejects. They are listed by path at the end, and acola exits 70 even if the build succeeded.

### The end of a run

When the build exits, the agent journals the last written files and sends the remaining output,
journal and uploads, then EXIT. The client applies everything, sends BYE and exits with the
build's code. A lost connection kills the build; the client keeps every file applied so far, each
whole, lists what is missing and exits 255. A thread of the link that panics stops that side's
link, and the other side sees the connection end.

What does not come back: output directories, which stay on the host's disk, and anything with
`-R`, which serves the tree read-only (writes fail with EROFS). The client applies nothing in such
a session: a journal operation or WDATA from the agent ends it as lost (exit 255).

## Not built yet

The design covers more than M1; the [execution plan](../openspec/reference/project/execution-plan.md)
orders it:

- **M2**: an encrypted metadata cache per tree on the host, validated from the local change
  journal (FSEvents) in the first flight, and kept outputs, so warm and incremental builds read
  last build's outputs on the host instead of over the link (D11, D25).
- **M3, M4**: predictive push from previous runs' access traces, changed files, directory
  structure and references in the sources, into bandwidth the build does not use (D12).
- **M5**: direct TLS sockets without ssh, a trusted mode and a LAN profile (D16–D19).
- **M6**: more lanes, threads and kernel paths (passthrough, io_uring) where measurements show a
  gain (D9, D28).
