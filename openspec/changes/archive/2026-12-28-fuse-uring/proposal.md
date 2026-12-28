# Proposal: FUSE over io_uring

## Why

native-protocol task 9.2 asks for FUSE over io_uring (D28): requests and replies pass through
shared rings instead of a read and a write system call each. Task 9.6 found that nearly every
request reaching the agent is an open or release answered in a few microseconds (D28), so the
system calls around them are a large part of their cost. `fuser` 0.19.0 has no io_uring; a
contributor's fork has the transport on top of 0.19.0 (D14).

## What Changes

- The agent can depend on that fork of `fuser`, pinned by git revision, with its `io-uring`
  feature, until a `fuser` release has the transport (D14). Released builds leave it out
  (crates.io takes no git dependency): the io_uring code is behind the `acola_fuse_uring` cfg.
- An agent built with it asks `fuser` for io_uring, one ring per `/dev/fuse` reader (`fuse_queues`); where the kernel offers no rings (older than 6.14, or the `fuse` module's
  `enable_uring` off, which only root can turn on), the session runs over `/dev/fuse` as before.
- `--stats` gives the number of rings.
- A measurement on the corpus over a LAN link with io_uring on and off.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `remote-build` (native-protocol): FUSE over io_uring wherever the kernel offers it, in an agent
  built with the transport.

## Impact

- Code: workspace `Cargo.toml` (`fuser`), `acola-remote` (agent), `acola` (`--stats`).
- Protocol: none.
- Docs: `docs/usage.md`; native-protocol design.md D14, D28.
- native-protocol task 9.2's io_uring part is this change's; passthrough and `splice` stay with
  9.2. Steps: S9 (openspec/reference/project/execution-plan.md).
