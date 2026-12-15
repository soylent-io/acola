# Design: Build at the client's path

## Context

- The build sees the tree at `~/.acola/work/<tree id>/src`, the same path in every session
  (native-protocol D24). On Linux the agent runs the namespace script under `unshare --user
  --map-root-user --mount --propagation private --pid --fork --kill-child --mount-proc`. The
  script mounts acola's FUSE file system at `src` and bind-mounts output directories under it
  (D23, `crates/acola-remote/src/platform/ns.sh`).
- SwiftPM writes the absolute path of each resource bundle under `.build` into the generated
  `resource_bundle_accessor.swift` as a string literal [v] 2026-12-15: a macOS cross build of a
  SwiftPM package with resources on a Linux build host through acola. `swift test --skip-build`
  on the Mac then failed with "could not load resource bundle" at the host path.
- Tool-integration T5 planned `same_path = true` as a private root of bind mounts, pivoted into
  inside the namespaces, and checked it [v] 2026-12-04 on a 2-CPU Ubuntu 22.04 build host
  (kernel 6.8, tool-integration task 1.2). As the unprivileged user, in `unshare -Urm`: a tmpfs,
  one `--rbind` per top-level entry of `/` (symlinks copied as symlinks), `/Users/<user>/work/x`
  made on the tmpfs with a tree bound there, `pivot_root`, `umount -l` of the old root. The
  working directory was `/Users/<user>/work/x`, and `/usr`, `/proc` and `cc` worked. The host's `/`
  got nothing.
- `getcwd(3)` returns the path through the mount tree of the caller's root and follows no
  symlinks back. A path reached through a host symlink (`/home -> var/home` on some
  distributions) is reported by its target, so every component of the client's path must be a
  real directory in the build's view.
- overlayfs mounts without privileges in a user namespace since Linux 5.11 [v] change overlay-mode
  (kernel 7.0 probes). A read-only overlay of `/` makes every directory on the root file system
  read-only, the user's own included (`/tmp` or `/home` where they are not mounts of their own);
  a writable one keeps writes in its upper layer, away from the host's directory (P4).
- The host user cannot write `/` or `/home` without root, so the build cannot write there today.
  Inside the namespace it is uid 0, but only of the namespace: host permissions still apply to
  host directories.
- Change overlay-mode is being built beside this one. As implemented (its V13), it mounts its
  overlay on `src` itself, over the FUSE mount, with `lowerdir=src`. Its mount options carry the
  host home path, so a home with a comma or colon turns the mode off.

## Goals / Non-Goals

- Goals: by default (`same_path`), the build's working directory, `getcwd` and every absolute path it
  writes name the client's path. No root, and nothing on the host outside the namespace, except
  empty directories under the host home where a path needs them. The host's files and the host
  home stay visible to the build as with `same_path = false`. A clear message where the host cannot
  do it.
- Non-goals: rewriting paths in outputs (tool-integration T5 keeps its few formats for builds
  without `same_path`); FreeBSD and macOS build hosts (no mount namespace, P9); Windows client
  paths; sharing one build between several trees (P10).

## Decisions

### P1. The setting

- On by default. `same_path = false` in `.acola` turns it off for the tree; `same_path` in a
  host's entry of `~/.config/acola/config.toml` sets it for every tree built on that host. `.acola`
  wins where both are set, since a project that needs one or the other knows it. Never an
  environment variable.
