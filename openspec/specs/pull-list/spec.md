# pull-list Specification

## Purpose
Which of a build's results come back to the client and which stay on the build host: one list,
`pull_files`, for both, in plain mode and in the overlay mode.

## Requirements
### Requirement: One pull list
`pull_files` SHALL start from everything the build writes. An entry starting with `!` SHALL keep
what it names on the build host, a later entry without `!` SHALL take part of it back, and the
last entry that names a file, or a directory above it, SHALL decide.

#### Scenario: Cargo target
- **WHEN** `.acola` has `pull_files = ["!target/", { pattern = "target/release/*", kind =
  "executable" }]` and a Cargo build runs
- **THEN** the release executables are in the local `target/release/`, nothing else under
  `target/` is local, and every other file the build writes comes back

#### Scenario: Nothing kept
- **WHEN** `.acola` has no `pull_files`
- **THEN** every file the build writes comes back

### Requirement: Kept entries by mode
In the overlay mode every `!` entry SHALL stay on the host, directories and file globs alike. In
plain mode a `!` entry ending in `/` or `/**` SHALL be an output directory; any other `!` entry
SHALL apply only inside output directories, and on a Linux or FreeBSD build host acola SHALL
warn once of an entry that may name files outside them.

#### Scenario: Objects beside sources
- **WHEN** `.acola` has `pull_files = ["!**/*.o"]` and an in-tree make build runs twice in the
  overlay mode
- **THEN** no `.o` file is local, and the second build compiles nothing

#### Scenario: Plain mode
- **WHEN** the same tree builds with `overlay = false`
- **THEN** stderr says `!**/*.o` keeps nothing on the host in plain mode, and the `.o` files
  come back

### Requirement: Old output keys
`.acola` SHALL refuse `output_dirs`, in its top level and in a preset override, with an error
that names the `pull_files` entries replacing it. `outputs` SHALL be an unknown key.

#### Scenario: output_dirs
- **WHEN** `.acola` has `output_dirs = ["target"]`
- **THEN** acola refuses `.acola`, and the error says to use `pull_files = ["!target/"]`
