# Design: Push uncapped

Marks: **[v]** checked, with how and when; **[?]** still to check, with the task that checks it.

## Context

- The walk queues a named file only while the bytes queued in the session stay within
  `FILE_CAP`, 64 MiB (`acola-local`, `breadth.rs`) [v] (code, 2026-12-07).
- The agent keeps a pushed file only if its content store takes it without evicting anything
  and stays at most half full; otherwise it drops it and counts it in `push_dropped`, which
  `--stats` shows as `dropped` [v] (code, `store.rs` and `fs.rs`, 2026-12-07). The store is 25%
  of the build host's RAM, at least 64 MiB and at most 4 GiB, so pushes get 32 MiB to 2 GiB.
- Push hints rank against `room = 64 MiB - bytes push_files names` (`acola-tools`, `hints.rs`)
  [v] (code, 2026-12-07).
- Over a WAN link, with the FreeBSD presets of tests/bench/linux-wan.md ("The whole corpus, with
  presets") [v] (2026-12-06, de51453, recorded at fe633f9):
  - the presets name about 72 MB in their five subtrees alone;
  - kernel-toolchain pushed 7,920 files (67.0 MB) and made 1,947 waits (109.5 s serial) on files
    a preset names that the cap left out; buildkernel made 174 (4.8 s);
  - both rows printed `push_files hints: none`: the presets left no room.
- Linux `defconfig`'s hints `include/**` (44.3 MB) and `arch/x86/**` (12.4 MB) with
  `**/Kconfig*` come to 63.9 MB [v] (same section).

## Goals / Non-Goals

Goals: every file `push_files` names reaches the build host while its store has room; hints that
rank on time saved against push time alone.

Non-goals: a setting for a cap; the waste cap of native-protocol D12, which needs the scheduler
of task 7.1; telling the client the agent's store bound.

## Decisions

### U1. No cap on the client

- The walk queues every named file under 256 KiB, once, and none the build has read; the queue
  keeps no byte count.
- The agent's bound (half its store) is the only bound. It already holds on every host, and the
  client cannot know it better: the store's size is the build host's.
- Alternatives: a larger cap, or one in `.acola`. Each is a number the user would tune per tree
  and host by reading `--stats`; the store bound already follows the host.
- The flood risk of a broad pattern is accepted. Pushes run in C4, below the build's reads and
  the listings, and wait for room in C4 before each file, so a broad pattern delays a request by
  at most the C4 bytes in flight (under 256 KiB); it costs link time and the agent's drops. `--stats` shows both: files and bytes pushed, and
  pushed files stored, dropped, read and never read (F4 of file push), so a pattern that pushes
  much it never reads shows as low precision.

### U2. Hints without a room

- A candidate is ranked by the serial wait it removes less its push time at the link's rate
  (push-hints H4); no candidate is skipped for its bytes. A costly one loses on its push time,
  and its MB stay in the hint, so the user sees what it costs.
- Files a preset names count as pushed, as before: with no cap they are.
- The agent's store bound is not modelled: the client does not know it. The estimate in
  `docs/usage.md` already assumes each pushed file arrives; it now also assumes the store keeps
  it, and the `dropped` count shows when it did not.

### U3. Drops by reason

- The gate's first WAN rows (5715331, 2026-12-08) dropped 2, 2 and 1 pushed files, while the
  store held 17–70 MB, far below its bound. Three later runs with an agent that printed each
  drop's file and reason dropped none [v] (2026-12-08), so the cause was not found.
- The agent counts each drop under one reason, in the order it checks them: not listed; not a
  file; written or copied up by the build; another version or not the whole file; already in
  the store (read on demand first); no room in half the store. `--stats` names the reasons
  that occurred after `dropped`, so any run that drops a file says why.
- With the reasons, the gate's rows at 3f2e4cc dropped one file in three runs, one the build
  read on demand before its push arrived [v] (2026-12-08). Such a drop costs nothing: the agent
  holds the file already. The gate counts it as a pass; any other reason is a failure.
- Agent counters travel by name, so a client and an agent of different versions still agree:
  an older agent sends no reasons and the line shows the bare count.

## Risks / Trade-offs

- [A pattern that names more than half the store pushes files the agent drops] → link time
  spent for nothing, below demand; `--stats` counts the drops. On a host with less than about
  600 MB of RAM, 72 MB of presets exceed half the store.
- [A pattern that names gigabytes keeps C4 busy for the whole build] → it never holds back the
  build's own reads (C1, C2) or listings (C3); the walk's entry cap still ends it.

## Verification

- The gate's presets, as the maintainer chose them, counted as the walk would (files of 1 B to
  256 KiB, a matching directory names every file below it) [v] (the Linux 7.3.7 tarball's listing
  and the FreeBSD corpus commit's git tree, 2026-12-08):
  - FreeBSD `**/Makefile*`, `**/*.mk`, `contrib/bmake/**`, `sys/sys/**`: 8,649 files, 17.6 MB,
    under the old cap, so the FreeBSD rows cannot show its removal. The whole-corpus presets name
    108.3 MB in 10,866 files. With `contrib/llvm-project/llvm/include/**`, added later, the walk
    pushed 39.7 MB in 10,814 files.
  - Linux `**/Kconfig*`, `include/**`, `**/Makefile*`, `arch/**/include/**`: 16,091 files,
    69.7 MB (66.5 MiB), 2.6 MB over the old cap.
- [v] FreeBSD kernel-toolchain and buildkernel with their presets: 386 s and 164 s against 532 s
  and 218 s without `push_files`; one drop, read first (task 2.1, 3f2e4cc, 2026-12-08).
- [v] Linux `defconfig` with its presets pushes 69.7 MB, past 64 MiB, and drops nothing; serial
  wait 103.4 s against 220.5 s (task 2.2, 3f2e4cc, 2026-12-08).
