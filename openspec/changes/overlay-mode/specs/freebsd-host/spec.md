## MODIFIED Requirements

### Requirement: Refused modes on FreeBSD
On a FreeBSD build host the client's path SHALL be off, and the overlay mode SHALL be off where
`.acola` does not set `overlay = true` (the mode is not taken by default there), `unionfs` is not
loaded, the tree's upper directory is not on UFS, or the host's entry in the client's
`config.toml` lacks `overlay = true`: the build SHALL run in plain mode at the host path.
`--stats` SHALL give the reason for the client's path, and stderr SHALL give it when `same_path`
was explicit; for the overlay mode both SHALL give it where `.acola` sets `overlay = true`.

#### Scenario: Overlay asked for
- **WHEN** `.acola` has `overlay = true` and the build runs on a FreeBSD host without `unionfs`
  loaded
- **THEN** stderr says the overlay mode is off on this host because `unionfs` is not loaded,
  `overlay_refused` is 1 in `--stats`, and the build succeeds

#### Scenario: Upper directory on ZFS
- **WHEN** `.acola` has `overlay = true` and the tree's upper directory on the FreeBSD host is on
  ZFS
- **THEN** stderr says the overlay mode is off on this host because unionfs needs the upper
  directory on UFS, and the build succeeds in plain mode

#### Scenario: Host entry without overlay
- **WHEN** `.acola` has `overlay = true` and the FreeBSD host's entry in `config.toml` lacks
  `overlay = true`
- **THEN** stderr says the overlay mode is off on this host and how to turn it on,
  `overlay_refused` is 1 in `--stats`, and the build succeeds in plain mode

#### Scenario: Overlay not set
- **WHEN** `.acola` does not set `overlay` and the build runs on a FreeBSD host
- **THEN** the build runs in plain mode, and stderr and `--stats` say nothing of a refusal (the
  notice that `outputs` file globs apply only in the mode remains)

#### Scenario: same_path explicit
- **WHEN** `.acola` has `same_path = true` and the build runs on a FreeBSD host
- **THEN** stderr says same_path is off because FreeBSD hosts have no private mount namespace,
  and the build runs at the host path
