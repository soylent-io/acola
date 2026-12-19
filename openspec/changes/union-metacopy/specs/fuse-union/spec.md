## MODIFIED Requirements

### Requirement: Union semantics
The agent's union SHALL behave as overlayfs with `metacopy` and without `redirect_dir` and
`index`.

#### Scenario: Changing a client file's attributes
- **WHEN** the build changes the mode or times of a file it read from the client
- **THEN** no content of the file is read from the client, the build sees the new attributes,
  and reads return the client's content

#### Scenario: Changing a client file
- **WHEN** the build writes, renames or links a file it read from the client, or truncates it to
  a size other than 0
- **THEN** the file is copied whole to the upper directory first, with the attributes the build
  gave it, and the client's file is not changed during the build

#### Scenario: Truncating a client file
- **WHEN** the build opens a client file with `O_TRUNC` or truncates it to size 0
- **THEN** no content of the file is read from the client

#### Scenario: Removing a client file
- **WHEN** the build removes a file that exists on the client
- **THEN** the build no longer sees it, and the copy-back removes it on the client

#### Scenario: Renaming a client directory
- **WHEN** the build renames a directory that has entries from the client
- **THEN** the rename fails with `EXDEV`

## ADDED Requirements

### Requirement: Attribute changes come back
The overlay mode's copy-back SHALL apply a change of a client file's mode or mtime that the build
made, on every build host, without sending the file's content where the host has a metadata copy.

#### Scenario: chmod in the build
- **WHEN** the build runs `chmod +x` on a script from the client and changes nothing else
- **THEN** the script is executable on the client after the build, and on a macOS build host
  `--stats` counts no data read for it
