# git-index Specification

## Purpose

What git sees in a build of the client's tree: an index whose recorded inodes and owners agree
with the mount, so git reads only files that may have changed, and what comes back of an index
the build writes.

## Requirements

### Requirement: Unchanged files are not read again
On a Linux build host, git in a build SHALL find a tracked file unchanged without reading its
content when the client's git index records the file as it is on the client now.

#### Scenario: Status in an unchanged tree
- **WHEN** the client's `git status` has just found the tree clean, and a build runs
  `git status --porcelain`
- **THEN** it reports the tree clean, and `--stats` counts no read of a tracked file's content
  beyond git's own ignore and attribute files

#### Scenario: Client with another user id
- **WHEN** the client's user id differs from the build user's on the host
- **THEN** the same holds

### Requirement: Changes are always seen
git in a build SHALL report every change that git with its default settings would report on the
client when the build's git first reads the index, and every change the build made. An edit made
on the client after that MAY stay unreported while the build has not read the file.

#### Scenario: Edit that keeps size and modification time
- **WHEN** a tracked file is edited on the client, with its size kept and its modification time
  put back, and a build runs `git status --porcelain`
- **THEN** it reports the file as modified

#### Scenario: File changed by the build
- **WHEN** the build changes a tracked file and then runs `git status --porcelain`
- **THEN** it reports the file as modified

#### Scenario: Edit after the build started
- **WHEN** a tracked file that the build has not read is edited on the client after the build
  started, and the build then runs its first `git status --porcelain`
- **THEN** it reports the file as modified

### Requirement: Only recorded inodes and owners differ
The index the build reads SHALL differ from the client's only in the inode, device and owner
recorded for entries, and in its checksum. Reading it SHALL NOT change the client's file. An
index the agent cannot parse whole SHALL be served byte for byte.

#### Scenario: Unknown form
- **WHEN** the client's index is a split index, or of a version the agent does not know
- **THEN** the build reads the client's bytes, and git's answers are right

#### Scenario: Verified checksum
- **WHEN** `git fsck` runs in a build
- **THEN** it reports no error about the index

### Requirement: An index the build writes fits the client
An index the build writes SHALL come back with the client's inodes and owner in every entry whose
file is still as the client has it. Its paths, object ids, modes, stages and flags SHALL come back
as the build wrote them. After an interrupted build in the overlay mode it MAY come back exactly as
the build wrote it.

#### Scenario: File staged by the build
- **WHEN** the build changes one tracked file and runs `git add` on it
- **THEN** after the build the client's git shows that file staged, and the client's next
  `git status` reads the content of no other tracked file

#### Scenario: Interrupted build
- **WHEN** a build in the overlay mode is cut off after its `git add`, and another build starts
- **THEN** the client's index is valid and shows the file staged

#### Scenario: Next build
- **WHEN** the same command runs again
- **THEN** its git reads the content of no tracked file that was unchanged

### Requirement: Index matching can be turned off
`git_index = false` in `.acola` SHALL make the build read, and the client get back, git indexes
byte for byte.

#### Scenario: Turned off
- **WHEN** a build with `git_index = false` compares `.git/index` with the client's
- **THEN** they are equal
