# Proposal: metadata-only copy-up in the agent's union

## Why

The agent's union (change macos-overlay) copies a client file whole to the upper layer before
any change to it, also a change of its mode or times only. A copy-up of a file whose content is
not on the host waits for all of it from the client. A no-op git build on a macOS build host
spends 1.3–2.2 s of reply time in 275 such setattrs (union-async, design.md Measurement): most
of the 2–3 s a no-op overlay build takes over a plain one.

The copy-back also loses a change of a client file's mode alone: it takes an upper file with the
client's size and mtime for the client's own.

## What Changes

- A change of a client file's mode or times makes a metadata copy in the upper layer: the
  file's attributes without its content, as overlayfs's `metacopy=on`. Its content is read from
  the client's tree until something writes to it, renames it or links it; then it is copied.
- An open with `O_TRUNC` and a truncation to size 0 copy no content.
- The copy-back sends a metadata copy's mode and mtime to the client, without content.
- The copy-back compares an upper file's mode too, so a mode change comes back on every host.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `fuse-union` (macos-overlay): the union's semantics gain overlayfs's `metacopy`; a change of
  a client file's mode comes back.

## Impact

- Code: `acola-remote` (`union.rs`, `overlay.rs`, `replay.rs`, `xattr.rs`).
- The upper layer gets one more extended attribute, `user.overlay.metacopy`, only on macOS
  hosts. No protocol or configuration change. Steps: S22
  (openspec/reference/project/execution-plan.md).