- Why on: a build through acola then writes what a local build would write, so absolute paths
  in outputs, debug information, caches and build records are right on the client with nothing
  to configure. Without it, every tool that bakes a path needs its own fix (prefix maps, T5's
  rewrites), and some cannot be fixed (SwiftPM's resource accessors, Context). It needs nothing the build host
  does not already provide: the user and mount namespaces acola runs in (D23).
- What it costs, and why each is acceptable:
  - A tree moved on the client is built at its new path, so tools that key caches by path
    rebuild, as they do after a local move. The host path of D24 survived moves. remote-build's
    "Moved tree" scenario holds only with `same_path = false`.
  - The build's `/` is a read-only view where the path needs one (P4). Writes there fail with
    EROFS where the host fails them with EACCES, which is the same outcome.
  - Host caches outside the tree (ccache, sccache, Go's build cache) name client paths, so trees
    of two clients at different paths share fewer entries. Today each tree has its own host path,
    which shares none.
- Existing trees take the client's path too, at their next session: no compatibility rule
  keeps a tree built before this change at the host path. The agent records the host path such
  a tree's builds saw, so P6's warning names both paths, and it tells the user to remove stale
  in-tree caches (clang's module cache, SwiftPM's `.build`) if the build fails.
  `same_path = false` keeps the host path.
- The client sends the path in RUN unless the setting is off (P8).

### P2. The path

- The client's path is the canonical path of the tree root (D24's rule): `realpath` of the
  root, as `getcwd` on the client reports it. On macOS `/tmp/x` is `/private/tmp/x`, and on a
    case-insensitive volume the spelling is the one stored on disk, not the one typed
  [v] 2026-12-15, on an older Intel Mac (macOS 26, APFS): `realpath`, and so Rust's
  `fs::canonicalize`, equals `getcwd` and the shell's `pwd -P` for the root typed in another
  case, under `/tmp` and `/TMP`, and through a symlinked parent: `/private/tmp/...` with the
  stored spelling each time.
- The build runs in the same subdirectory below the root as today, at
  `<client path>/<subdirectory>`, with `PWD` set to it.
- A Windows path (`C:\...`) has no form a Linux build could write that is valid on Windows, so
  `same_path` is off there with a notice. Change windows-client may map it later.
- The host is case-sensitive: a path the build spells in another case than the disk does is
  not found, as for names inside the tree (D22).

### P3. Refused paths

A pure function of the client path and the host's facts. It refuses, with the reason, a path that:
- is not absolute, or is `/`;
- equals or is an ancestor of the host home, `~/.acola`, the agent's executable, or the
  namespace script's working directory;
- equals or is an ancestor of a system directory: `/bin`, `/boot`, `/dev`, `/etc`, `/lib*`,
  `/opt`, `/proc`, `/run`, `/sbin`, `/sys`, `/tmp`, `/usr`, `/var`;
- lies under `/proc`, `/sys` or `/dev`.

A path inside another host directory is allowed (`/usr/src/linux`, `/tmp/x`, a host directory
with the same path): the tree hides that host directory from the build only, in its namespace.

### P4. Making the path exist

The planner walks the client path from `/` over the host's directories, behind a trait (`lstat`,
`readlink`, writable by the user, mounts under a directory) with a fake in the tests. Let A be
the longest prefix of the path whose components are all real directories on the host, and c the
next component.

| Case | Plan |
|---|---|
| A is the whole path | bind the tree over it |
| c is missing and the user can write A (a path under the host home) | create the missing directories under A on the host, recorded in the tree's state; bind the tree there |
| the user cannot write A, or c is a symlink | a view of A (below) holding c; bind the tree at the path in the view |
| c is a file, or c is a symlink and the user can write A | refused: a view of a writable directory would make the user's writes there fail |

The view of a directory D (`/` for `/Users/...`, `/home` for another user's `/home/<user>/...`):
- Its entries are D's, read-only, with c added or replaced by a directory. Inside c, a host
  directory that c resolves to is shown in the same way: as a bind when the user can write it
  (so `/home/<user>` through `/home -> var/home` stays writable), else as a view of its own.
  New components are empty directories of the view.
- The view is a tmpfs with one rbind per entry of D, symlinks copied as symlinks: T5's checked
  private root. Binds keep each entry's own permissions, so the user's home and `/tmp` stay
  writable however they are mounted. Entries made in D itself on the host after the session
  starts are missing from it.
- Every view lives in one tmpfs root: the script mounts it, calls `pivot_root` into it with the
  old root below it, builds the views from the old root's directories (so no bind copies the
  root being built), binds the tree at the path, detaches the old root and remounts the new one
  read-only. A view of a directory below `/` is a directory of that root.
- Writes into a view fail with EROFS, where the host would fail them with EACCES. Writes to the
  tree and to writable host directories behave as without `same_path`.
