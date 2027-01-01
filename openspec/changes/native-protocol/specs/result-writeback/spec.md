## ADDED Requirements

### Requirement: Writes do not wait on the network
The build's writes to the tree SHALL complete on the build host, without a round trip to the local
machine. Results SHALL be sent to the local machine in the background, after all other traffic.

#### Scenario: Many small outputs
- **WHEN** a build writes 1,000 files of 10 KiB into the tree
- **THEN** the statistics show no network wait for any write, create or close

### Requirement: Outputs appear whole
Each output file SHALL appear in the local tree complete, with its final content, mode and
modification time, or not at all. A rewritten file with other hard links SHALL get its content
under every name.

#### Scenario: Hard-linked file rewritten
- **WHEN** the build appends to `a`, which has another name `b`, and then removes `b`
- **THEN** `a` holds the appended content locally

#### Scenario: Connection lost during upload
- **WHEN** the connection is lost while outputs are being sent
- **THEN** each output is either absent or complete in the local tree, and acola exits 255

### Requirement: Temporary files are not sent
A file the build deletes, or renames another file over, within 100 ms of closing it SHALL NOT be
sent.

#### Scenario: Write, then rename into place
- **WHEN** a tool writes `out.tmp` and renames it to `out` right after closing it
- **THEN** the content is sent once, as `out`

### Requirement: Results applied before exit
acola SHALL exit only after every result has been applied to the local tree. When a result cannot
be sent back or applied, acola SHALL exit 70 and list the paths, even if the build succeeded.

#### Scenario: Case collision on a case-insensitive Mac
- **WHEN** the build creates `Out.txt` and `out.txt` in one directory and the local file system
  ignores case
- **THEN** acola exits 70 and names both paths

#### Scenario: The build host's disk is full
- **WHEN** the build succeeds and the agent cannot stage a result to send it back
- **THEN** acola exits 70 and names the path, and the next build sends the result

### Requirement: Kept outputs
The build host SHALL keep the outputs a build wrote, encrypted with a key only the client holds,
and SHALL serve a later session's read of such an output from that copy while the local file is
unchanged since it was applied. It SHALL NOT keep content it did not write.

#### Scenario: Incremental build
- **WHEN** a C project builds, one source file is edited locally, and the build runs again
- **THEN** the second run's statistics show no bytes sent from the local machine for the object
  files of unchanged sources

#### Scenario: Output changed locally
- **WHEN** an output that came back from the build host is edited locally before the next run
- **THEN** the next run reads the edited content

### Requirement: Times and modes kept
Modes and modification times SHALL be applied as the build set them, without shifting times by
the clock offset between the machines. acola SHALL warn when that offset exceeds 1 second.

#### Scenario: Executable output
- **WHEN** the build links an executable into the tree
- **THEN** it is executable locally, with the modification time the build host gave it

#### Scenario: Clocks apart
- **WHEN** the build host's clock is 3 seconds ahead of the local clock
- **THEN** acola prints a warning naming the offset
