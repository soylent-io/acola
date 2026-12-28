## ADDED Requirements

### Requirement: Directories move whole
The first lookup or listing in a directory the build host does not hold SHALL fetch the whole
directory: every entry with its attributes. After that, lookups of existing and of missing names
in that directory SHALL be answered on the build host.

#### Scenario: Include-path search
- **WHEN** a compiler looks up 50 names in an uncached directory, 40 of which do not exist
- **THEN** the statistics show one directory request and no other request for that directory

#### Scenario: Very large directory
- **WHEN** the build looks up one name in a directory of 100,000 entries
- **THEN** the lookup is answered as soon as the part of the listing holding that name arrives,
  before the rest of the listing

### Requirement: Small files in one round trip
On first read, a file of up to 256 KiB SHALL be fetched whole, in one request. Opening a file
SHALL NOT send a request.

#### Scenario: Header read
- **WHEN** a compiler opens and reads a 10 KiB header that is not on the build host
- **THEN** the statistics show exactly one request for it, and later opens and reads send none

### Requirement: Concurrent misses are coalesced
Concurrent misses for the same directory or file content SHALL cause one request.

#### Scenario: Shared header
- **WHEN** 64 processes open the same uncached header at the same moment
- **THEN** the statistics show one request for it, and all 64 reads succeed

### Requirement: Requests do not block each other
A process waiting for data SHALL NOT delay requests or answers for other processes.

#### Scenario: Large file and a lookup
- **WHEN** one process reads a 1 GiB file while another looks up a name in an uncached directory
- **THEN** the lookup completes within the idle round-trip time plus 20 ms

### Requirement: Local edits during a build
Changes made to the local tree during a session SHALL become visible on the build host, except
in the overlay mode (change overlay-mode V9), the default on a Linux build host. Content or
attributes the build host held before the change SHALL NOT be served after it.

#### Scenario: Edit during a build
- **WHEN** a file is edited locally while the build runs
- **THEN** within 2 seconds the build host shows the new size and content

#### Scenario: Delete during a build
- **WHEN** a file is deleted locally while the build runs
- **THEN** within 2 seconds lookups of it on the build host fail with "no such file"

### Requirement: Size and content of one version
A read of a file edited locally during the session SHALL NOT give its new content at its old
size, nor old and new content mixed; where a program may have taken the old size or content, the
read SHALL fail and acola SHALL name the file. This holds in the overlay mode too.

#### Scenario: A file grows before its first read
- **WHEN** a file the build has listed but not read grows locally, and the build reads it
- **THEN** the read fails with an I/O error and acola names the file; read again 2 seconds later,
  it has its new size and whole new content

#### Scenario: An edit while the session waits
- **WHEN** a session waits for another build of the tree, and files are edited, added and deleted
  locally meanwhile
- **THEN** its build sees the tree as it is after the wait

### Requirement: File types and attributes
The build host SHALL show regular files, directories and symlinks with their local names, modes,
sizes and modification times. Two names of one local inode SHALL be one inode on the build host,
with the local link count as the build changes it. Other file types SHALL be listed but SHALL NOT
be readable. A name longer than 255 bytes SHALL fail with "file name too long".

#### Scenario: Symlinks
- **WHEN** the tree holds a relative symlink to a file in the tree and an absolute symlink
- **THEN** the relative one resolves within the tree, and the absolute one resolves on the build
  host's file system

#### Scenario: Hard links
- **WHEN** a local file has three names, two of them in one directory
- **THEN** the build sees a link count of 3 through either name

#### Scenario: Executable bit
- **WHEN** a script in the tree has mode 0755
- **THEN** the build can execute it

### Requirement: No file content at rest on the build host
File content read from the tree SHALL be kept only in memory on the build host, and only for the
session. Only output directories, staged build outputs and kept outputs, encrypted with a key only the
client holds, may hold derived data on its disk.

#### Scenario: Marker string
- **WHEN** a session reads a source file holding a unique marker string that no build output
  contains, and the session ends
- **THEN** no file on the build host's disk outside output directories contains the marker
