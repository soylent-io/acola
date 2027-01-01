## ADDED Requirements

### Requirement: Overlay mode, by default on Linux
acola SHALL run the build on an overlay whose lower layer is acola's file system and whose upper
layer is on the build host's disk, where the build host allows it without privileges: on a Linux
build host unless the tree's `.acola` sets `overlay = false`, on other build hosts only with
`overlay = true`. Elsewhere it SHALL run the build as without the mode, and SHALL say so once
when `.acola` sets `overlay = true`.

#### Scenario: Linux build host that allows it
- **WHEN** a tree whose `.acola` does not set `overlay` builds on a Linux build host that mounts
  an unprivileged overlay in the agent's user namespace
- **THEN** `--stats` shows the mode on, and the build's writes reach no FUSE request

#### Scenario: Turned off
- **WHEN** the same tree's `.acola` sets `overlay = false`
- **THEN** the build runs with staging, and `--stats` has no `overlay:` line

#### Scenario: Build host that does not
- **WHEN** a tree with `overlay = true` builds on a host where the overlay cannot be mounted
- **THEN** the build runs with staging, gives the same results, and stderr has one line saying
  why the mode is off

#### Scenario: Taken by default where the host does not allow it
- **WHEN** a tree whose `.acola` does not set `overlay` builds on such a host, or on a FreeBSD or
  macOS build host
- **THEN** the build runs with staging, stderr says nothing of a refusal (the notice that `!` file
  globs apply only in the mode remains), and the agent sends PLAIN once the host has refused
  the mode (before the build starts on a FreeBSD or macOS host, or on a Linux host that refused
  it before), so the client syncs none of the results after it

### Requirement: Host outputs by pattern
`!` entries of `pull_files` in `.acola` (change pull-list) SHALL name directories and file globs
whose files stay on the build host between builds. In the overlay mode matching files SHALL
stay on the host without bind mounts, and only what a later entry without `!` names SHALL come
back.

#### Scenario: Objects next to sources
- **WHEN** an in-tree make build with `pull_files = ["!**/*.o"]` runs twice in the overlay
  mode with no local change
- **THEN** no `.o` file appears in the local tree, and the second build compiles nothing

### Requirement: Results leave the host
In the overlay mode every file, directory and deletion the build makes outside host outputs
SHALL come back to the client, and SHALL then be removed from the host's upper layer, so the
local tree is what the next build sees.

#### Scenario: Deletion comes back
- **WHEN** the build removes a tracked file and replaces a directory with a new one of the same
  name
- **THEN** locally the file is gone and the directory holds only what the build put there

#### Scenario: A directory made again with directories in it
- **WHEN** the tree has `gen/sub/x`, and the build runs `rm -rf gen; mkdir -p gen/sub`
- **THEN** locally `gen/sub` is there and empty

#### Scenario: A read-only directory
- **WHEN** the build leaves a new directory with files in it at mode 0555
- **THEN** it comes back with its files and mode, nothing of it stays in the upper layer, and the
  next build starts

#### Scenario: A local edit after the build is seen
- **WHEN** the build rewrites `gen.h`, the user then edits `gen.h` locally, and builds again
- **THEN** the second build reads the user's `gen.h`

### Requirement: Files come back while the build runs
On a Linux or macOS build host a new or rewritten file SHALL come back 100 ms after its last close
or move, before the build ends, unless the build has read the client's version of it, it has other
names, or the client changed it. What did not come back during the build, and what changed since, SHALL
come back at its end.

#### Scenario: Before the build exits
- **WHEN** a build on a Linux or macOS build host writes a file and then sleeps 5 s before it exits
- **THEN** the file is in the local tree before the build exits

#### Scenario: Written again
- **WHEN** the build writes a file again after it came back, with the same size and mtime
- **THEN** the local file has the last content when acola exits

#### Scenario: A temporary file came back
- **WHEN** a new file came back during the build and the build then removed it
- **THEN** it is gone from the local tree when acola exits, or once the next build has started if
  this one was interrupted, unless it was changed locally; so are the directories made for it,
  also where the overlay keeps a whiteout for them (`unionfs`)

#### Scenario: Watcher overflow
- **WHEN** the watcher overflows during a build
- **THEN** every result still arrives before acola exits, with the build's last content

### Requirement: Files moved into place come back during a build on FreeBSD
On a FreeBSD build host a file moved into place SHALL come back as on a Linux one. A file written
in place, and what the build puts in a directory within a moment of its first write there, or
after it removed something from it in that moment, MAY come back at the build's end.

#### Scenario: Moved into place on FreeBSD
- **WHEN** a build in the mode on a FreeBSD build host writes a file to a directory, and 1 s later
  another that it renames there, and then sleeps 5 s before it exits
- **THEN** the file is in the local tree under its new name before the build exits

### Requirement: Nothing is streamed through a symlink

A file SHALL NOT be streamed when a directory above it in the upper layer is missing or is not a
directory, such as a symlink the build put in its place. The end of the build decides what comes
back.

#### Scenario: Directory replaced by a symlink

- **WHEN** a build writes `d/f`, then replaces `d` with a symlink to `e` before `d/f` is sent
- **THEN** the content of `e/f` never comes back as `d/f`, and after the build the client has the
  symlink `d`

### Requirement: A file open when its directory is listed waits
A file that is open for writing when the agent first lists its directory SHALL NOT come back
before its close.

#### Scenario: Open when its directory is listed
- **WHEN** the build makes a directory and a file in it at once, and keeps the file open for
  writing for 2 s
