## ADDED Requirements

### Requirement: Opens kept in the kernel
Where the build host's kernel can open files on the mount without asking the file system
(`NO_OPEN_SUPPORT`), the agent SHALL let it, for files and directories, and SHALL give the same
results as with opens it answers: writes, truncations, appends, listings and files read or
written after their last name went.

#### Scenario: No opens reach the agent
- **WHEN** a build runs against a Linux build host whose kernel offers `NO_OPEN_SUPPORT`
- **THEN** the FUSE line of `--stats` counts at most one open and one opendir

#### Scenario: An existing file rewritten
- **WHEN** the build truncates and rewrites a file it did not create
- **THEN** the file has the new content, and none of its old content crossed the link

#### Scenario: A file read after its last name went
- **WHEN** the build opens a file, unlinks it and goes on reading and writing it through its
  descriptor
- **THEN** it reads what it wrote, and the file does not appear on the client
