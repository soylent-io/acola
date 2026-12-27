# Proposal: a git index that matches the mount

## Why

A rebuild with nothing changed can be slower than the first build. git trusts a file without
reading it only while the inode, owner, size and times its index recorded still match. The
client's git wrote the index, and the mount shows other inode numbers and another owner, so one
`git status` in a build reads every tracked file, one round trip each. Over a 100 ms link that is
262 s of a 326 s Nushell rebuild, and 203 s of a 224 s Prometheus one, where Go's version
stamping runs it.

## What Changes

- When the build reads a `.git/index` of the client's tree, the agent serves it with the mount's
  inode and owner in every entry that still matches the client's file. git then finds unchanged
  files unchanged, with its own default checks, and reads only the others.
- An index the build writes comes back with the client's numbers, so neither the client's next
  `git status` nor the next build reads every file.
- An index in a form the agent does not know is served as it is.
- `--stats` counts the entries matched and left, and a setting in `.acola` turns the change off.

## Capabilities

### New Capabilities

- `git-index`: what a build's git sees of the client's index, and what comes back of an index the
  build writes.

### Modified Capabilities

None.

## Impact

- Code: `acola-remote` (a new module for the index format, the read path, both ways results
  come back), `acola-proto` (one optional RUN field), `acola-tools` and the client (the
  setting), `--stats`.
- Protocol: one optional field, which older agents ignore; older clients send none and get the
  default.
- Docs: `docs/usage.md`, `docs/protocol.md`.
- Steps: S26 (openspec/reference/project/execution-plan.md).
