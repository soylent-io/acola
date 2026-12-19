# Proposal: union without waiting threads

## Why

The agent's union (change macos-overlay) calls `Fs` and waits for its answer on one of 16
worker threads. A request that needs the client's tree (a lookup of a listing not yet fetched,
a copy-up's reads) holds a worker for a round trip; 16 such requests stop every other one that
needs a worker, also those that need only the host's disk.

## What Changes

- The union's requests are futures: an answer from the client's tree wakes its request, and no
  thread waits for one. A request runs on the FUSE thread until it first waits, then on a few
  executor threads that only do host-side work.
- Copy-ups of one node wait for each other without a thread.
- The 16-worker pool goes.
- Nodes the kernel forgot go, with their lookups of the client's tree, once nothing else holds
  them.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `fuse-union` (macos-overlay): requests that wait for the client's tree do not hold up others.

## Impact

- Code: `acola-remote` (`union.rs`, `fuse/union.rs`, a small executor).
- No protocol or configuration change. Steps: S22 (openspec/reference/project/execution-plan.md).
