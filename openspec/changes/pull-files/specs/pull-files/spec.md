## ADDED Requirements

### Requirement: Pull files from output directories
Files under the tree's output directories (`!` directory entries of `pull_files`, change
pull-list) that an entry without `!` names SHALL come back to the client at the same path
relative to the tree root, and SHALL stay on the build host. Every other file of those
directories SHALL stay on the build host only.

#### Scenario: Cargo executable
- **WHEN** `.acola` has `pull_files = ["!target/", { pattern = "target/debug/*", kind =
  "executable" }, "!target/debug/{deps,build,incremental,.fingerprint,examples}"]`, and
  `cargo build` runs
- **THEN** the local `target/debug/` holds the built executables and nothing else, the local
  `target/` holds nothing else, and a second build on the host compiles nothing

#### Scenario: No pull_files
- **WHEN** `.acola` has `pull_files = ["!target/"]` only
- **THEN** the local `target` stays empty

### Requirement: Pull patterns
`pull_files` patterns SHALL follow `push_files`' syntax, relative to the tree root; a pattern
that names a directory SHALL name every file below it, an entry starting with `!` SHALL exclude
what it names, and the last entry that matches a file SHALL decide.

#### Scenario: Test bundle
- **WHEN** `.acola` has `pull_files = ["!.build/", ".build/*/debug/*.xctest"]`,
  and a SwiftPM package is built for macOS
- **THEN** every file of the test bundle is in the local `.build/<triple>/debug/`, and no object
  file under `.build` is

#### Scenario: Exclusion
- **WHEN** `.acola` has `pull_files = ["!build/",
  { pattern = "build/**", kind = "artifact" }, "!build/**/CMakeFiles/**"]`, and a
  CMake build runs
- **THEN** the executables and libraries under the local `build/` are there, and nothing under
  any `CMakeFiles/` is

### Requirement: Pulls after the build and as files close
Pulled files SHALL be sent once the build has ended, from a scan of the output directories, and
acola SHALL exit only after they are applied. On a build host that can watch its output
directories, a pulled file SHALL also be sent 100 ms after its last close, before the build ends.
A signal, during the build, the overlay mode's copy-back or the pull, SHALL stop the pull between
files: the files not yet sent and the removals not yet made SHALL wait for the next build.

#### Scenario: Before the build exits
- **WHEN** a build writes a pulled file and then sleeps 5 s before it exits
- **THEN** the file is in the local tree before the build exits; on FreeBSD one written within a
  moment of its directory's making MAY come back at its end

#### Scenario: A file with other names on macOS
- **WHEN** a build on a macOS build host writes a pulled file that has a hard link made before
  this build, or moved since, itself or a directory above it
- **THEN** the file is in the local tree when acola exits, if not before

#### Scenario: Ctrl-C
- **WHEN** the user presses Ctrl-C once during the build, copy-back or the pull, and builds
  again
- **THEN** a signal during the build removes no local copy, acola ends as interrupted when
  the pull held files or removals back, and the second build pulls the files and makes the
  removals the first did not

#### Scenario: Watcher overflow
- **WHEN** the watcher overflows during a build
- **THEN** every pulled file still arrives before acola exits, with the build's last content

### Requirement: Unchanged pulls are not sent again
A pulled file that is unchanged on the build host and in the local tree since it was last pulled
SHALL NOT be sent again.

#### Scenario: Second build
- **WHEN** the same build runs again with no local change
- **THEN** `--stats` shows no pulled bytes, and every pulled file is counted unchanged

#### Scenario: Local copy deleted
- **WHEN** the user deletes a pulled file locally and the same build runs again
- **THEN** the file comes back

### Requirement: Removed pulls
A file that was pulled and that the build later removes on the host SHALL be removed from the
local tree when the local copy is still the one acola applied, and SHALL be kept, with a line on
stderr, when the user changed it.

#### Scenario: Build removes an output
- **WHEN** a build removes a pulled executable on the host and does not make it again
- **THEN** the local copy is gone after the build

#### Scenario: Local copy changed
- **WHEN** the user changed the local copy of a pulled file, and the build removes it on the host
- **THEN** the local file stays as the user left it, and stderr names it

#### Scenario: Pattern taken out
- **WHEN** a pattern is removed from `pull_files` and the build runs again
- **THEN** the files it pulled earlier stay in the local tree

### Requirement: Results are not read through symlinks

A pull SHALL NOT read or write a result through a symlink that stands where the build or the
client had a directory. What came back in that directory SHALL be removed locally as for any
removed output, and the symlink, if a pattern names it, SHALL then come back as a symlink unless
files changed locally keep the directory. An output directory that is itself a symlink SHALL be
reported and not pulled, and what came back from it before SHALL stay.

#### Scenario: Directory replaced during the build

- **WHEN** a build writes `out/d/f`, moves `out/d` to `out/e`, makes `out/d` a symlink to `e`, and
  `out` is pulled
- **THEN** after the build the client has `out/e/f` and the symlink `out/d`, and nothing at
  `out/d/f`, and no content was read through the symlink

### Requirement: Local edits to pulled files
A pulled file whose local copy changes during the build SHALL be handled as any other result:
the local file kept, the build's file set aside beside it as `NAME.acola-build-ID`, and acola's
exit status 70.

#### Scenario: Edit during the build
- **WHEN** the user rewrites the local copy of a pulled file while a build that rewrites it runs
- **THEN** the local file keeps the user's content, the build's is beside it, and acola exits 70

### Requirement: Pulls in the overlay mode
In the overlay mode, a file that is a host output and that `pull_files` names SHALL come back and
SHALL stay in the upper layer, and its local copy SHALL NOT count as a local change that drops
the host's copy.

#### Scenario: Incremental build after a pull
- **WHEN** a Cargo tree with `overlay = true` and `pull_files = ["!target/", "target/debug/app"]`
  builds twice with no local change
- **THEN** the second build compiles nothing and sends no pulled bytes