- Alternatives, considered:
  - A read-only overlay of D with a stub layer holding the new components
    (`lowerdir=<stub>:D`, Linux 5.11 and later): one mount instead of one per entry, and host
    entries made during the build would appear. Rejected: the view of `/` would make every
    writable directory on the root file system read-only (a home or `/tmp` that is not a mount
    of its own), and binding each of them back means finding them all.
  - A writable overlay over `/` (upper on tmpfs or disk): the build could write anywhere, and
    its writes to the host's directories (`/tmp`, the home) would land in the upper layer, unseen
    by the host and lost or kept apart. That hides mistakes a host build would show.
  - A tmpfs over a top-level directory: only for paths whose first component exists on the host
    (`/home`). It hides that directory's other entries unless they are bound, which is the bind
    view anyway.
  - A directory made once by root (`/Users` owned by the user): simplest at run time, and the
    only way without a mount namespace. But it needs root on every host, and it puts the client's
    layout on the host for every process. Kept only as what a FreeBSD or macOS host would need
    (P9).

### P5. Mount order

In the namespace script, after everything under `src` is mounted (the FUSE mount, output
directory binds, and in change overlay-mode the overlay on `src`):

1. `pivot_root` into the view's tmpfs root and build the view, if the plan has one;
2. `mount --rbind <work>/src <client path>` in the view (or over the host path), so the build sees
   the same mount stack at the client's path;
3. `cd <client path>/<subdirectory>` and run the command.

- The FUSE descriptor and the agent's own paths stay as they are: the agent serves requests and
  reads host state by `~/.acola/work/<tree id>/`, which the view keeps reachable, because P3
  refuses any path that would hide it.
- `src` stays mounted at its host path inside the namespace; the build can reach the tree there
  too, and does not need to.
- Change overlay-mode needs nothing from this change: its overlay names `src`, not the client
  path, so its comma and colon limit is unchanged, and its copy-back and journal read host state
  by the tree's directory. Whichever change lands second puts steps 1–2 after the overlay
  mount in `ns.sh`.

### P6. Host state and path changes

- Host state stays per tree id in `~/.acola/work/<tree id>/`: mount point, output directories (or
  overlay-mode's `upper/`), metadata cache, kept outputs. No state is keyed by the path.
- The agent writes the path the build saw to `~/.acola/work/<tree id>/mount-path` at each
  session's start. When it differs from the last one (`same_path` switched on or off, or the
  tree moved on the client with `same_path` on), stderr gets one line naming both paths. Output
  directories then hold absolute paths of the old one: tools may rebuild, and some refuse stale
  caches (clang's module cache, SwiftPM's `.build`); the line says to remove those caches if the
  build fails, or to drop the tree's host state with `acola --forget HOST`. Nothing is dropped
  automatically: a rebuild can take hours.
- Directories the agent created under the host home (P4) are listed in
  `~/.acola/work/<tree id>/same-path-dirs`. Expiry and `acola --forget` remove each one that is
  still empty, deepest first.
- Results that come back already name the client's path. Tool-integration T5's rewrite of the
  mount prefix finds nothing to rewrite.

### P7. Several sessions and clients

