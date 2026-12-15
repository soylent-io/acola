# Proposal: FUSE over io_uring

## Why

native-protocol task 9.2 asks for FUSE over io_uring (D28): requests and replies pass through
shared rings instead of a read and a write system call each. Task 9.6 found that nearly every
request reaching the agent is an open or release answered in a few microseconds (D28), so the
system calls around them are a large part of their cost. `fuser` 0.19.0 has no io_uring; a
contributor's fork has the transport on top of 0.19.0 (D14).

## What Changes

- The agent depends on that fork of `fuser`, pinned by git revision, with its `io-uring`
  feature, until a `fuser` release has the transport (D14).
- `fuse_uring = true` in a host's entry of `~/.config/acola/config.toml` asks for io_uring; the
  client sends it in its HELLO. The agent asks `fuser` for one ring per `/dev/fuse` reader
  (`fuse_queues`); where the kernel offers no rings (older than 6.14, or the `fuse` module's
  `enable_uring` off, which only root can turn on), the session runs over `/dev/fuse` as before.
- `--stats` gives the number of rings.
- A measurement on the corpus over a LAN link with io_uring on and off.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `remote-build` (native-protocol): `fuse_uring` is a host setting.

## Impact

- Code: workspace `Cargo.toml` (`fuser`), `acola-proto` (HELLO tag 5), `acola-link` (host
  settings), `acola-remote` (agent), `acola` (wiring, `--stats`).
- Protocol: LocalHello gains tagged field 5, `fuse_uring`, safe to ignore: an older agent reads
  `/dev/fuse`.
- Docs: `docs/usage.md`, `docs/protocol.md` (generated); native-protocol design.md D14, D28.
- native-protocol task 9.2's io_uring part is this change's; passthrough and `splice` stay with
  9.2. Steps: S9 (openspec/reference/project/execution-plan.md).
