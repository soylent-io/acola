# Spec Delta

## Purpose

Which source trees' saved state a build host removes without being asked, when it does so, and
what it never removes, so that deleted trees do not fill the host's disk.

## ADDED Requirements

### Requirement: State of deleted trees is removed
When a client builds on a build host, the host's state of every other tree of that client whose
folder was deleted SHALL be removed after the session, once the tree is unused for a day. The user
SHALL NOT have to run a command for it.

#### Scenario: Deleted git worktree
- **WHEN** a git worktree built on the build host is deleted, and more than a day after its last
  build another tree of the same client builds there
- **THEN** the worktree's state on the build host is removed after that session

#### Scenario: Built within the last day
- **WHEN** a tree is built and its folder deleted, and another tree of the client builds an hour
  later
- **THEN** the deleted tree's state stays, and a session after the day has passed removes it

#### Scenario: Built before this feature
- **WHEN** the client's registry holds a deleted tree that built within the last 30 days with
  earlier releases of acola
- **THEN** its state is removed as any other deleted tree's

### Requirement: An unavailable folder is not a deleted one
A tree SHALL count as deleted only when nothing exists at its last path and the nearest existing
directory above it is on the volume the tree was on. Any error other than "does not exist" SHALL
leave the tree's state in place.

#### Scenario: Unmounted disk
- **WHEN** a tree on an external disk was built, the disk is unmounted, and another tree builds
- **THEN** the first tree's state stays on the build host

#### Scenario: No permission
- **WHEN** the client may not look into the directory that holds a tree
- **THEN** that tree's state stays on the build host

#### Scenario: Another folder at the path
- **WHEN** a tree's folder was deleted and another folder made at its path
- **THEN** the state stays, for the tree at that path takes it over when it builds

### Requirement: Only the client's own trees
A client SHALL report only trees of its own registry. The build host SHALL NOT remove a tree on
the ground that its path is missing, and a tree that no client reports SHALL stay until it is
unused for 30 days.

#### Scenario: Two clients with the same path
- **WHEN** two clients share an account on the build host and each built a tree at the same path,
  and one of them deletes its folder and builds another tree
- **THEN** that client's tree goes, and the other client's stays

### Requirement: Results not copied back are kept longer
State that holds results an interrupted build has not copied back SHALL stay until the tree is
unused for 7 days, even when its client reports the folder deleted.

#### Scenario: Tree moved after an interrupted build
- **WHEN** a build is interrupted before its results come back, the tree is renamed, another tree
  builds two days later, and then the renamed tree builds
- **THEN** the interrupted build's results are settled as for a tree that was not renamed

### Requirement: A wrong removal costs only a rebuild
A tree whose state was removed SHALL keep its id and build again as on a host that never built it.
A tree in use by a session SHALL NOT be removed.

#### Scenario: Moved tree
- **WHEN** a tree is renamed, its state is removed as a deleted tree's, and it builds again
- **THEN** the build succeeds with the same tree id and without its earlier host outputs

#### Scenario: Build of the tree during the cleanup
- **WHEN** a session of a reported tree runs on the build host
- **THEN** its state stays, and the session is not disturbed

### Requirement: Builds do not wait for the cleanup
Neither a build's start nor acola's exit SHALL wait for the search for deleted trees or for the
removal. The removal SHALL run after the session at low priority, one at a time per host
account, spending at most a fifth of its time removing. A tree that builds while its old state is
being removed SHALL start without waiting for the removal.

#### Scenario: Large state
- **WHEN** a session reports a deleted tree with tens of gigabytes of state
- **THEN** acola exits as soon as without it, and the state goes in the background

#### Scenario: Interrupted cleanup
- **WHEN** the removal is killed halfway
- **THEN** a later session from any client on the account whose agent has this feature leads to its
  end

### Requirement: Expiry stays as the fallback
State of a tree unused for 30 days SHALL be removed when a session starts on the host, whoever used
the tree. An expiry cut short by the end of its session SHALL be continued, not start another 30
days.

#### Scenario: Client that never returns
- **WHEN** a client builds on the host once and never again
- **THEN** its trees' state is removed by the first session of any client after 30 days

### Requirement: Cleanup in the statistics
`--stats` SHALL give the number of deleted trees the session found for removal on the build host.
Without `--stats` acola SHALL print nothing about the cleanup.

#### Scenario: Three deleted trees
- **WHEN** a build with `--stats` runs while the host holds state of three deleted trees, all
  unused for more than a day
- **THEN** its statistics say that three deleted trees' state is being removed

### Requirement: Peers without the cleanup
A session between releases of which only one has the cleanup SHALL work as before, with the 30-day
expiry alone.

#### Scenario: Older agent
- **WHEN** a client with the cleanup builds through an agent without it
- **THEN** the build runs as before, nothing is reported to the agent, and `--stats` says nothing
  of deleted trees
