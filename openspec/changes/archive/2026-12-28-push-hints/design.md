# Design: Push hints

Marks: **[v]** checked, with how and when; **[?]** still to check, with the task that checks it.

## Context

native-protocol D12 source 6, pattern push (archived change `2026-12-06-file-push`), pushes the
contents of the files `.acola`'s `push_files` names. With `**/Kconfig*`, Linux `defconfig`'s
config step over a 113 ms WAN link went from 219 s to 11 s [v] (tests/bench/linux-wan.md,
2026-12-06). The pattern was found by reading Kconfig's `source` lines; the evidence in
`--stats` was only `stall_data_ns`, a sum over every read, parallel or not (1,230 s in a 472 s
build).

What the agent and the client know today [v] (code, 2026-12-06):

- The agent times every FUSE operation that may wait (`fs.rs`, `timed`) and adds the time to
  `stall_meta_ns` or `stall_data_ns`; it keeps no record of which operation or node waited.
- EXIT carries named counters (`stats`); `--trace-out` logs one line per message, with no paths.
- The client's node table (`acola-local`, `node.rs`) keeps every name a listing showed, with the
  size of each regular file as shown. With the breadth walk on, that is the whole tree.

**Goals:** after a build, name the reads it waited on one after another, and the `push_files`
patterns that would remove most of that wait, with what each costs.

**Non-Goals:** applying the patterns (the user adds them to `.acola`); predicting from content
(task 7.6, reference scanners); trace replay (task 7.3).

## Decisions

### H1. The wait log, on the agent

- An operation waited on the link when its answer comes while the agent handles a message from
  the client (a DIR, DATA or ERR, asked for or pushed). An answer from the store or the node table
  comes at once, and one after a copy-up comes from the copy's thread: neither is logged.
- The agent logs only when RUN asks for it (H2); the client asks only with `--stats` or
  `--trace-out`, so other builds pay nothing.
- Logged: LOOKUP and OPENDIR, as a wait for a listing on the directory; OPEN and READ, as a wait
  for data on the file. An OPEN for write that copies the file up from the local side is logged
  too: a pushed file would serve the copy. Other writes are not logged: `push_files` cannot help
  them.
- A record: the node's NodeRef as the client knows it, the kind, the start and the wait, in
  microseconds since the file system started.
- At most 262,144 records (8 MiB in memory, about 4 MB in EXIT at about 15 bytes each, under the
  16 MiB frame limit); later waits are counted in `waits_dropped` and not logged. A Linux
  `defconfig` makes about 10,000 data waits [v] (`data_misses`, linux-wan.md, 2026-12-06).

### H2. On the wire

- RUN gets tagged field 2, `log_waits: bool`. EXIT gets tagged field 1, `waits: Vec<Wait>`, with
  `Wait { node, kind: ItemKind, start_us, wait_us }`, sent when RUN asked. Both are sent once, so
  tagged fields fit (protocol.md, Compatibility), and both are safe to ignore: an older agent
  logs nothing and sends no waits, and the client then prints no hints; an older client neither
  asks nor reads them. No capability is needed.

### H3. Serial share

- The client sweeps the waits in start order. Over each stretch of time where k waits are in
  flight, each gets 1/k of it as its serial share. The shares sum to the time at least one wait
  was in flight: how long the build sat on the link.
- A chained read is a wait whose serial share is at least half its length: it was mostly alone on
  the link, so the build was serialized on it. A config step reading Kconfig files makes only
  those; `make -j32` reading headers makes few.
