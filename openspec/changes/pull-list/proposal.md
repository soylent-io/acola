# One pull list

## Why

`.acola` says what stays on the build host in two places, `outputs` (alias `output_dirs`), and
what comes back from there in a third, `pull_files`. Read together they are one rule list:
everything the build writes comes back, `outputs` entries stay on the host, and `pull_files`
takes some of those back again. Three keys for one decision invite mistakes (a `pull_files`
pattern outside every output directory, a file glob that only the overlay mode honours) and
make presets and overrides harder to explain.

## What Changes

- `pull_files` becomes the only list. It starts from everything the build writes; an entry
  starting with `!` keeps what it names on the build host, and a later entry without `!` takes
  part of that back. The last entry that names a file decides, as now.
- In the overlay mode every `!` entry stays on the host, directories and file globs alike.
- In plain mode a `!` entry ending in `/` or `/**` is an output directory, bind-mounted as
  `output_dirs` entries are now. Any other `!` entry applies only inside those directories;
  where it names nothing there, plain mode skips it with a warning.
- **BREAKING**: `output_dirs`, in `.acola` and in `[preset.NAME]`, is refused, with the
  `pull_files` entries that replace it in the error. `outputs`, never released, is dropped.
- `pull_files` in `[preset.NAME]` replaces the preset's output directories with its `!`
  directory entries and its pull rules with the others.
- RUN and the agent stay as they are: the client derives the output directories and file globs
  it sends from the list.

## Impact

- Affected specs: new capability `pull-list`. It supersedes overlay-mode's "Host outputs by
  pattern" and pull-files' "Pull patterns" and "Pull files from output directories"; both
  changes take this wording before they are archived.
- Affected code: `acola-tools` (config, plan, presets, pull rules), the client's RUN, docs
  (`docs/usage.md`), the smoke suite's `.acola` files.
