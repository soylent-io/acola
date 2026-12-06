# Proposal: File push

## Why

With metadata breadth, a cold Linux `defconfig` over a 113 ms WAN link asks for no listings, but
its config step still takes 209 s: `conf` reads about 1,800 Kconfig files one after another, each
read a round trip (tests/bench/linux-wan.md). FreeBSD's bmake does the same with the Makefile,
Makefile.inc and Makefile.depend of every directory it enters: buildkernel takes 637 s over the
WAN against 106 s on the LAN. These build-description files are small (Linux's `Kconfig*`: 1,945
files, 7.2 MB; FreeBSD's `Makefile*`: 7,122 files, 10.8 MB), and the project knows which they are.

## What Changes

- `.acola` gets `push_files`, a list of extended shell patterns (`**/Kconfig*`): `**` crosses
  directories, `*` and `?` stay within one name, and a pattern that names a directory names every
  file below it.
- The breadth walk pushes the contents of matching files after the listing that names them, in C4
  below demand and below listings: files up to 256 KiB, at most 64 MiB in a session, output directories
  skipped, none twice, none the build has read already.
- The agent keeps pushed contents in its content store, which it ignored until now, without
  evicting anything and in at most half of the store. A READ of a pushed file is answered from
  agent memory with no round trip.
- `--stats` reports files and bytes pushed, and pushed files stored, dropped, read and never read.
- The corpus writes `push_files` into `.acola`: `**/Kconfig*` for the Linux rows,
  `**/Makefile* **/*.mk` for the FreeBSD rows.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `predictive-push` (native-protocol): adds pattern push and its setting.

## Impact

- Code: `acola-tools` (the key and its matcher), `acola-local` (the walk pushes contents, a pushed
  READ reply), `acola-remote` (pushed DATA into the store, counters), `acola` (wiring, `--stats`),
  tests/bench/baseline.sh and corpus.toml.
- Protocol: none. Pushed contents are DATA messages with no request id, as D12 already allows.
- native-protocol D12 gets source 6, pattern push; native-protocol task 7.9 is this change's tasks.
- Order: needs metadata breadth (native-protocol 7.8), which it rides on.
