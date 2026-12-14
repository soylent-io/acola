# Proposal: Store size

## Why

The agent's content store is min(25% of RAM, 4 GiB) on every host, with no setting, and pushed
contents may fill only half of it. On a host with RAM to spare that bounds pattern push for no
reason: with `push_files = "**/*"` Linux pushes 1.06 GB and FreeBSD 0.96 GB (tests/bench/linux-wan.md,
"Push everything"), close to the 2 GiB the half allows. The half exists so pushes never push out
what the build read; evicting pushed contents nobody has read before anything else keeps that
without reserving half the store.

## What Changes

- `store_size` in a host's entry of `~/.config/acola/config.toml` sets the agent's content
  store for that host, in bytes or with a binary multiplier (`"8G"`); the client sends it in its
  HELLO. Without it the agent keeps its default.
- Pushed contents may fill the whole store, still without evicting anything.
- When the store is full, a read evicts pushed contents nobody has read first, oldest first, and
  only then the least recently used of the rest.
- `--stats` gives the store's size and the pushed files evicted before their first read.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `predictive-push` (native-protocol): pushed contents fill the whole store and are evicted
  first; the store's size is a host setting.

## Impact

- Code: `acola-proto` (HELLO tag 3), `acola-link` (host settings), `acola-remote` (store, agent),
  `acola` (wiring, `--stats`).
- Protocol: LocalHello gains tagged field 3, `store_size`, safe to ignore: an older agent keeps
  its default.
- Docs: `docs/usage.md`, `docs/protocol.md` (generated); native-protocol design.md D12 source 6.
- native-protocol task 7.14 is this change's tasks. Order: after push-uncapped (7.13).
