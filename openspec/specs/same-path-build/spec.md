# same-path-build Specification

## Purpose
Where the build sees the tree on the build host: at the client's own path by default, so paths
the build writes are valid on the client, and at the fixed host path where that is off or refused.

## Requirements

### Requirement: Build at the client's path
By default acola SHALL run the build on a Linux build host with the tree at the client's
canonical path of the tree root, in the same subdirectory as the client.

#### Scenario: macOS client path on a Linux build host
- **WHEN** a tree at `/Users/<user>/work/proj` that never built on the host runs `pwd` from its
  subdirectory `lib` on a Linux build host that has no `/Users`
- **THEN** the build prints `/Users/<user>/work/proj/lib`, and `--stats` shows `same_path` on

### Requirement: Turning it off
`same_path = false` in the tree's `.acola`, or in the build host's entry of the client's
`config.toml` without a value in `.acola`, SHALL make the build see the tree at the host path of
native-protocol D24. A tree with host state from before the setting existed SHALL see the
tree at the client's path from its next session, unless the setting is off.

#### Scenario: Turned off
- **WHEN** the same tree runs `pwd` with `same_path = false` in `.acola`
- **THEN** the build prints a path under `~/.acola/work/<tree id>/src` on the build host

#### Scenario: Setting in .acola wins
- **WHEN** `config.toml` sets `same_path = false` for the host and `.acola` sets `same_path = true`
- **THEN** the build sees the tree at the client's path

#### Scenario: Tree from before the setting
- **WHEN** a tree whose host state was made before this setting existed builds without
  `same_path` in `.acola` or `config.toml`
- **THEN** the build sees the tree at the client's path, and stderr names the host path and the
  client's path and says to remove stale in-tree build caches if the build fails

### Requirement: Paths valid on the client
Absolute paths of the tree that the build writes into its outputs SHALL name the client's path.

#### Scenario: SwiftPM resource bundles
- **WHEN** a SwiftPM package with resources is built for macOS on a Linux
  build host through acola, with `.build` coming back to the Mac
- **THEN** `swift test --skip-build` on the Mac loads the resource bundles and passes

### Requirement: The host stays as it was
The client's path SHALL exist only in the build's mount namespace. The host's `/` SHALL get no
entry, and the host home, `~/.acola` and system directories SHALL stay visible to the build as
without the setting. The only change outside the namespace SHALL be empty directories made under
the host home where the path needs them, removed with the tree's host state.

#### Scenario: Another process
- **WHEN** another process of the same user lists `/` on the build host during a build with
  `same_path` and a client path under `/Users`
- **THEN** it sees no `/Users`

#### Scenario: Home stays writable
- **WHEN** a build at the client's path writes a file under the host home outside the tree
- **THEN** the file is on the host's disk after the build

### Requirement: Refused paths and fallback
acola SHALL refuse a client path that is `/`, that equals or contains the host home,
`~/.acola` or a system directory, or that is a Windows path. It SHALL run the build at the host
path, with the reason in `--stats`, and in one line on stderr when the setting is given
explicitly, when the path is refused, the host has no private mount namespace, the agent lacks
support, or the mounts fail.
The fallback SHALL NOT fail a build that would run without the setting.

#### Scenario: Path containing the host home
- **WHEN** `same_path = true`, the client path is `/home`, and the host home is `/home/<user>`
- **THEN** the build runs at the host path, and stderr says the path would hide the host home

#### Scenario: Older agent
- **WHEN** `same_path = true` is set and the agent on the build host predates the setting
- **THEN** the build runs at the host path, and stderr says to update the agent

### Requirement: Path changes are reported
acola SHALL record the path the build saw per tree on the build host, and SHALL say on stderr,
naming both paths, when a session's path differs from the last one. It SHALL NOT drop output
directories on its own.

#### Scenario: Setting switched on
- **WHEN** a tree built at the host path builds with `same_path = true`
- **THEN** stderr names the old and the new path, and the output directories are still there

### Requirement: Same path from two clients
Sessions at the same client path SHALL NOT see each other's tree or host state, and SHALL run at
the same time.

#### Scenario: Two clients at once
- **WHEN** two clients build different trees at `/Users/<user>/proj` at the client's path on one build
  host at the same time
- **THEN** each build sees its own tree at that path, and neither sees the other's output
  directories

### Requirement: Output directories and overlay mode at the client's path
Output directories, and the overlay of the overlay mode, SHALL be seen at the client's path as
they are at the host path.

#### Scenario: Cargo target directory
- **WHEN** `pull_files` keeps `!target/` and a build at the client's path runs twice with no local
  change
- **THEN** the second run finds the first run's outputs up to date at
  `<client path>/target`, and the local `target` stays empty
