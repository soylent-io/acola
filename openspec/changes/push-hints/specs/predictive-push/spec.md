## ADDED Requirements

### Requirement: Push hints
After a build run with `--stats`, acola SHALL report the reads the build waited on while mostly
alone on the link (chained reads), for file contents and for directory listings, their wait and
their serial share, and the share of the build's time the build spent waiting on the link. It SHALL suggest at most three `push_files` patterns, ranked by the wait
each would remove against the time its push would take, counting every file of the tree the
pattern matches, and SHALL suggest none whose push would take longer than the wait it removes.

#### Scenario: A chain of build-description files
- **WHEN** Linux `defconfig` runs cold over a WAN link with `--stats` and without `push_files`
- **THEN** the first suggested pattern is `**/Kconfig*`, with its seconds saved and bytes pushed

#### Scenario: Parallel reads
- **WHEN** a build's waits on the link all overlap with many others
- **THEN** they are not reported as chained reads and give no suggestion

#### Scenario: Listing waits
- **WHEN** a build runs with `--stats` and the breadth walk off, and its waits on the link are
  mostly for directory listings
- **THEN** the report counts them with the directory requests and advises turning the walk on
  instead of suggesting a pattern

#### Scenario: An older agent
- **WHEN** the agent sends no wait log
- **THEN** `--stats` says so and suggests nothing
