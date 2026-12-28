# Proposal: Host state of deleted source trees goes by itself

**Status: work in progress, not decided.** The maintainer has not accepted this plan, and nothing of
it is built. Open questions:

- the waits before a deleted tree's state goes: 1 day, and 7 days with results not copied back;
- whether there is a setting that turns the cleanup off (none, as written here, or a key per host in
  `config.toml`).

## Why

A build host keeps each tree's output directories and overlay upper layer until the tree is
unused for 30 days, or until `acola --forget HOST` runs in its folder. A deleted git worktree or
scratch folder is never forgotten that way, and each worktree is a tree of its own. On 2026-12-26
such leftovers filled a shared build host's 1 TB disk and builds of several projects failed;
removing 978 deleted trees by hand freed 359 GB.

## What Changes

- After a build starts, the client looks through its own tree registry for trees whose folder is
  deleted, and tells the agent their ids. A folder that is only unavailable (an unmounted disk, a
  network share, no permission) does not count.
- The agent removes those trees' state once they are a day unused, or 7 days where an interrupted
  build left results that have not come back. A tree in use stays.
- The removal runs after the session, in a slow background process on the build host. An
  interrupted removal is finished by a later session.
- `--stats` says how many deleted trees the session found on the host.
- The 30-day expiry stays, for clients that never come back. A session that ends in the middle of
  an expiry no longer restarts that tree's 30 days.
- No new setting.

## Capabilities

### New Capabilities

- `host-state-cleanup`: which trees' saved state a build host removes by itself, when, and what
  it never removes.

### Modified Capabilities

None. `overlay-build` (change overlay-mode) and `remote-build`'s tree identity (change
native-protocol) keep their requirements.

## Impact

- Step: S28 in `openspec/reference/project/execution-plan.md`.
- Code: `acola-local` (`identity.rs`), `acola-proto` (one optional message), `acola-remote`
  (`workdir.rs`, `agent.rs`), `acola` (`session.rs`, `lib.rs`: `acola-agent sweep`, `--stats`).
- Protocol: an optional client message. With an older client or agent nothing is reported and only
  the 30-day expiry applies.
- Docs: `docs/usage.md`, `docs/protocol.md` (generated), native-protocol design.md D24.
