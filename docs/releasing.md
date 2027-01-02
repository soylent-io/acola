# Releasing

A tag `v<version>` matching `[workspace.package] version` in `Cargo.toml` runs
`.github/workflows/release.yml`: the unit tests, the Linux, FreeBSD, macOS and Windows packages
(the Windows ones are experimental and not signed), a draft GitHub release with `SHA256SUMS` (a
prerelease for `X.Y.Z-rcN`), then the crates.io publish once that is switched on. A version bump changes `[workspace.package] version` and the `=<version>` of every
internal dependency in `[workspace.dependencies]`; `scripts/version.sh` fails when they differ.

Publish the draft GitHub release before announcing the crates: a client installed from
crates.io downloads its Linux agent from the release of its own version, and a draft serves no
files.

## crates.io: first publish, by hand

crates.io sets up trusted publishing only for a crate that exists, so the first version of each
crate is published from the maintainer's machine, with `scripts/publish-crate.sh` (needs `jq`,
`curl` and `gh`). Once:

1. Publish the GitHub release of the tag (above).
2. Sign in at <https://crates.io> with GitHub, verify the account's e-mail address, and create
   an API token (Account Settings → API Tokens) with the `publish-new`, `publish-update`,
   `change-owners` and `trusted-publishing` scopes and a short expiry.
3. `cargo login` and paste the token.
4. From a clean checkout of the release tag:

       scripts/publish-crate.sh <owner> -a

   `<owner>` is a second owner for every crate, so that losing one account does not orphan them:
   a GitHub user, or `github:soylent-io:<team>` for a team (the team's organisation must grant
   crates.io access). `-a` takes every publishable workspace crate, in
   dependency order (`acola-proto`, `acola-link`, `acola-local`, `acola-tools`, `acola-remote`,
   `acola`, `cargo-acola`); naming crates instead takes those. For each crate the script runs
   `cargo publish --dry-run`, asks before publishing, adds the owner and enables trusted
   publishing from `release.yml` (owner `soylent-io`, repository `acola`, no environment). It
   refuses a dirty tree, a HEAD other than the tag and a draft or missing release, and skips
   each step already done, so a rerun after a failure resumes where it stopped.
5. Revoke the API token: `cargo logout`, and delete it on crates.io.
6. `gh variable set CRATES_IO_PUBLISH --body true`. From the next tag on, the release
   workflow's `crates-io` job publishes with a short-lived token from trusted publishing.

A tag whose `crates-io` job stopped halfway cannot be rerun: cargo refuses versions already
published. Publish the missing crates from `main` instead:
`gh workflow run release.yml --ref main -f crates_tag=v<version>`.

A version on crates.io can be yanked (`cargo yank --version <version> <crate>`) but never
replaced: a broken release needs a new version.