- Each session has its own mount namespace, so two sessions at the same client path run side by
  side: two clients with trees at `/Users/<user>/proj` (two tree ids, D24) and two sessions of
  one tree (D23's shared tree lock, as today). Neither sees the other's view.
- Created directories under the host home are shared by every tree that needs them; removal
  takes only empty ones.

### P8. Protocol, fallback and reporting

- RUN gains tagged fields 8, the client's path as bytes, sent unless `same_path = false`, and 9,
  whether the setting was explicit (tags 3–7 are left to the parallel changes). An older agent
  skips them (D5). No HELLO capability: the agent's EXIT carries the statistic `same_path GOT`
  (`direct`, `binds` or `off: REASON`), and where it is missing with the setting explicit, the
  client prints one line: the agent is too old and should be updated with `acola --install`.
- Any refusal or failure before the root changes (P2, P3, a host without mount namespaces, a
  failed mount or `pivot_root`) runs the build at `~/.acola/work/<tree id>/src` as with
  `same_path = false`, and `--stats` shows `same_path: off: REASON`. stderr gets one line with
  the reason when the setting was given explicitly. With the default it stays quiet, so a
  FreeBSD host or a Windows client does not print a line on every build. A failure after
  `pivot_root` fails the build: the host path is gone from the namespace by then.
- The fallback never fails a build that would run with `same_path = false`. A build whose outputs
  need the client's path then fails later on the client, so the line names the reason in full.

### P9. Hosts without mount namespaces

- FreeBSD and macOS hosts (D23's later columns) have no private mount namespace. The tree would
  have to be mounted at the client's path for every process of the user, and two sessions of
  one path would collide. `same_path` is off there in this change, with the notice.
- Later, a host whose administrator made the client's top directory (as on a macOS host, where
  `/Users` exists) could mount there when no other session holds the path. Native-protocol task
  11.3 records whether this is worth it.

### P10. Related: one build for several worktrees (not solved)

- Request: the git worktrees of one project (five of them, each a SwiftPM package) share one host
  build, at one fixed path per project, with concurrent builds serialized. Today each worktree
  is its own tree (D24) with its own output directories, and builds every module once.
- Sketch for a change of its own: a project name in `.acola` (`share = "<name>"`) mapping every
  tree that names it, from one client registry, to one host state and one mount path. Sessions
  take that state's lock exclusively, as overlay-mode V8 does. The build sees a fixed path, and
  incremental builds treat a switch of worktree as a checkout of other sources.
- It conflicts with `same_path`: a shared build bakes one path into its outputs, so bundle paths
  are valid for at most one worktree. That would need a client-side path that follows the active
  worktree, for example a symlink the client points at the worktree being built. Open; decided in
  that change.

### P11. As implemented (2026-12-15)

Where the implementation differs from P1–P10; the decisions above stand otherwise.
- The agent passes its request to the namespace script as an argument (`platform::Launch`):
  `on` or `off`, `explicit` or `default`, then the path or the reason, one per line; a client
  path that is not UTF-8 is off, as the agent's arguments are UTF-8. The namespace script runs
  `acola agent --same-path WORK SRC REQUEST` after everything under `src` is mounted. Before the
  build, the agent records the host path for a tree with `src` and no `mount-path`, built before
  same-path, and removes the request file earlier agents left. The helper plans,
  mounts, writes `same-path-got`, `mount-path` and `same-path-dirs`, and prints the directory
  the build's working directory is below. `ns.sh` changes at its arguments and its `cd`.
- The planner is `acola-remote`'s `samepath` module and the executor `platform::samepath`
  (Linux), with no `acola-tools` part. The planner binds a
  symlinked component's whole target when the rest of the path can be made there
  (`/home -> var/home`: `/var/home` bound at `/home`), and builds a view of it only where it
  cannot.
- `same_path` in `acola-tools`' `Settings` is gone: the client resolves `.acola` over the
  host's `config.toml` entry (`acola-link`'s `HostSettings`) itself.
- Directories the agent made are removed at expiry and `--forget` when empty and when no other
  tree on the host lists them or saw a path below them (`mount-path`), so a running build of
  another tree at the same client path keeps its mount point.
- [v] 2026-12-15, on a Linux build host with kernel 7.0, from an older Intel Mac client: a tree
  at `/private/tmp/...` builds with `pwd` and `/bin/pwd -P` at that path, the host's `/` listing
  plus `private`, home and `/tmp` writable, `/` read-only (EROFS); in a nested namespace on the
  same host, a path under the home made its directories (`direct`), another user's
  `/home/<user>/proj` and `/srv/x/proj` got a view (`binds`), and `/home` was refused with the
  line on stderr. A SwiftPM package with a resource bundle, built for macOS
  (`--swift-sdk x86_64-apple-macosx`) through acola: `swift test --skip-build` on the Mac passes
  by default, and with `same_path = false` fails with "could not load resource bundle" at the
  host path. Switching the setting warned with both paths; with `.build` kept, the build then
    failed on clang's module cache from the other path, as P6 expects.
