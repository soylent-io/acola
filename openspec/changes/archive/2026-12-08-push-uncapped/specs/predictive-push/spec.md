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
- **WHEN** `push_files` names 72 MB of files of at most 256 KiB and half the build host's content
  store holds 72 MB
- **THEN** the walk pushes every one the build has not read first, and the build waits on the
  network for none it reads after its push

#### Scenario: A dropped push says why
- **WHEN** the build host drops a pushed file
- **THEN** `--stats` counts it under its reason: read on demand first, changed since its
  listing, written by the build, no room in the store, not a file, or not listed
