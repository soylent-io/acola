## ADDED Requirements

### Requirement: Build runs remotely against the local tree
`acola HOST -- CMD` SHALL run CMD on the Linux build host HOST, in the current local directory
as its working tree, over ssh to HOST or over a direct connection (tree-transport), without
copying the tree to the build host's disk. acola SHALL exit with CMD's exit code. CMD SHALL
start under the client's umask, so new files get the modes a local run would give them.

#### Scenario: Output appears locally
- **WHEN** `acola HOST -- make` builds `hello` from `hello.c`
- **THEN** `hello` is in the local tree when acola exits, and acola exits 0

#### Scenario: Client's umask
- **WHEN** acola runs with umask 022 and the build host's login umask is 002, and CMD creates a
  file with mode 0666
- **THEN** the file is 0644 on the build host and in the local tree

#### Scenario: Failing command
- **WHEN** CMD exits with code 7
- **THEN** acola exits with code 7

### Requirement: Output streams
The protocol SHALL carry CMD's standard output and standard error over every transport: CMD's
stdout SHALL reach acola's stdout and its stderr acola's stderr, each in order, before acola
exits. CMD's standard input SHALL be empty.

#### Scenario: Separate streams
- **WHEN** CMD writes `out` to its standard output and `err` to its standard error
- **THEN** acola's standard output holds `out`, and its standard error holds `err`

#### Scenario: Output before the exit code
- **WHEN** CMD writes 10 MB to its standard output and exits with code 3
- **THEN** all 10 MB reach acola's standard output, then acola exits with code 3

#### Scenario: Output during uploads
- **WHEN** result data fills the link from the build host and CMD writes a line
- **THEN** the line reaches acola's output within the idle round-trip time plus 20 ms

#### Scenario: Socket transport
- **WHEN** the same build runs with `--transport tcp`
- **THEN** its output on acola's standard output and standard error is the same as over ssh

### Requirement: Start without bulk transfer
CMD SHALL start without waiting for any directory listing other than the root's, and without
waiting for any file content. Transfers SHALL continue while CMD runs.

#### Scenario: Large tree, nothing cached
- **WHEN** the tree has 1,000,000 files and the build host has no cache for it
- **THEN** CMD starts within the session setup time plus one round trip

### Requirement: Session reuse
acola SHALL keep its ssh connection to a host open between runs for a persist period (default 10
minutes), and a run within that period SHALL open its session on that connection.

#### Scenario: Second run
- **WHEN** a second acola to the same host starts 1 minute after the first ended
- **THEN** it opens no new TCP connection and performs no ssh key exchange

### Requirement: Only the build sees the tree
On hosts with private mounts (Linux), the tree SHALL be visible only to CMD and its descendants;
on other hosts, only to processes of the build's user. The tree SHALL disappear when the session
ends.

#### Scenario: Another process of the same user
- **WHEN** another process of the same user on the build host lists the session's mount point
  during a build
- **THEN** it sees an empty directory

### Requirement: Output directories stay on the build host
Output directories of the tree's `.acola` (`!` directory entries of `pull_files`, change
pull-list) SHALL be kept on the build host's disk per tree. Nothing under them SHALL be
transferred to the build host, and only what the tree's `pull_files` name SHALL come back.

#### Scenario: Cargo target directory
- **WHEN** `.acola` has `pull_files = ["!target/"]` only, and the build writes 500 MB under
  `target`
- **THEN** the session's statistics show no bytes for paths under `target`, and the local
  `target` stays empty

#### Scenario: Incremental build
- **WHEN** the same build runs twice with no local changes
- **THEN** the second run finds the first run's outputs in output directories up to date

### Requirement: Tree identity
acola SHALL identify a tree by an id kept on the local machine, not by its path, and SHALL mount
it at the same path on the build host in every session; where the build sees the client's path
(change same-path), only with `same_path = false`. A tree moved within its volume SHALL keep
its id, and two different trees SHALL NOT share state on a host, even at the same path.

#### Scenario: Moved tree
- **WHEN** a tree that built on the build host is renamed locally, and the same build runs again
- **THEN** the build's outputs in output directories are up to date, and the mount path on the build host is unchanged

#### Scenario: Same path on two machines
- **WHEN** two client machines build different trees at the same local path on the build host
- **THEN** neither sees the other's output directories, caches or kept outputs

#### Scenario: Build from a subdirectory
- **WHEN** a build starts in `src/lib` of a git work tree that built before from its top
- **THEN** it runs in `src/lib` of the same tree on the build host, with that tree's output directories

### Requirement: The build ends with the client
When acola is interrupted, or its connection to the build host is lost, every process of the
session on the build host SHALL be killed.

#### Scenario: Ctrl-C
- **WHEN** the user presses Ctrl-C during a build
- **THEN** the build's processes receive SIGINT, and within 2 seconds no process of the session
  runs on the build host

#### Scenario: Connection lost
- **WHEN** the local ssh process is killed during a build
- **THEN** within 2 seconds no process of the session runs on the build host

### Requirement: Read-only mode
With `-R`, the build SHALL see the tree read-only, and nothing SHALL be written to the local tree.

#### Scenario: Write attempt
- **WHEN** CMD runs `touch x` under `-R`
- **THEN** `touch` fails with a read-only file system error, and no `x` appears locally

### Requirement: Session statistics
With `--stats`, acola SHALL print at exit:
- the time processes waited on the network, in total and per priority class;
- the misses by kind;
- the messages and bytes per priority class and channel;
- push precision and timeliness;
- the cache hits;
- the round-trip time and rate;
- the FUSE options the agent's kernel did not grant, if any.

#### Scenario: Statistics after a build
- **WHEN** `acola --stats HOST -- make` finishes
- **THEN** the statistics above are printed after the build's own output
