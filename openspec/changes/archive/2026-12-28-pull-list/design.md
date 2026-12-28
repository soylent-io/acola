# Design: one pull list

## Context

- Today: `outputs` (alias `output_dirs`) lists directories and `**` file globs that stay on the
  build host; file globs apply only in the overlay mode (overlay-mode V2). `pull_files` names
  files of those that come back, `!` excluding, last match deciding (pull-files P2). Presets add
  output directories and pull rules (tool-integration T3); `[preset.NAME]` replaces them.
- Equivalent today: `["**", "!<each outputs entry>", <pull_files entries>]`, last match wins.
- Output directory forms: a path (last component may be a glob, `cmake-build-*`), `{ marker,
  dir }` (`target/` beside each `pom.xml`), `{ dir, var }` (out of tree, under the output root,
  named to the tool by a variable).

## Decisions

### L1. The list

- `pull_files` starts from everything the build writes. `!PATTERN` keeps what it names on the
  build host; a later `PATTERN` takes part of it back. The last entry that names a file, or a
  directory above it, decides. Patterns keep pull-files P2's syntax and `kind`.
- A `!` directory entry (L3) only makes an output directory: inside one, only what an entry
  without `!` names comes back, wherever that entry is in the list. So a preset's pulls inside
  its directory still apply when `.acola` names the directory again. A `!` directory inside an
  earlier one of the same list also stays a pull rule (`["!build/", "build/**",
  "!build/cache/"]` keeps `build/cache/`). The other `!` entries stay in the pull rules in order;
  a trailing `/` on one that is no directory (`!**/.deps/`) is dropped.
- An entry without `!` that names nothing kept on the host is warned of, as a `pull_files`
  pattern outside every output directory is now.
- The client sends RUN's `pull_files` without the directory entries, which `outputs` carries.

### L2. Overlay mode

- Every `!` entry stays on the host: one ending in `/` or `/**` as an output directory; any
  other as a file glob, matched from the tree root against a path and the directories above
  it, so `!config.log` and `!**/*.o` both keep files. The client derives RUN's `outputs` and
  `output_globs` from the `!` entries; the agent and protocol are unchanged.
- A glob whose fixed leading components lie inside an output directory (`!target/release/deps`,
  `!build/**/CMakeFiles/**`) keeps nothing more there: it is a pull rule only, not sent in
  `output_globs`. Only the tree's own entries are sent: a preset's apply in its directories.
- A glob keeps what it names and what is below it, so a later entry can take back a file below
  a kept directory (`["!**/CMakeFiles", "**/CMakeFiles/*.json"]`).
- A file a later entry takes back comes back and stays on the host, as overlay-mode V2 says of
  a file `pull_files` names.

### L3. Plain mode

- A `!` entry ending in `/` or `/**` is an output directory, bind-mounted at its path; its last
  component may be a glob, as now. A directory inside another one is not mounted on its own.
- Any other `!` entry applies to the pull inside those directories (`!target/release/deps`).
  One that may name files outside every output directory (L2's `output_globs`) keeps nothing in
  plain mode, with one warning per entry from the namespace script's `--output-dirs`:
  `pull_files `!**/*.o` keeps nothing on the host in plain mode; a directory ends in `/``.

### L4. Table forms

- `{ pattern = "!target/", marker = "pom.xml" }`: the directory beside each file matching
  `marker`, at any depth.
- `{ pattern = "!obj/", var = "KBUILD_OUTPUT" }`: `var` makes it out of tree, under the output
  root, named to the tool by the variable, as `{ dir, var }` is now (decided 2026-12-19).
- `/` and `/**` at the end mean the same, in both modes.

### L1a. What stays and what comes back

- Everything the build writes lands on the host first (staging, or the overlay's upper layer).
  What a `!` entry keeps stays there and does not come back; everything else comes back and
  leaves the host, so the local tree stays what the next build sees (overlay-mode V3, V9).
- `push_files` keeps its own `!` entries, which exclude from what is pushed ahead; the two
  lists share the pattern syntax, not their meaning.

### L5. Old keys

- Decided 2026-12-19: `outputs`, never released, is dropped: `.acola` refuses it as any unknown
  key. `output_dirs`, in `.acola` and in `[preset.NAME]`, is refused as `returns`, `keep` and
  `fetch` are now, with the `pull_files` entries that replace it in the error, ready to paste
  (`output_dirs = ["target"]` → `pull_files = ["!target/"]`, a marker form as its table form, a
  `**` file glob without the `/`), ahead of the table's own `pull_files`; for a preset table the
  line says which.

### L6. Presets

- Presets keep their output directories and pull rules as they are (presets are not wired into
  the binary yet); the user's entries go after them.
- `pull_files` in `[preset.NAME]`: its `!` directory entries, if any, replace the preset's
  output directories; its other entries, if any, replace the preset's pull rules. So
  `pull_files = ["!out/"]` moves CMake's directory and keeps its pulls.

## Risks

- A `!` entry with a typo keeps nothing and the files come back: the L1 warning covers
  positive entries only. Accepted: the files come back, which shows the typo; nothing is lost.
- A `!` entry without the trailing `/` (`!target`) is a file glob, not an output directory: it
  keeps `target/` in the overlay mode, and plain mode warns that a directory ends in `/`.
