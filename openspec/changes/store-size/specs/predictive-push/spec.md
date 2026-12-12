## MODIFIED Requirements

### Requirement: Pushed contents on the build host
The build host SHALL keep pushed contents in its content store without evicting other content,
up to the whole store, and SHALL answer a read of a pushed file from the store without asking the
local machine. When the store is full, content the build reads SHALL evict pushed contents not
read yet, oldest first, before any other content.

#### Scenario: A pushed file read
- **WHEN** a pushed file is in the content store and the build reads it
- **THEN** the read is answered without a request to the local machine

#### Scenario: A file changed after its listing
- **WHEN** a matching file changes locally between its listing and its push
- **THEN** the build host drops the pushed contents and reads the file on demand

#### Scenario: A read into a store full of pushes
- **WHEN** the content store is full, holds pushed files not read yet, and the build reads a file
  not in the store
- **THEN** the oldest unread pushed file is evicted, no content the build read is, and `--stats`
  counts the evicted file

## ADDED Requirements

### Requirement: Content store size
A host's entry in the client's configuration SHALL set the size of the build host's content store
for builds on that host, in MiB. The client SHALL refuse a size under 64 MiB before connecting.
The build host SHALL bound the size by half its memory, and SHALL keep its default when no size
is set or the client sends none. `--stats` SHALL give the store's size.

#### Scenario: A host with a store size
- **WHEN** the host's entry sets `store_mib = 1024` and the build host has 64 GiB of memory
- **THEN** `--stats` gives a 1024 MiB store

#### Scenario: A size too small
- **WHEN** the host's entry sets `store_mib = 10`
- **THEN** the client refuses to run and names `store_mib`