- **THEN** the local tree never has the file with less than its content at the close

### Requirement: A file moved while open waits on macOS
On a macOS build host a file that the build moves or links while it is open for writing SHALL NOT
come back before its close.

#### Scenario: Moved while open
- **WHEN** a build on a macOS build host writes part of a file, renames it, and 2 s later writes
  the rest and closes it
- **THEN** the local tree never has the file with less than its content at the close

### Requirement: Local edits during an overlay build
In the overlay mode acola SHALL keep the lower layer as the kernel first cached it while the
overlay is mounted, except a file whose content the kernel asks for after the edit, and a file
both changed by the build and edited locally during it SHALL keep the local edit, with the build's file set aside
and reported.

#### Scenario: Edit of a file the build also writes
- **WHEN** the user edits `config.h` while the build rewrites it
- **THEN** the local `config.h` keeps the edit, the build's version is beside it as
  `config.h.acola-build-<id>`, and acola reports the conflict

### Requirement: Interrupted builds are reconciled
After a build in the overlay mode ends by Ctrl-C, a lost connection or a killed agent, the
next build of the tree SHALL settle every result left on the host before the build starts: copy
it back where the local file is unchanged since the build read it, remove it where the local
file already equals it, and keep a locally changed file and report a conflict otherwise. A
result acola itself copied back SHALL NOT count as a local change. Every step SHALL be
repeatable.

#### Scenario: Ctrl-C during copy-back
- **WHEN** the user presses Ctrl-C once while results are coming back, and builds again
- **THEN** the copy-back stops after the file in progress and acola ends as interrupted;
  before the second build starts every result is in the local tree, and nothing it copied
  back is left in the upper layer

#### Scenario: Ctrl-C during the build
- **WHEN** the user presses Ctrl-C once while the build runs, after it wrote results, and
  builds again
- **THEN** the build stops, nothing more is copied back, and acola ends as interrupted; before the
  second build starts every result of the first is in the local tree

#### Scenario: Local change before the next build
- **WHEN** a build is interrupted after writing `a.txt`, the user edits `a.txt` locally, and
  builds again
- **THEN** the local edit stays, the build's file is set aside beside it, and acola reports a
  conflict

#### Scenario: Local change in a directory the build removed
- **WHEN** a build is interrupted after it removed the directory `d`, the user edits `d/sub/f` in
  place or makes a file in `d`, and builds again
- **THEN** `d` stays as the user has it, and acola reports a conflict

#### Scenario: Local change where the build made a directory
- **WHEN** a build is interrupted after it replaced the file `gen` with a directory, or wrote into
  the directory `gen`, and the user edits the file or replaces the directory with a symlink, and
  builds again
- **THEN** the local `gen` stays, the build's directory is set aside beside it, and acola reports
  a conflict

#### Scenario: Results changed again after a reconcile
- **WHEN** a build is interrupted, and the next build changes the same files again and is
  interrupted too or runs to its end, whether or not the client applied what was copied back at
  its start
- **THEN** the local tree gets the newest results, none is set aside, and acola reports no
  conflict

### Requirement: Host power loss
When the build host lost power during a build in the overlay mode, or restarted after a build that
did not end cleanly, the next build SHALL send none of that session's unconfirmed results, SHALL
list them, and SHALL warn that host outputs written in that session may be torn.

#### Scenario: Power cut mid-build
- **WHEN** the build host loses power while the build rewrites a lockfile, and the next build
  of the tree starts after the reboot
- **THEN** the local lockfile is unchanged or a whole version that came back before the loss, acola
  lists the dropped results, and warns about host outputs

### Requirement: Client power loss
The client SHALL make each result of the overlay mode durable before confirming it, the
copy-back of an interrupted session at a plain build's start included, so a file
in the local tree is the build's whole file or the file it had before, and SHALL remove its own
leftover temporary files at the next session's start.

#### Scenario: Power cut while applying
- **WHEN** the client loses power while results of the overlay mode are being applied, and
  builds again after the reboot
- **THEN** no temporary file of acola is left in the tree, every result is whole or absent,
  and the second build reconciles the rest

### Requirement: One overlay build per tree
acola SHALL run at most one build of a tree in the overlay mode on a build host at a time; a
second SHALL wait and say why.

#### Scenario: Two builds of one tree
- **WHEN** a second build of a tree in the overlay mode starts on the same host while the first
  runs
- **THEN** it says that another build of the tree holds the host's copy and starts when the
  first has finished

### Requirement: Switching modes between builds
A tree SHALL be able to switch between the overlay mode and plain FUSE with staging from one
build to the next, with one host state for both modes and no conversion: host output directories
SHALL stay warm across a switch, and a switch after an interrupt or a host power loss SHALL apply
that mode's recovery before the new mode mounts.

#### Scenario: Overlay to plain and back
- **WHEN** a Cargo tree builds in the overlay mode, then with `overlay = false`, then in the
  overlay mode again, with no local change
- **THEN** the second and third builds compile nothing in `target`

#### Scenario: Switch after an interrupt
- **WHEN** a build in the overlay mode is interrupted during copy-back and the next build runs
  in plain mode
- **THEN** the pending results are reconciled before the plain build starts, durably as in
  the mode, and it sees them in the local tree

#### Scenario: Switch after a host power loss
- **WHEN** the build host loses power during a build in one mode and the next build runs in the
  other
- **THEN** none of the lost session's unconfirmed results reach the client, and acola lists
  them and warns about host outputs before the build starts
