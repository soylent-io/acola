## ADDED Requirements

### Requirement: Pattern push
When the tree's `.acola` sets `push_files`, the breadth walk SHALL push the contents of every
matching file after the listing that names it, below the build's own requests and the pushed
listings. It SHALL
push no file over 256 KiB, none in an output directory, none twice and none the build has read,
and SHALL stop pushing contents after 64 MiB in a session.

#### Scenario: Build-description files
- **WHEN** `.acola` sets `push_files = ["**/Kconfig*"]` and Linux `defconfig` runs cold over a WAN
  link with `--stats`
- **THEN** the config step's file reads that wait on the network are fewer than 10% of those of
  the same build without `push_files`

#### Scenario: A file read before its push
- **WHEN** the build reads a matching file before the walk reaches it
- **THEN** the walk does not push it

### Requirement: Pushed contents on the build host
The build host SHALL keep pushed contents in its content store without evicting other content, in
at most half of the store, and SHALL answer a read of a pushed file from the store without asking
the local machine.

#### Scenario: A pushed file read
- **WHEN** a pushed file is in the content store and the build reads it
- **THEN** the read is answered without a request to the local machine

#### Scenario: A file changed after its listing
- **WHEN** a matching file changes locally between its listing and its push
- **THEN** the build host drops the pushed contents and reads the file on demand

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
