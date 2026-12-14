# Design: Store size

## Context

The agent keeps file contents in a RAM store (native-protocol D10): 256 KiB chunks, one LRU
order, a cap of min(25% of RAM, 4 GiB) and at least 64 MiB, allocated as chunks arrive [v]
(`store.rs` at 4c4b0a3, read 2026-12-12). A read on demand is stored and evicts above the cap. A
pushed file (D12 source 6) is stored only while the store stays at most half full, without
evicting; otherwise it is dropped as `no room` [v] (same). D10 already says pushed content nobody
used is evicted first; the store does not do that yet [v] (same).

## Decisions

### S1. The setting

- `store_size` in a host's entry of `~/.config/acola/config.toml`: the store for builds on
  that host. It is a host's property, like `breadth_threads`, so `.acola` does not take it. A
  number is bytes; a string takes a binary multiplier, K, M, G or T, with or without `iB`, in
  any case (`"512M"`, `"8 GiB"`). `KB`, `GB` and fractions are refused: `GB` could mean 10^9.
  One name for the setting, the HELLO field and the `--stats` counter.
- The client refuses a value under 64 MiB (the default's floor) before connecting, naming the key.
- The client sends it in LocalHello's tagged field 3, `store_size`, in bytes. Absent: the agent's
  default. An older agent ignores the tag and keeps its default; an older client sends none.
- The agent takes the value up to half its physical RAM, so a mistyped value cannot ask for more
  than the host has; it never goes below 64 MiB.

### S2. Pushes fill the whole store

- A push is kept while the store's bytes stay within its cap, without evicting anything; otherwise
  it is dropped as `no room`. The half is gone.

### S3. Unread pushed chunks are evicted first

- The store keeps a second order of the pushed chunks not read yet, by arrival. Above the cap it
  evicts from that order first, oldest first, then the least recently used of the rest. A pushed
  chunk leaves that order at its first read and from then on is an ordinary chunk.
- So pushes never cost the build a chunk it read, as the half ensured, and they use the room the
  build does not.
- The store counts the pushed chunks evicted unread. Pushed files are at most 256 KiB, one chunk
  each, so chunks are files [v] (the walk skips larger files, `docs/usage.md`; CHUNK is 256 KiB).

### S4. `--stats`

- The cache line gives the store's size; the push line gives the pushed files evicted before
  their first read, beside `never read`.

## Risks / Trade-offs

- [A push that names more than the build reads fills the store, and a later read evicts pushed
  files the build was about to read] → those are read on demand, as a dropped push would be;
  `--stats` counts them.
- [`store_size` above what the host can spare] → bounded by half the RAM; the store allocates only
  what it holds [v] (`Store::new` allocates no chunk; unit test of the bound, 2026-12-12).

## Verification

- Unit tests: store eviction order and full-store pushes; the agent's bound; the setting's parse
  and refusal; HELLO's tag round trip; the `--stats` lines.
- Smoke suite against a Linux build host.
- Gate: FreeBSD buildkernel cold over a WAN link with `push_files = "**/*"`,
  `store_size = "512M"` and `--stats` (each run starts with an empty store, so it must be smaller
  than one run's pushes): pushed files evicted unread counted, the build passes, total recorded
  in tests/bench/linux-wan.md against push-all's 145 s.