- [v] 2026-12-15, same hosts, task 1.2: in a mount namespace whose read-only root has `/home`
  as a symlink to `var/home`, `/Users/<user>/proj` got a view with the `home` symlink copied,
  another user's `/home/<user>/proj` a view of `/var/home` at `/home`, and a path under the host
  home `/var/home` bound at `/home` with its directories made on the host; `pwd -P` gave the
  client path each time, and a file written under the home was on the host's disk afterwards.
- [v] 2026-12-15, same hosts, with overlay-mode's `overlay = true` (its task 6.4): the smoke
  suite passes; a make tree at a client path under `/private` built at that path
  (`same_path: binds`, `overlay: on`), the overlay mounted at the client path with its output
  directory there and not in the local tree, the second build up to date, neither `/private` nor
  `/Users` on the host during the build. After the request moved to `Launch` and the executor to
  `platform`: a path under the host home `direct`, another user's `/home/<user>/proj` `binds`,
  `/home` refused with the line on stderr, a Mac tree under `/Users` with `pwd -P` at the client
  path; a tree whose state had no `mount-path` switched to the client path with the warning naming
  both paths, and the next session gave none.
- [v] 2026-12-15, same hosts, tasks 4.1 and 4.3, a tree under `/Users/<user>` with
  `output_dirs = ["target"]` and a make rule: `pwd` from `lib` at the client's path; the output
  directory mounted at `<client path>/target`, the second build up to date, the local `target`
  empty; another process on the host saw no `/Users` during a build; a file written under the
  home was on the host's disk; after Ctrl-C (client exit 130) no build process was left; a
  moved tree built at its new path, warned with both paths and stayed up to date; with
  `same_path = false` its path was `~/.acola/work/<tree id>/src` before and after a move;
  switching back warned with both paths and kept the outputs; an older agent with
  `same_path = true` ran at the host path with the stderr line; a tree first built by an older
  agent kept the host path over two sessions, and took the client's path once
  `same_path = true` was set (a rule since removed: such a tree now switches at its next
  session, P1); two clients (another `HOME`) at one path at the same time each saw their own tree
  and output directory.


## Risks / Trade-offs

- [The build's `/` is a view: entries made directly in D on the host during a session are
  missing from it] → rare for `/` and `/home`; the entries' contents are live binds.
- [Writes to a view fail with EROFS instead of EACCES] → a tool that tells the two apart is rare;
  the smoke suite covers writes to the tree and the home.
- [Paths in host caches change with the client, and a moved tree rebuilds] → as a local build
  does; P6's warning; `same_path = false` keeps D24's fixed host path.
- [On by default changes what every build's `/` looks like] → only where the path is missing
  on the host; task 4.1's smoke suite and the corpus runs of later gates run with it on.
- [Trees from before the change switch path at their next session, and stale in-tree caches can
  fail the build] → P6's warning names both paths and says to remove those caches;
  `same_path = false` keeps the host path.
- [Empty directories under the host home] → only where the path needs them, listed and removed
  with the tree's state.
- [A refused path or an old kernel turns the setting off and the outputs then name the host path]
  → the reason in `--stats`, and on stderr when the setting is explicit.
- [`pivot_root` and detaching the old root in a user namespace on older kernels] → [v] on kernel
  7.0 (P11); older kernels are not checked. A failed `pivot_root` falls back to the usual path.

## Verification

- Unit tests with a fake host (directories, symlinks, writability, mounts, kernel features): P3's
  refusals, P4's plans (a macOS path on a host without `/Users`, another user's `/home/<user>`, a
  path under the host home with missing parents, `/home -> var/home`, a symlink in a writable
  directory refused), the fallbacks, and the precedence of `.acola` over `config.toml`.
- Client tests: the canonical path on case-insensitive APFS, on a case-sensitive volume, under
  `/tmp`, and a Windows path refused.
- Real-host checks only for kernel behaviour (group 1): the bind view, `pivot_root`, detaching
  the old root, `getcwd`, FUSE served through the view.
- End to end: the smoke suite with the default, and a SwiftPM package with resources built for
  macOS on a Linux build host whose tests then run on the Mac (task 4.2).
