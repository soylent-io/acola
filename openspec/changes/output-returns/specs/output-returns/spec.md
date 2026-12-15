## ADDED Requirements

### Requirement: Returns from output directories
Files under the tree's output directories that the `returns` patterns in `.acola` name SHALL
come back to the client at the same path relative to the tree root, and SHALL stay on the build
host. Patterns SHALL follow `push_files`' syntax, relative to the output directory holding the
file, and a pattern that names a directory SHALL name every file below it. Every other file of
those directories SHALL stay on the build host only, and without `returns` nothing of them SHALL
come back.

#### Scenario: Cargo executable
- **WHEN** `.acola` has `output_dirs = ["target"]` and
  `returns = [{ pattern = "debug/*", kind = "executable" }]`, and `cargo build` runs
- **THEN** the local `target/debug/` holds the built executables and nothing else, the local
  `target/` holds nothing else, and a second build on the host compiles nothing

#### Scenario: Test bundle
- **WHEN** `.acola` has `output_dirs = [".build"]` and `returns = ["*/debug/*.xctest"]`, and a
  SwiftPM package is built for macOS
- **THEN** every file of the test bundle is in the local `.build/<triple>/debug/`, and no
  object file under `.build` is

#### Scenario: No returns
- **WHEN** `output_dirs` lists `target` and `.acola` has no `returns`
- **THEN** the local `target` stays empty

### Requirement: Returns after the build and as files close
Returned files SHALL be sent once the build has ended, from a scan of the output directories,
and acola SHALL exit only after they are applied. On a build host that can watch its output
directories, a returned file SHALL also be sent 100 ms after its last close, before the build
ends.

#### Scenario: Before the build exits
- **WHEN** a build on a Linux build host writes a returned file and then sleeps 5 s before it
  exits
- **THEN** the file is in the local tree before the build exits

#### Scenario: Watcher overflow
- **WHEN** the watcher overflows during a build
- **THEN** every returned file still arrives before acola exits, with the build's last content

### Requirement: Unchanged returns are not sent again
A returned file that is unchanged on the build host and in the local tree since it last came
back SHALL NOT be sent again.

#### Scenario: Second build
- **WHEN** the same build runs again with no local change
- **THEN** `--stats` shows no returned bytes, and every returned file is counted unchanged

#### Scenario: Local copy deleted
- **WHEN** the user deletes a returned file locally and the same build runs again
- **THEN** the file comes back

### Requirement: Removed returns
A file that came back and that the build later removes on the host SHALL be removed from the
local tree when the local copy is still the one acola applied, and SHALL be kept, with a line on
stderr, when the user changed it.

#### Scenario: Build removes an output
- **WHEN** a build removes a returned executable on the host and does not make it again
- **THEN** the local copy is gone after the build

#### Scenario: Local copy changed
- **WHEN** the user changed the local copy of a returned file, and the build removes it on the
  host
- **THEN** the local file stays as the user left it, and stderr names it

#### Scenario: Pattern taken out
- **WHEN** a pattern is removed from `returns` and the build runs again
- **THEN** the files it returned earlier stay in the local tree

### Requirement: Local edits to returned files
A returned file whose local copy changes during the build SHALL be handled as any other result:
the local file kept, the build's file set aside beside it as `NAME.acola-build-ID`, and acola's
exit status 70.

#### Scenario: Edit during the build
- **WHEN** the user rewrites the local copy of a returned file while a build that rewrites it
  runs
- **THEN** the local file keeps the user's content, the build's is beside it, and acola exits 70

### Requirement: Returns in the overlay mode
In the overlay mode, a file that is a host output and that `returns` names SHALL come back and
SHALL stay in the upper layer, and its local copy SHALL NOT count as a local change that drops
the host's copy.

#### Scenario: Incremental build after a return
- **WHEN** a Cargo tree with `overlay = true`, `outputs = ["target"]` and an executable in
  `returns` builds twice with no local change
- **THEN** the second build compiles nothing and sends no returned bytes
