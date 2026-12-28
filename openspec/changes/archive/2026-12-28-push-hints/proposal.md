# Proposal: Push hints

## Why

File push (archived as `2026-12-06-file-push`) took Linux `defconfig`'s config step over a 113 ms
WAN link from 219 s to 11 s, with `push_files = ["**/Kconfig*"]` in `.acola`
(tests/bench/linux-wan.md). The pattern came from reading the build system: `conf` reads about
1,800 Kconfig files one after another, each a round trip. A user who sees a slow build over a WAN
link cannot tell from `--stats` which reads the build waited on in a chain, nor which pattern
would remove that wait: today `--stats` gives only the sum of all stalls.

## What Changes

- When RUN asks for it (with `--stats` or `--trace-out`), the agent logs each operation that
  waited on the link: its node, kind (listing or data), start and wait. It sends the log at the
  build's end in a new tagged field of EXIT; an older client skips it.
- The client resolves the nodes to paths and splits each wait's time between the waits in flight
  at the same moment: a wait alone on the link is serial, one among 32 counts a 32nd. A read
  whose wait was mostly serial is a chained read.
- From the chained reads it derives candidate `push_files` patterns: name stems (`**/Kconfig*`,
  `**/Makefile*`), extensions (`**/*.mk`) and subtrees (`sys/conf/**`). It ranks them by the
  serial wait each would remove against the time its push would take on the link, counting every
  file of the tree the pattern matches that is not pushed already, and keeps those that save
  more than they cost.
- `--stats` gets two lines: the chained reads and listing waits (count, wait, serial against
  overlapped, the serial wait's share of the build's time), and up to three suggested patterns
  with the seconds saved and the MB pushed, ready for `.acola`; or, when listing waits dominate,
  advice to turn the breadth walk on, or that it came too late.
- `--trace-out` gets the detail at the end: one line per wait, then the ranked candidates.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `predictive-push` (native-protocol): adds push hints.

## Impact

- Code: `acola-proto` (EXIT's tagged field), `acola-remote` (the wait log), `acola-local` (the
  tree's paths and file index), `acola-tools` (the pure analysis: serial shares, candidates,
  ranking), `acola` (wiring, `--stats`, `--trace-out`).
- Protocol: RUN gains tagged field 2, `log_waits`, and EXIT tagged field 1, `waits`; no new
  message, no capability. An older peer skips them; an older agent sends no waits, and the client
  then prints no hints.
- native-protocol D15 gets the hints line; native-protocol task 7.12 is this change's tasks.
- Order: needs file push (native-protocol 7.9), whose patterns it suggests.
