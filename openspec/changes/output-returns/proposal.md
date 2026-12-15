# Proposal: Returns from output directories

## Why

Files under `output_dirs` stay on the build host and never come back (native-protocol D23, D25);
locally the directories are empty. That fits intermediates, but most builds also make a few
files the user needs locally: SwiftPM's test bundles under `.build` (about 3 GB per tree in
all), Cargo's `target/release/<bin>`, Maven's `target/*.jar`. Today a tree either lists the
directory and copies those files out by hand in the build command (`cp target/x dist/`, as
`docs/usage.md` suggests), or leaves it out of `output_dirs` and sends every intermediate over
the link and onto the client's disk. For SwiftPM neither works: `swift test --skip-build` on the
Mac needs the test bundle at its own path under `.build`.

`returns` in `.acola` was designed for this (tool-integration T3, native-protocol D25,
overlay-mode V2), and `acola-tools` parses it and decides which paths match
(`Plan::comes_back`), but no build uses it yet: a `returns` in `.acola` has no effect.

## What Changes

- `returns` takes effect: files under output directories that its patterns name come back to
  the client at the same path, while everything else in those directories stays on the build
  host as today. The host keeps its copy for incremental builds.
- Patterns are compiled as `push_files` patterns are (`**`, `*`, `?`, classes and braces),
  relative to the output directory holding the file, with the existing `kind` filter and
  `keep` exclusions; a pattern that names a directory names every file below it.
- They are sent after the build ends from a scan of the output directories, and on Linux build
  hosts also 100 ms after their last close, from a watcher on the host's output directories.
  Results come back by the same journal, uploads and apply as other results, so conflicts with
  local edits follow the existing rules (kept local file, `NAME.acola-build-ID`, exit 70).
- A file unchanged since it last came back is not sent again (a manifest on the host, then the
  existing hash check for files of 1 MiB or more). A returned file the build removed on the
  host is removed locally if the local copy is still the one acola put there.
- One name and one pattern model with overlay-mode: `outputs` (`output_dirs`) says what stays
  on the host; `returns` says which of those files also come back, and stay. "Copy-back" keeps
  overlay-mode's meaning: results that leave the upper layer.
- `--stats` counts returned, unchanged and removed files.
- The setting is not named `copy_back`: that would give overlay-mode's copy-back, which moves
  results off the host, a second meaning.

## Capabilities

### New Capabilities

- `output-returns`: which files of output directories come back, when, where they land, what
  is not sent again, and how removals and local edits are handled.

### Modified Capabilities

None. remote-build's "Output directories stay on the build host" (in native-protocol) already
says only what `returns` names comes back; this change implements it.

## Impact

- Code: `acola-tools` (directory patterns in `comes_back`, a warning for patterns written from
  the tree root), `acola-remote` (the returns scan, its manifest, the watcher on output
  directories, replay into the result path, removals), `acola` (RUN carries the rules,
  `--stats`), `acola-local` (no change expected beyond reporting).
- Protocol: no new messages; RUN carries the return rules as overlay-mode's RUN carries
  `outputs`.
- Docs: `docs/usage.md` (output directories, its table's last column), native-protocol design.md
  D25 and task 6.8, tool-integration T3's SwiftPM row (`returns` instead of `fetch`, that
  change's call).
- Steps: S6 (openspec/reference/project/execution-plan.md), native-protocol task 6.8.
- Related: overlay-mode (same host state and watcher; its V6 host-output check must not drop a
  file because it came back), and the planned change that builds at the client's path (needed
  for returned files with host paths baked in).
