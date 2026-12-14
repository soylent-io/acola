## MODIFIED Requirements

### Requirement: Pattern push
When the tree's `.acola` sets `push_files`, the breadth walk SHALL push the contents of every
matching file after the listing that names it, below the build's own requests and the pushed
listings. It SHALL push no file over 256 KiB, none in an output directory, none twice and none
the build has read. It SHALL NOT stop pushing contents after a number of bytes in a session; the
build host's store bound limits what is kept.

#### Scenario: Build-description files
- **WHEN** `.acola` sets `push_files = ["**/Kconfig*"]` and Linux `defconfig` runs cold over a WAN
  link with `--stats`
- **THEN** the config step's file reads that wait on the network are fewer than 10% of those of
  the same build without `push_files`

#### Scenario: A file read before its push
- **WHEN** the build reads a matching file before the walk reaches it
- **THEN** the walk does not push it

#### Scenario: Patterns naming more than 64 MiB
- **WHEN** `push_files` names 72 MB of files of at most 256 KiB and the build host's content store
  holds 72 MB
- **THEN** the walk pushes every one the build has not read first, and the build waits on the
  network for none it reads after its push

#### Scenario: A dropped push says why
- **WHEN** the build host drops a pushed file
- **THEN** `--stats` counts it under its reason: read on demand first, changed since its
  listing, written by the build, no room in the store, not a file, or not listed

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
for builds on that host, as a number of bytes or a string with a binary multiplier K, M, G or T,
with or without `iB`. The client SHALL refuse a size under 64 MiB before connecting.
The build host SHALL bound the size by half its memory, and SHALL keep its default when no size
is set or the client sends none. `--stats` SHALL give the store's size.

#### Scenario: A host with a store size
- **WHEN** the host's entry sets `store_size = "1G"` and the build host has 64 GiB of memory
- **THEN** `--stats` gives a 1024 MiB store

#### Scenario: A size too small
- **WHEN** the host's entry sets `store_size = "10M"`
- **THEN** the client refuses to run and names `store_size`
