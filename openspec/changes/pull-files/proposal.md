# Proposal: Pull files from output directories

## Why

Files under `output_dirs` stay on the build host and never come back (native-protocol D23, D25);
locally the directories are empty. That fits intermediates, but most builds also make a few
files the user needs locally: SwiftPM's test bundles under `.build` (about 3 GB per tree in
all), Cargo's `target/release/<bin>`, Maven's `target/*.jar`. Today a tree either lists the
directory and copies those files out by hand in the build command (`cp target/x dist/`, as
`docs/usage.md` suggests), or leaves it out of `output_dirs` and sends every intermediate over
the link and onto the client's disk. For SwiftPM neither works: `swift test --skip-build` on the
Mac needs the test bundle at its own path under `.build`.

The setting was designed as `returns` (tool-integration T3, native-protocol D25, overlay-mode
V2) with patterns relative to each output directory, and `acola-tools` parses it, but no build
uses it yet: a `returns` in `.acola` has no effect.

## What Changes

- `pull_files` in `.acola` replaces `returns`: files under output directories that its patterns
  name come back to the client at the same path, while everything else in those directories
  stays on the build host as today. The host keeps its copy for incremental builds.
- Patterns are `push_files` patterns: the same syntax (`**`, `*`, `?`, classes and braces),
  relative to the tree root, and a pattern that names a directory names every file below it.
  `push_files` sends contents to the host ahead of the build; `pull_files` brings outputs back.
  The `kind` filter stays; `!` entries exclude, as in `.gitignore` (the last match decides), and
  replace `keep`. `push_files` takes `!` too.
- They are sent after the build ends from a scan of the output directories, and on Linux build
  hosts also 100 ms after their last close, from a watcher on the host's output directories.
  They come back by the same journal, uploads and apply as other results, so conflicts with
  local edits follow the existing rules (kept local file, `NAME.acola-build-ID`, exit 70).
- A file unchanged since it was last pulled is not sent again (a manifest on the host, then the
  existing hash check for files of 1 MiB or more). A pulled file the build removed on the host is
  removed locally if the local copy is still the one acola put there.
- One pattern model with overlay-mode: `outputs` (`output_dirs`) says what stays on the host;
  `pull_files` says which of those files also come back, and stay. "Copy-back" keeps
  overlay-mode's meaning: results that leave the upper layer.
- acola stands in for a local build: a pulled file lands where a local build would have left
  it, and whatever uses it next runs locally, outside the build. So there is no destination
  setting, and `fetch` (tool-integration T4) goes: one setting brings files back, always to
  their own path; out-of-tree output directories are not pulled from.
- `--stats` counts pulled, unchanged and removed files.

## Capabilities

### New Capabilities

- `pull-files`: which files of output directories come back, when, where they land, what is not
  sent again, and how removals and local edits are handled.

### Modified Capabilities

None here. remote-build's "Output directories stay on the build host" (in native-protocol)
names `pull_files` instead of `returns`.

## Impact

- Code: `acola-tools` (`returns` and `fetch` replaced by `pull_files` in `.acola` and presets, patterns from the
  tree root, directory patterns), `acola-remote` (the pull scan, its manifest, the watcher on
  output directories, replay into the result path, removals), `acola` (RUN carries the rules,
  `--stats`), `acola-local` (no change expected beyond reporting).
- Protocol: no new messages; RUN carries the pull rules as overlay-mode's RUN carries `outputs`,
  and a capability bit says the agent pulls.
- Docs: `docs/usage.md`; native-protocol design.md D25, its remote-build spec and task 6.8;
  tool-integration T3, T4 and its spec (`returns` and `fetch` become `pull_files`); overlay-mode V2 and V3 name `returns` and follow the rename.
- Steps: S6 (openspec/reference/project/execution-plan.md), native-protocol task 6.8.
- Related: overlay-mode (same host state and watcher; its V6 host-output check must not drop a
  file because it was pulled), and the planned change that builds at the client's path (needed
  for pulled files with host paths baked in).
