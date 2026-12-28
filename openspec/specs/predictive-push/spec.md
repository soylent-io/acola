# predictive-push Specification

## Purpose
What the local machine pushes to the build host before the build asks for it. The rest of
native-protocol's predictive push (D12) joins this spec when that change is archived.

## Requirements

### Requirement: Metadata breadth
From the start of the build, the local machine SHALL push in the background every directory
listing of the tree not yet sent, breadth-first: the working directory's subtree first, `.git`
internals last, a listing never before its parent's, and none twice. It SHALL push no content,
skip the output directories, give way while the build's requests wait, and stop after 1M entries.
A directory the build asks for SHALL move its subdirectories to the front.

#### Scenario: Cold build
- **WHEN** a tree is built for the first time over a WAN link, with no trace and no cache on the
  build host
- **THEN** the build's directory requests are fewer than 5% of those of the same build with the
  walk off

#### Scenario: The build goes first
- **WHEN** the build asks for a directory the walk has not reached
- **THEN** that directory is answered at demand priority, and its subdirectories are pushed next

#### Scenario: Crossing a local change
- **WHEN** a directory changes locally between a push of its first page and the answer to the
  build's request for it
- **THEN** the build host's listing holds only the answer's version

### Requirement: Breadth settings
The walk SHALL run with the threads `breadth_threads` sets in the host's entry of the client's
configuration (0 to 4, 1 when absent, 0 for none), and SHALL NOT run when the tree's `.acola` or
the host's entry sets `breadth = false`. A `breadth_threads` above 4 SHALL fail before acola connects, naming the
key. No environment variable SHALL change the walk.

#### Scenario: Turned off by the tree
- **WHEN** `.acola` sets `breadth = false`, the host's entry sets `breadth_threads = 2`, and a
  build runs with `--stats`
- **THEN** `--stats` reports the push as off

#### Scenario: Turned off for a host
- **WHEN** the host's entry sets `breadth = false`, `.acola` sets `breadth = true`, and a build
  runs with `--stats`
- **THEN** `--stats` reports the push as off

#### Scenario: Threads per host
- **WHEN** the host's entry sets `breadth_threads = 2` and `.acola` does not set `breadth`
- **THEN** the walk runs with 2 threads

#### Scenario: Out of range
- **WHEN** the host's entry sets `breadth_threads = 5`
- **THEN** acola exits non-zero before connecting, and its message names `breadth_threads`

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

### Requirement: Pattern push settings
A pattern SHALL match a path relative to the tree root: `**` crosses directories, `*` and `?`
match within one name, and a pattern that matches a directory SHALL match every file below it.
`push_files` SHALL be read from the tree's `.acola` only. An invalid pattern SHALL be reported as
an invalid `.acola`, naming the pattern. Turning the breadth walk off SHALL turn pattern push off.
No environment variable SHALL change pattern push.

#### Scenario: A directory pattern
- **WHEN** `push_files = ["docs"]` and the tree has `docs/a` and `docs/sub/b`
- **THEN** the contents of both files are pushed

#### Scenario: Invalid pattern
- **WHEN** `.acola` sets `push_files = ["a[b"]`
- **THEN** the run fails as for an invalid `.acola`, and the message names `a[b`

#### Scenario: Walk off
- **WHEN** `.acola` sets `push_files` and the host's entry sets `breadth = false`
- **THEN** no contents are pushed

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

### Requirement: Chained reads
After a build run with `--stats`, acola SHALL report, for file contents and for directory
listings, the waits on the link the build made while mostly alone on it (chained reads), their
wait and serial share, and the share of the build's time spent waiting on the link.

#### Scenario: Parallel reads
- **WHEN** a build's waits on the link all overlap with many others
- **THEN** they are not reported as chained reads and give no suggestion

#### Scenario: An older agent
- **WHEN** the agent sends no wait log
- **THEN** `--stats` says so and suggests nothing

### Requirement: Push hints
After a build run with `--stats`, acola SHALL suggest at most three `push_files` patterns, ranked
by the wait each would remove against the time its push would take, counting every file of the
tree the pattern matches that `push_files` and the patterns before it do not push already. It
SHALL suggest none whose push would take longer than the wait it removes.

#### Scenario: A chain of build-description files
- **WHEN** Linux `defconfig` runs cold over a WAN link with `--stats` and without `push_files`
- **THEN** the first suggested pattern is `**/Kconfig*`, with its seconds saved and bytes pushed

#### Scenario: Listing waits
- **WHEN** a build runs with `--stats` and the breadth walk off, and its waits on the link are
  mostly for directory listings
- **THEN** the report counts them with the directory requests and advises turning the walk on
  instead of suggesting a pattern