- `--stats` reports, for data and for listings, the waits, the chained ones, their summed wait
  and their serial share (serial against overlapped), with the agent's directory requests beside
  the listings; and the serial share's part of the build's time (RUN to EXIT, on the client; it
  includes sending EXIT's log, a few MB at most).
- Listing waits are removed by the breadth walk, not by `push_files`. When their serial share is
  at least the data waits' and passes the floor of H4, the hint says so instead of naming
  patterns: turn breadth on, or, with the walk on, that it reached those directories after the
  build.

### H4. Candidates and their ranking

- Only data waits on files of the local tree count (a node the agent created has no local path),
  and not those on files that `push_files` already names, with the walk on or off: pushing them
  again changes nothing.
- Candidates, from the path of each such read (a stem or an extension is credited with every
  read whose name or a directory above it matches, as the walk's directory rule pushes):
  - name stem: the name up to its first `.`, as `**/STEM*` (`Kconfig.debug` → `**/Kconfig*`,
    `Makefile.inc` → `**/Makefile*`); not for a name starting with `.`;
  - extension: the part after the last `.`, as `**/*.EXT` (`bsd.prog.mk` → `**/*.mk`);
  - subtree: each directory above the file, as `DIR/**`;
  - a path with glob syntax (`*?[]{}\`), a `"` or a control character in it gives none.
- A candidate's saving is the sum of the serial shares of the reads it names, for files that a
  push would carry: 256 KiB or smaller (F2 of file push).
- Its cost is the bytes it would push: every file of the tree it matches, from the client's node
  table, outside the output directories, that is not empty, at most 256 KiB, and not pushed
  already by `push_files` or by a hint ranked above it. Over the time
  the link takes to send them, at its measured rate to the agent (1 MB/s when it has none): the
  push shares the link with the build's own reads, below them.
- No candidate is skipped for its bytes alone: the client has no push cap (change
  `push-uncapped`), and the agent's store bound is unknown to it. A costly one loses on its push
  time, and its MB stay in the hint.
- Ranking is greedy: the candidate with the highest saving minus cost wins; the reads its
  compiled pattern matches leave the others' savings, and the others are counted again without
  the files it pushes; repeat. Until a candidate is counted again its cost may have fallen by up
  to the bytes ranked since, so it is ranked with that lowest cost and counted before it is
  rejected. A hint's waits and files read are those of files a push would carry. It stops after
  10 or when the best nets under 1 s or under 1% of the build's time. `**/Kconfig*` and
  `arch/**` overlap; the second is shown only if it still pays after the first.
- Counting the tree's files per candidate scans sorted lists: the names (a stem is a prefix
  range), the extensions, and each directory's subtree totals, computed once. That estimate
  misses files below a directory the pattern names (F1 of file push), so a candidate about to
  be ranked first is counted again with the compiled pattern and the directory rule, and ranked
  again with that cost; a test checks each hint against the matcher. That count matches only
  the files the pattern can name, found through indexes built once (each path component, each
  component's extension, the paths in byte order for a subtree).
  A candidate's saving is summed again only after a hint is ranked. Paths that are not UTF-8
  are left out of both.
- With the breadth walk off the node table holds only the directories the build listed: costs are
  then a lower bound, and the hints say so, and that `push_files` needs the walk on.

### H5. Output

- `--stats`, two lines:
  `chained reads: data N of N waits (S s, S s serial), listings N of N (S s, S s serial; N
  directory requests); serial wait S s, P% of S s`
  `push_files hints: "**/Kconfig*" saves ~S s for M MB; "…" …` (at most three; `none` when
  none pays; the breadth advice of H3 when listings dominate). The first line ends with `; N
  waits not logged` when the log was full. With an older agent one line, `chained reads: - (no
  waits from the agent)`; when the connection ended before EXIT, `chained reads: - (the
  connection ended before EXIT)`.
- `--trace-out`, appended once the build ends as a block after a `# push hints` header, in the
  trace's line format with `W` and `H` in the direction column:
  `T W data|listing WAIT_MS SERIAL_MS PATH` per wait (T is the agent's start time of the wait in
  seconds), then `0 H SAVED_S BYTES FILES WAITS FILES_READ PATTERN` per ranked candidate (path
  and pattern last, line breaks escaped, `.` for the root). The trace's file handle is kept from
  the session, so the lines go to the same file.

### H6. Where the code is

- `acola-remote`: the log, in `fs.rs` beside the stall counters.
- `acola-local`: `Tree::path_of` and `Tree::files`, the regular files of the node table with
  their sizes.
- `acola-tools`: `hints.rs`, pure: serial shares, candidates, ranking and the output lines, fed by
  records and a file list; unit-tested with a fake log.
- `acola`: the session asks for the waits and keeps EXIT's waits and the build's time; `lib.rs`
  resolves the paths and writes the lines.

## Risks / Trade-offs

- [The estimate is optimistic: a pushed file may arrive after the build reads it] → the walk
  pushes in breadth order below demand; the measured rows (task 2.1) compare the estimate with the
  real gain.
- [A subtree pattern pushes files the build never reads] → its cost counts every file it
  matches; the `never read` count in `--stats` shows it afterwards.
- [The log grows with a long build] → the record cap; a dropped count in `--stats`.

## Verification

- [v] Serial shares, chained reads, candidates, ranking and the glob semantics of the counts:
  acola-tools unit tests with a fake log and file list (2026-12-06).
- [v] The agent logs a wait for a read on the link and none for a store hit, and counts the waits
  past its cap: agent unit test with a fake upstream (2026-12-06).
- [v] A functional run from the client over a WAN link (a loop reading this repository's
  sources one after another) reported 57 chained reads, 92% of the run, and suggested
  `crates/**` (2026-12-06).
- [v] The smoke suite against a Linux build host passes with this change's client and agent
  (2026-12-06).
- [v] RUN's and EXIT's new fields round-trip and an older decoder skips them: the proto property
  tests (2026-12-06).
- [v] Linux `defconfig` cold over a WAN link without `push_files` suggests `**/Kconfig*` first,
  saving 225 s against 222 s measured in the config step; with it, no Kconfig hint is left and
  the config step holds 12.7 s of serial wait in all (tests/bench/linux-wan.md, 2026-12-07).
- [v] FreeBSD kernel-toolchain without `push_files` suggests `contrib/bmake/**` (112 s) and
  LLVM subtrees; buildkernel `**/module*` (21 s) and smaller ones (tests/bench/linux-wan.md,
  2026-12-07).
