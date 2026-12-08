# Proposal: Push uncapped

## Why

File push (archived as `2026-12-06-file-push`) stops after 64 MiB of contents in a session. Over
a WAN link that cap now costs more than it bounds (tests/bench/linux-wan.md, "The whole corpus,
with presets"): the FreeBSD presets name about 72 MB, so kernel-toolchain still waited on 1,947
files a preset names that the cap left out, 109.5 s serial, one round trip each. Push hints rank
against the room the cap leaves, which the presets had used up, so both FreeBSD rows printed
`push_files hints: none` while 192 s and 177 s of serial wait remained. Linux `defconfig`'s top
hints (`include/**`, `arch/x86/**`) with `**/Kconfig*` come to 63.9 MB, just under it.

## What Changes

- The breadth walk pushes every file `push_files` names, with no cap a session. Files over
  256 KiB, files in output directories, files pushed already and files the build has read stay
  skipped.
- The agent's bound stays as it is: it keeps pushed contents only while they fit in half its
  content store and drops the rest, counted in `--stats`.
- Push hints rank candidates without a room: a pattern is suggested when the wait it removes
  outweighs its push time, and its MB stay in the hint. Files a preset names count as pushed.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `predictive-push` (native-protocol): pattern push loses its 64 MiB cap a session.

## Impact

- Code: `acola-local` (the walk's file queue), `acola-tools` (the hints' ranking), `acola`
  (wiring).
- Protocol: none.
- Docs: `docs/usage.md`; native-protocol design.md D12 source 6; push-hints design.md H4.
- native-protocol task 7.13 is this change's tasks. Order: needs file push (7.9) and push hints
  (7.12).
