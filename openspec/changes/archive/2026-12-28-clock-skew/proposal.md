# Proposal: A warning on clock skew

## Why

The client stamps the tree's files with its clock; the build host stamps the build's outputs
with its own. make, cargo and most build tools call an output current when it is newer than its
sources, so a build host clock seconds ahead of the client's makes an edit right after a build
look older than that build's outputs: the next build rebuilds nothing, without an error. A
build host without time sync is an easy mistake to make (a new VM) and hard to diagnose from
the build's output alone.

## What Changes

- The agent sends its wall clock in HELLO.
- The client measures the build host's clock offset from it, bounded by the round trip, and
  warns on stderr once per session when the offset is over 1 s beyond that bound: the offset
  and what goes wrong. `--stats` gives the offset.
- No correction: mtimes stay as the client and the build host give them.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `remote-build` (native-protocol): a build host clock out of step with the client's is reported.

## Impact

- Code: `acola-proto` (RemoteHello tag 4), `acola-remote` (`agent.rs`), `acola` (`session.rs`,
  `--stats`).
- Protocol: an optional tag in HELLO; an older peer neither sends nor reads it.
- Docs: `docs/usage.md`, `docs/protocol.md` (generated).
