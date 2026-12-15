# Proposal: Build at the client's path

## Why

The build sees the tree at `~/.acola/work/<tree id>/src` (native-protocol D24), so absolute paths
the build bakes into its outputs name the build host's path, not the client's:

- SwiftPM writes the absolute path of `.build` into each `Bundle.module` accessor
  (`resource_bundle_accessor.swift`). After a macOS cross build on a Linux build host through
  acola, `swift test --skip-build` on the Mac fails with "could not load resource bundle" at
  `/home/<user>/.acola/work/<id>/src/.build/...`. Prefix maps do not help: the accessor holds a
  string literal.
- Debug information, compiler and module caches, `compile_commands.json` and build records name
  the host path too. Tool-integration T5 rewrites a few report formats after the build. All
  other files keep the host path.

If the build sees the tree at the client's own absolute path (`/Users/<user>/work/proj`), these
paths are valid on the client as written. Tool-integration T5 planned this as `same_path = true`
and checked that a private root works without root on one Linux host. This change designs that
setting in full: how the path is made on hosts without it, refused paths, host state and path
changes, the overlay mode, and fallback.

## What Changes

- On by default (`same_path`, set to `false` in `.acola` or per host in
  `~/.config/acola/config.toml` to turn it off): on a Linux build host the build sees the tree
  at the client's canonical tree root path, inside the build's user and mount namespaces only.
  Trees built before this change switch to the client's path at their next session; stderr
  names both paths and says to remove stale in-tree caches if the build fails.
- The agent makes the path exist only in the build's mount namespace, without root and without
  touching the host's `/`. Where the host user cannot write the deepest existing parent of the
  path (`/` for `/Users/...`), it mounts a read-only view of that directory with the missing
  components added: a tmpfs root with bind mounts of the host's entries (T5's private root),
  pivoted into. An overlay was considered and rejected (design.md P4). Where the host user can
  write it (a path under the host home), the agent creates the missing directories there.
- Paths that would hide what the build needs (`/`, `/usr`, an ancestor of the host home or of
  `~/.acola`) are refused. A Windows client path is refused. Elsewhere (FreeBSD and macOS hosts,
  a refused path, a failed mount) the build runs at the usual path, with the reason in `--stats`,
  and on stderr when the setting was given explicitly.
- Host state stays keyed by tree id in `~/.acola/work/<tree id>/`; only the build's view
  changes. The agent records the last path the build saw and warns when it changes, since output
  directories then hold paths that are no longer valid.
- The tree is bind-mounted at the client's path after output directories, and after the overlay
  of change overlay-mode, are in place under `src`. Both modes keep their mount stacks.
- Not solved here, only noted: one build shared by several git worktrees of a project, at a
  fixed path per project, with concurrent builds serialized (design.md P10).

## Capabilities

### New Capabilities

- `same-path-build`: the build at the client's path, refused paths, fallback, and path changes.

### Modified Capabilities

None in `openspec/specs/`. remote-build (still in change native-protocol) says the tree is
mounted at the same host path in every session, and a moved tree keeps it. With `same_path` on
by default, that holds only with `same_path = false`; native-protocol's remote-build spec gets
that qualifier.

## Impact

- Code: `acola-tools` (`.acola` and `config.toml`: `same_path`; the path rules and the mount
  planner as pure functions), `acola-local` (the canonical tree root path), `acola-proto` (RUN's
  path, negotiated), `acola-remote` (the namespace script runs the plan; the path record; created
  directories removed with the tree's state), `acola` (`--stats`, messages).
- Protocol: RUN carries the client's path unless `same_path` is off; negotiated (native-protocol
  D5), off with a notice when the agent lacks it.
- Docs: native-protocol design.md D23 and D24; tool-integration T5 and its task 2.3 (the
  `same_path` part is this change); `docs/usage.md`.
- Steps: S18 (openspec/reference/project/execution-plan.md). Needs native-protocol S5 only.
- Change overlay-mode: no change to its files or its mount stack. Whichever of the two lands
  second puts the same-path step after the overlay in the namespace script (design.md P5).
