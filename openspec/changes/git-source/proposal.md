# Proposal: git source

## Why

Building a commit needs a local clone today, and every file the build reads crosses the client's
link, often its slowest part. The build host can fetch the commit itself, in one compressed
transfer over its own link: a 3,000-file repository in 0.8 s. The client then sends a command and
gets the results.

## What Changes

- `acola --git REPO@REV HOST -- CMD` builds a commit without a local clone. `REPO` is
  `OWNER/REPO` on GitHub or an `https://` URL; `REV` is a full commit hash, a branch or a tag.
- The build host keeps a cache per repository and fetches only what a new commit adds. The build
  runs in a checkout on the host's disk; files that do not change between commits keep their
  times and outputs stay, so builds are incremental.
- Results come back to a directory on the client: `--out DIR`, by default one named after the
  repository. The commit's `.acola` applies; `--pull PATTERN` adds `pull_files` entries for
  repositories without one.
- Private repositories: the client passes a token when the server asks for one, from the user's
  git credentials or a command in `config.toml`. It serves the fetch only and is never written to
  the host's disk or given to the build.
- The host needs `git`, no FUSE. Builds of a local tree do not change.

## Capabilities

### New Capabilities

- `git-source`: builds of a repository's commit that the build host fetches itself.

### Modified Capabilities

None.

## Impact

- Code: `acola` (options, session start), `acola-proto` (HELLO feature, four messages),
  `acola-remote` (fetch, checkout, results), `acola-link` settings (`[git."HOST"]`).
- Security: a fetched commit stays at rest on the build host, unlike a local tree (R2). A cached
  private commit is readable by whoever uses the same host account.
- Requirements: R24 is new; R2, project-requirements P6 and its security-baseline spec name the
  exception.
- Steps: S25 (openspec/reference/project/execution-plan.md).
