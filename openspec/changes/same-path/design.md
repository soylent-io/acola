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
  (kernel 7.0 probes). Without `upperdir` an overlay is read-only and needs at least two
  `lowerdir` layers, the upper one hiding the lower one's entry of the same name where either is
  not a directory [?] task 1.1. An overlay shows no mounts under its layers [?] task 1.1.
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
- Existing trees: a tree whose host state has no `mount-path` record (P6) was built before this
  change, at the host path. It keeps the host path, and the agent records that, until `.acola` or
  `config.toml` sets `same_path` explicitly or `acola --forget` drops its state. An upgrade never
  turns stale caches into build failures (clang's module cache, SwiftPM's `.build`).
- The client sends the path in RUN unless the setting is off (P8).

### P2. The path

- The client's path is the canonical path of the tree root (D24's rule): `realpath` of the
  root, as `getcwd` on the client reports it. On macOS `/tmp/x` is `/private/tmp/x`, and on a
  case-insensitive volume the spelling is the one stored on disk, not the one typed
  [?] task 1.3.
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
- On Linux 5.11 and later: an overlay with `lowerdir=<stub>:D` and no upper layer. The stub, a
  directory on the session's `run` tmpfs, holds the chain of new components. Then each mount
  under D is rbind-mounted at its place in the view, since the overlay does not show them (for
  `/`: `/proc`, `/dev`, `/sys`, `/run`, `/home` and others). One mount for D's entries; host
  entries made during the build appear in the view.
- Before 5.11, or when the overlay mount fails (a stub path with a comma or colon): a tmpfs
  with one rbind per entry of D, symlinks copied as symlinks. This is T5's checked private
  root. It is then remounted read-only. Entries made on the host after the session starts are
  missing from it.
- No probe of the kernel version: the script tries the overlay, then the bind view, then falls
  back (P8).
- For D = `/` the script then calls `pivot_root` into the view and detaches the old root, as
  T5 did. For any other D it mounts the view over D (D's original first rbind-mounted into
  `run` as the lower layer, so the overlay does not see itself).
- Writes into a view fail with EROFS, where the host would fail them with EACCES. Writes to the
  tree and to writable host directories behave as without `same_path`.
- Alternatives, considered:
  - A writable overlay over `/` (upper on tmpfs): the build could write anywhere, and those
    writes would vanish at the session's end. That hides mistakes a host build would show.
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

1. build the view, if the plan has one;
2. `mount --rbind <work>/src <client path>` in the view (or over the host path), so the build sees
   the same mount stack at the client's path;
3. `pivot_root` when D is `/`;
4. `cd <client path>/<subdirectory>` and run the command.

- The FUSE descriptor and the agent's own paths stay as they are: the agent serves requests and
  reads host state by `~/.acola/work/<tree id>/`, which the view keeps reachable, because P3
  refuses any path that would hide it.
- `src` stays mounted at its host path inside the namespace; the build can reach the tree there
  too, and does not need to.
- Change overlay-mode needs nothing from this change: its overlay names `src`, not the client
  path, so its comma and colon limit is unchanged, and its copy-back and journal read host state
  by the tree's directory. Whichever change lands second puts steps 1–3 after the overlay
  mount in `ns.sh`.

### P6. Host state and path changes

- Host state stays per tree id in `~/.acola/work/<tree id>/`: mount point, output directories (or
  overlay-mode's `upper/`), metadata cache, kept outputs. No state is keyed by the path.
- The agent writes the path the build saw to `~/.acola/work/<tree id>/mount-path` at each
  session's start. When it differs from the last one (`same_path` switched on or off, or the
  tree moved on the client with `same_path` on), stderr gets one line naming both paths. Output
  directories then hold absolute paths of the old one: tools may rebuild, and some refuse stale
  caches (clang's module cache, SwiftPM's `.build`). `acola --forget HOST` drops the tree's host
  state. Nothing is dropped automatically: a rebuild can take hours.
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

- RUN gains a tagged field with the client's path as bytes, sent only when `same_path` is on and
  the agent announced support in HELLO (native-protocol D5). An older agent gets no field. The
  client prints one line, the agent is too old for `same_path` and should be updated with
  `acola --install`, when the setting is explicit; with the default, only `--stats` says so.
- Any refusal or failure (P2, P3, a host without mount namespaces, a failed mount or
  `pivot_root`) runs the build at `~/.acola/work/<tree id>/src` as with `same_path = false`, and
  `--stats` gets `same_path=off <reason>`. stderr gets one line with the reason when the
  setting was given explicitly. With the default it stays quiet, so a FreeBSD host or a Windows
  client does not print a line on every build. With the view in place, `--stats` shows
  `same_path=overlay` or `same_path=binds`; with the host path kept for an existing tree (P1),
  `same_path=off kept`.
- The fallback never fails a build that would run with `same_path = false`. A build whose outputs need
  the client's path then fails later on the client, so the line names the reason in full.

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

## Risks / Trade-offs

- [The build's `/` is a view: host entries made under D during a session are missing with the
  bind view] → the overlay view shows them; the bind view only on kernels before 5.11.
- [Writes to a view fail with EROFS instead of EACCES] → a tool that tells the two apart is rare;
  the smoke suite covers writes to the tree and the home.
- [Paths in host caches change with the client, and a moved tree rebuilds] → as a local build
  does; P6's warning; `same_path = false` keeps D24's fixed host path.
- [On by default changes what every build's `/` looks like] → only where the path is missing
  on the host; trees from before the change keep the host path (P1); task 4.1's smoke suite and
  the corpus runs of later gates run with it on.
- [Empty directories under the host home] → only where the path needs them, listed and removed
  with the tree's state.
- [A refused path or an old kernel turns the setting off and the outputs then name the host path]
  → the reason in `--stats`, and on stderr when the setting is explicit.
- [`pivot_root` and detaching the old root in a user namespace on older kernels] → [?] task 1.1 on
  kernel 5.14. Where they fail, the fallback runs the build at the usual path.

## Verification

- Unit tests with a fake host (directories, symlinks, writability, mounts, kernel features): P3's
  refusals, P4's plans (a macOS path on a host without `/Users`, another user's `/home/<user>`, a
  path under the host home with missing parents, `/home -> var/home`, a symlink in a writable
  directory refused), the fallbacks, and the precedence of `.acola` over `config.toml`.
- Client tests: the canonical path on case-insensitive APFS, on a case-sensitive volume, under
  `/tmp`, and a Windows path refused.
- Real-host checks only for kernel behaviour (group 1): the read-only overlay with a stub layer,
  submounts, `pivot_root`, `getcwd`, FUSE served through the view.
- End to end: the smoke suite with the default, and a SwiftPM package with resources built for
  macOS on a Linux build host whose tests then run on the Mac (task 4.2).
