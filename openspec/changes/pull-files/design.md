# Design: Pull files from output directories

## Context

- Output directories (native-protocol D23, D24) are bind mounts in the build's namespace from
  the tree's directory on the host's disk; the build's writes there never reach acola's FUSE
  file system, so the agent sees no close and nothing comes back. Locally they are empty
  directories [v] 2026-12-15, the smoke suite's "target/ stays remote" checks and
  `crates/acola-remote/src/platform/ns.sh`.
- `returns`, `keep` and `kind` are parsed from `.acola` and preset rules, and
  `Plan::comes_back(rel, executable)` decides whether a written file comes back: by the rules of
  the innermost output directory holding it, patterns relative to that directory, `keep`
  excluded [v] 2026-12-15, by reading `crates/acola-tools/src/plan.rs` and its tests. No agent or
  client code calls it [v] 2026-12-15, by search on main and on overlay-mode's branch.
- `returns` patterns and `push_files` are compiled by the same function (`plan::glob_set`,
  globset with `literal_separator`): `**` crosses directories, `*`, `?`, `[...]` and `{a,b}`
  stay within one name [v] as above. `push_files` is relative to the tree root and takes a
  pattern that names a directory as naming every file below it; `comes_back` matches file paths
  only [v] as above.
- `fetch` (tool-integration T4) copies files named by path relative to the output root to a
  local path after the build; parsed, used only by the kernel preset's default, by no build yet
  [v] as above.
- Results (D13): CREATE and CLOSE_WRITE in the journal, WDATA uploads 100 ms after the last
  close, BLAKE3 in CLOSE_WRITE for files of 1 MiB or more so the client keeps an equal file
  (`hashed` in APPLIED), apply by temporary file and rename, conflicts with local edits kept and
  set aside as `NAME.acola-build-ID` with exit 70. APPLIED reports each output's local version
  after the apply (D25).
- overlay-mode (implemented on its own branch, V13) keeps host outputs at their tree paths in
  `~/.acola/work/<tree id>/upper/` in both modes (V12), carries `outputs` in RUN, and copies
  back by replaying the upper layer's entries into the FUSE file system's write path, so D13's
  journal and uploads carry them. Its V2 says a file that `returns` names comes back and also
  stays in the upper layer; its V3 plans an inotify watcher on the upper layer (task 3.3).
- SwiftPM: `swift test --skip-build` on macOS runs the test bundle
  `.build/<triple>/debug/<Package>PackageTests.xctest` and the resource bundles
  `.build/<triple>/debug/<Package>_<Target>.bundle` beside it; `.build/debug` is a symlink to
  the triple's directory. It reads nothing else under `.build`: the test bundle and the
  resource bundle are enough, the `.build/debug` link included only for convenience (task 6.1,
  2026-12-19, Swift 6.3.3 on both sides).
- SwiftPM's generated resource bundle accessor (`Bundle.module`) looks for the bundle beside the
  main bundle and then at the absolute path where the build put it. For an `.xctest` run by
  `xctest` the first lookup misses (it looks beside the toolchain's test helper). The second
  holds on the client when the build ran at the tree's own path (`same_path`), and only then:
  run from a copy of the tree at another path, the test stops with "could not load resource
  bundle" (task 6.1).

## Goals / Non-Goals

- Goals: chosen files of output directories come back at their own paths; heavy intermediates
  stay on the host; a file is not sent again while unchanged; removed outputs do not leave stale
  local copies acola put there; one pattern model with `push_files` and overlay-mode.
- Non-goals: rewriting host paths baked into pulled files (the planned change that builds at
  the client's path); pulling empty directories; keeping hard links between pulled files (each name comes back as a
  file).

## Decisions

### P1. The name: `pull_files`

- `pull_files` replaces `returns` in `.acola` and presets. It pairs with `push_files`: push
  sends contents from the client to the host ahead of the build, pull brings outputs from the
  host back; both name the direction from the client. Same pattern rules, same anchor (P2).
- Not `copy_back`: overlay-mode's copy-back moves results off the host (they leave the upper
  layer once the client confirms), while a pulled file is copied and stays on the host for
  incremental builds.
- Not `returns`: its patterns were relative to each output directory, so the natural
  `.build/*/debug/*.xctest` matched nothing. The setting has no users yet (nothing reads it), so
  the rename costs only the parser, the presets and the designs that name it. A `.acola` with
  `returns` fails with an error naming `pull_files`, as every unknown key fails.
- acola stands in for a local build: a pulled file is where the same build run locally would
  have left it, and nothing else. What uses it afterwards (copying it to `dist/`, packaging,
  `swift test --skip-build`) runs locally, outside the build, after acola exits; the build
  command does not change for acola.
- So no `to`, and `fetch` goes: a file lands only at its own path, and no two patterns land on
  one local path. `fetch` existed only for tool-integration's kernel and FreeBSD presets, whose
  object directories are out of the tree, under the output root (`KBUILD_OUTPUT`,
  `MAKEOBJDIRPREFIX`, outside the tree in a local FreeBSD build too), where a file has no local
  path. The object directory is not needed locally, only what its install step makes: the
  build installs into a directory in the tree (`make installkernel DESTDIR=dist`, Linux's
  `make install INSTALL_PATH=dist` and `modules_install INSTALL_MOD_PATH=dist`), as a local
  build would, and those files come back as any result does, with no pull rule. Out-of-tree
  output directories are never pulled from.
  `.acola` with `fetch` fails with an error naming `pull_files`. `push` (a file copied into the
  output root before the build) is unchanged.
- The words: an output directory (or, in the overlay mode, a host output) stays on the host;
  `pull_files` names files of it that also come back; copy-back is overlay-mode's moving of
  everything else. A file is never both pending copy-back and pulled.

### P2. Patterns

Change pull-list (2026-12-19) makes `pull_files` also say what stays on the host: its `!`
entries replace `output_dirs` and `outputs`.

- Compiled with `plan::glob_set` and matched against the path from the tree root, exactly as
  `push_files`: `**` crosses directories; `*`, `?`, `[...]` and `{a,b}` stay within one name; a
  pattern that names a directory names every file below it, so `.build/*/debug/*.xctest` takes
  the whole bundle.
- Entries are `"glob"` or `{ pattern = "glob", kind = "executable" | "library" | "artifact" |
  "any" }`, `kind` tested on each file.
- A string starting with `!` excludes, as in `.gitignore`: entries are read in order and the
  last one that matches a file decides, so `"!build/**/CMakeFiles/**"` after
  `{ pattern = "build/**", kind = "artifact" }` keeps CMake's internals on the host, and a later
  positive pattern can take a file back. An exclusion naming a directory excludes every file
  below it. Exclusions take no `kind`. This replaces `keep`, which `.acola` then refuses with an
  error naming `!`: one list, read top to bottom, instead of two settings.
- `push_files` takes `!` too, compiled by the same function, so the two stay one syntax.
- Only files in output directories are pulled; elsewhere everything the build writes comes back
  anyway. A pattern that can match nothing inside an output directory (`dist/*` with
  `output_dirs = ["target"]`) is a warning when `.acola` is checked.
- Which rules apply: the tree's own `pull_files` apply to every output directory, the presets'
  included (`pull_files = ["target/release/app"]` with the Cargo preset); a preset's apply to its
  own output directories. A file's rules are the presets' entries first, then the tree's, so a
  `!` in `.acola` can exclude what a preset pulls. Presets write their patterns from the tree
  root, their `keep` lists as `!` entries: Maven's
  `**/target/*.{jar,war,ear}`, Cargo's `target/{release,debug}/*` and
  `target/*/{release,debug}/*` (executables and libraries) with `!` for Cargo's internal
  directories, CMake's `build/**` with `!build/**/CMakeFiles/**`.
- No `pull_files`, no pulls: today's behaviour.

```toml
# SwiftPM, cross-built for macOS
output_dirs = [".build"]
pull_files = [".build/debug", ".build/*/debug/*.xctest", ".build/*/debug/*.bundle",
              { pattern = ".build/*/debug/*", kind = "executable" }]

# Cargo
output_dirs = ["target"]
pull_files = [{ pattern = "target/release/*", kind = "executable" },
              "!target/release/{deps,build,incremental,.fingerprint,examples}"]

# Maven, in each module
output_dirs = [{ marker = "pom.xml", dir = "target" }]
pull_files = ["**/target/*.jar"]
```

### P3. Where pulled files land

- At the same path relative to the tree root in the client's tree; missing parent directories
  are created. The rest of the output directory stays as it is locally (empty, or holding
  earlier pulls).
- The build never sees the local copies: in plain mode the bind mount hides the local directory,
  in the overlay mode the directory host output is opaque. So a pull does not change what the
  build reads, and the breadth walk and `push_files` keep skipping output directories (D12).
- Files keep the build's mode (without setuid and setgid, as D13) and mtime; symlinks come back
  as symlinks with their target unchanged. A symlink whose target is absolute and inside the
  build's mount path is sent with a warning naming it: it resolves only on the host, unless the
  tree builds at the client's path (P10).
- Pulled files are not added to D25's kept outputs: the host already has them in the output
  directory, and the build never reads them through acola's file system.

### P4. When they are sent

- End scan, on every build host: after the build exits and before EXIT, the agent walks each
  in-tree output directory, skipping subdirectories no pattern can reach (a pattern's leading components
  matched name by name; `**` reaches everything below), and pulls each matching file that
  differs from the manifest (P5). This scan is the truth: everything else is an early start.
- Streaming, on Linux and FreeBSD build hosts: the agent watches output directories with inotify
  (`IN_CLOSE_WRITE`, `IN_MOVED_TO`, `IN_CREATE` for new directories, added before the directory
  is listed), only directories a pattern can reach, and pulls a matching file 100 ms after its
  last close or move, as D13 uploads; a later close pulls it again. This is the upper-layer
  watcher of overlay-mode V3 (task 3.3) pointed at `upper/` in both modes (V12): one watcher,
  built once, by whichever change gets there first. A watch limit or queue overflow leaves
  everything to the end scan. Behind the remote platform layer (D23). On macOS build hosts
  the agent's file system tells instead (below).
- acola exits after the last pulled file is applied, as for other results (D13). A signal,
  during the build, the overlay mode's copy-back or the pull, stops the pull between files:
  the removals not yet made and the files left wait for the next build, which pulls them as
  they are then, and acola says how many (the client forwards only one signal; 2026-12-18,
  replacing a scan of a build ended by a signal). A lost connection pulls nothing more; the
  next build's scan sends what the manifest does not record as applied.
- Removals (P7) happen only at the end scan, never from the watcher: linkers and SwiftPM replace
  files by writing a new one and renaming, and a streamed removal would delete a local copy that
  is about to come back.

### P5. Not sending unchanged files

- The agent keeps a manifest per tree at `~/.acola/work/<tree id>/pull/manifest`, outside
  `upper/` so that neither mode's layer holds it: per pulled path, the host file's key (device,
  inode, size, mtime and ctime in nanoseconds), its content id (BLAKE3), and the client's version
  after the apply as APPLIED reported it (D25).
- A matching file is skipped when its host key equals the manifest's and the client's current
  version equals the recorded one. The agent gets the client's version by a lookup through its
  own file system, as overlay-mode V13 does; D11's metadata cache answers most of them without a
  round trip.
- A file whose host key changed is hashed; with the same content id and the client's version
  unchanged it is skipped and only its key updated (a relink that wrote identical bytes).
- Otherwise it is pulled. A file of 1 MiB or more carries its BLAKE3 in CLOSE_WRITE, so a client
  that already has the content (a local copy restored by hand, a manifest lost) keeps it without
  WDATA (D13).
- The manifest is replaced by temporary file and rename after the session's last APPLIED; a
  missing or unreadable manifest is empty, which costs one resend of small files and a hash
  check of large ones. It goes with the tree's host state (expiry, `--forget`).
- Lookups over a WAN link: the client's versions mostly come from what the file system already
  knows; `--stats` counts the requests the pull sends to the client as `round trips`. On the
  smoke Cargo tree with 4 pulled files (`target/debug/smoke` and its `.d` files), ~155 ms away:
  0 round trips on a cold build, 2 on a warm one, in plain mode and in the mode alike; they
  follow the directories above the pulled files, not their number [v] 2026-12-18, from the
  development Mac to the development build host (task 5.2), counted then as the pull's waits
  for an answer, which also took in local copies.
- Rejected: content hashes alone. Hashing every matching file at every build reads all of them
  (a large test bundle at each run); the host key skips the unchanged ones without reading.

### P6. How they travel

- A pulled file is replayed into the agent's result path as a new result (CREATE or a write over
  the existing node, then CLOSE_WRITE and WDATA), as overlay-mode V13 replays copy-back. No new
  message: the journal, uploads, hash check, apply, conflict rules and APPLIED are D13's.
- The content is snapshotted into the session's staging first: a reflink (`FICLONE`) where the
  host's file system has it, else a copy. Plain-mode sessions of one tree run side by side (D23),
  and another session can rewrite the file while it uploads; staging's copy cannot change under
  the hash in CLOSE_WRITE. The cost is one copy of the pulled bytes on the host's disk.
- The base for the conflict check (D13) is the client's version from P5's lookup: a local file
  changed after that lookup and before the apply is kept, the build's file goes beside it as
  `NAME.acola-build-ID`, and acola exits 70. A local copy changed between builds is replaced, as
  any build output replaces what was there before.
- RUN carries the tree's pull rules, as overlay-mode V13's RUN carries `outputs`, so presets
  (tool-integration T3) feed it later without another source. A capability bit (D5) says the
  agent pulls files; with an agent that lacks it and a non-empty `pull_files`, the client stops
  before the build and names `acola --install`, rather than build without the files.

### P7. Files removed on the host

- At the end scan, a manifest entry whose host file is gone, or no longer matches (another
  kind), is removed locally with an UNLINK when the client's current version equals the version
  the manifest recorded after its apply; the client's D13 checks still apply. A local copy that
  differs (the user changed it) stays, with one line on stderr; its entry is dropped.
- Directories below the output directory that the removals leave empty are removed; the output
  directory itself stays.
- A pattern taken out of `pull_files`, an output directory taken out of `output_dirs`, or host
  state removed (expiry, `--forget`, overlay-mode's `--drop-outputs`) drops the entries without
  touching local files: they are no longer acola's, and a later build that pulls the same bytes
  keeps them by the hash check.

### P8. The overlay mode

- `outputs` (alias `output_dirs`) says what stays on the host; `pull_files` says which of those
  files also come back. A pulled file stays in the upper layer, is never in overlay-mode's
  journal of pending copy-back, and is never removed from the upper layer on confirmation. Only
  the manifest (P5) records it. overlay-mode's V2 and V3 name `returns` for this and follow the
  rename.
- Files kept by a file glob (`"**/*.o"`) are host outputs too, and `pull_files` matches them
  from the tree root like any other.
- One walk at the end: overlay-mode's scan of the upper layer (V3) also visits host outputs that
  a pattern can reach, with P4's pruning; one watcher (P4).
- overlay-mode V6 drops a kept file whose path the client reports changed since the last
  session. A pulled file's local copy is created by acola, so before calling a path changed that
  check compares the client's version with the manifest's: equal means not a local change.
  Without this, every pull would make the next build rebuild the pulled file.
- The client's durable apply in the mode (V5, V13) applies to pulled files too: they go through
  the same applier. An interrupted pull needs no reconcile: the host copy stays, and the next end
  scan sends it again.
- In the mode a directory host output is not created in the client's tree (V13); pulling a file
  below it creates the directories on the way. Those made while the build runs are in the
  overlay's journal as streaming's own, and pulled files the build has removed since go before
  the copy-back, which then removes or replaces the directories as the build did.
- Plain mode and the mode share the manifest and the upper directory, so switching modes needs
  nothing here.

### P9. Statistics

- `--stats` gets a line `pulled: N sent (M MB), N unchanged, N kept by hash, N removed, N left
  (changed locally)`, and `--trace-out` one line per pulled or removed path.

### P10. Host paths baked into pulled files

- A pulled file can hold absolute paths of the build host: SwiftPM's resource bundle accessor
  falls back to the bundle's build path, executables have rpaths and debug info with the mount
  path, symlinks may point at it. `pull_files` copies bytes and never rewrites them, so such
  files fail or misbehave on the client where the build ran elsewhere.
- With `same_path` the build's mount path is the client's path, so these paths resolve on the
  client: an `.xctest` cross-built on a Linux build host finds its resources through
  `Bundle.module` (task 6.1). With `same_path: off` it does not; `docs/usage.md` says so. This
  change depends on it for nothing else: the manifest and patterns are relative to the tree
  root, so they hold at either mount path.

### P11. Hand-over to tool-integration

- Presets' `returns` (T3: Cargo, CMake, Maven, ...) become `pull_files` from the tree root and
  take effect with this change; tool-integration's design and tasks name `pull_files` now. Its
  kernel and FreeBSD presets install into the tree instead (P1). T3's SwiftPM row can take the executables, test bundles and
  resource bundles at their own paths. That change decides its presets' patterns.

### As implemented

- P4: streamed with overlay-mode's watcher (`stream.rs`, its V13). A hard link made to a finished
  file raises `IN_CREATE` only (Cargo's executables in `target/debug/`): a new name of a file with
  more than one is pulled too. What was streamed is in `pull/streamed`, in the manifest's format
  and written before a file goes, until the end scan has written the manifest: an interrupted
  build's pulls are removed like any others. A file whose ctime moved since is pulled again. A
  file the client already has, a symlink and every removal are the end scan's.
- A build may replace a directory with a symlink (2027-01-01: until then a file in it closed less
  than 100 ms before was read through the symlink, and the stray copy stayed). Results on the host
  are opened one directory at a time without following symlinks (`hostfile.rs`), while the build
  runs and at the end, so a file behind a symlink is gone from its old path: its local copy is
  removed like any other, and the symlink goes after that. A directory that
  takes a pulled symlink's or file's place goes after that one's removal. An output directory that
  is a symlink itself is reported and not pulled, and what came back from it before stays. On the client, the applier and the agent's view of the tree
  already refuse a path with a symlink in it.
- P4 on FreeBSD (2027-01-01): `inotify(2)` with Linux's interface, in 15.0 and later (looked up at
  run time; without it, the end scan only). The output directories are `nullfs` mounts of the
  watched ones. [v] 2027-01-01, the FreeBSD build host (15.2), a watcher on the lower directory
  and a build's operations through the mount:
  - Close after write, rename into place, a hard link and a new directory are all reported, but
    the close of the first file made in a directory is not where `nullfs` had shown the directory
    before the watch. Cause, from the 15.2 source: a close is reported to the directories whose
    name cache holds the file; `vn_open` has a new file cached only where the directory's vnode
    has the watched flag, and `nullfs` copies that flag up with its next operation on the
    directory. So the agent looks at each directory through the mount after it watches it and
    before it lists it: then every close is reported. It does so on a thread of its own, for at
    most 1 s: the agent itself serves the path to the mount.
  - A file made in a directory before the agent watches it (a 50 ms tick at most) is the end's,
    unless it is closed or moved again: FreeBSD does not tell cheaply whether it is still open
    (overlay-mode, Streaming).
  - A rename raises its events twice, and a write to a file with other names an event for each
    name; both are harmless.
  - A full queue (`vfs.inotify.max_queued_events`, 16384) gives `IN_Q_OVERFLOW`; no instance left
    (256 a user) is EMFILE, no watch left (a third of `kern.maxvnodes` a user) ENOSPC, by the
    source: as on Linux, everything goes at the end.
- P4 on macOS build hosts: the agent's file system serves the output directories in both modes, so
  it tells the watcher itself (`feed.rs`; overlay-mode V13).
- P5: a file is skipped when the client's file, looked up through the agent's file system, has
  the host file's size, mtime and permission bits; the pull sets the mtime, and the client
  applies it. No host key or content id: nothing is hashed. The manifest (size, mode, mtime and
  symlink target per path, as sent) serves removals only, and is written at the end of the scan.
  A client file system with coarser mtimes than nanoseconds (FAT, HFS+) gets every file again
  at each build.
- P6: the content goes in through the file system's writes, which stage it: that is the
  snapshot, without reflink. No capability bit: an agent without pulls refuses a `.acola` with
  `pull_files` (an unknown key) before the build. RUN takes `outputs` (tag 4, overlay-mode's)
  and `pull_files` (tag 6).
- P7: a local copy is acola's when it has the manifest's size, mtime and permission bits.
- P9: the line has `failed` and no `kept by hash`; `--trace-out` has no pull lines yet.
- Presets' patterns stay relative to their own output directories, so they follow an overridden
  `output_dirs`; the tree's are from the tree root.
- P8 (2026-12-18): output directories are read from `~/.acola/work/<tree id>/upper/`, where
  overlay-mode V12 keeps them in both modes. The pull and the copy-back share one client over
  the file system (overlay-mode's `replay.rs`), but not one walk: the pull scans after the
  copy-back. Files kept by file globs come back only when the overlay is mounted, by a second
  scan of the upper layer from its root that skips output directories; the entries that apply
  there are those that apply in every output directory. In plain mode their manifest entries
  stay as they are, so a switch sends nothing again. overlay-mode V6's check (its task 3.5)
  takes a local copy with the manifest's size and mtime as no change.

## Risks / Trade-offs

- [Lookups of the client's version cost round trips over a WAN link] → D11's cache answers
  most; the rest go in one batch at the end scan. Task 5.2 counts them.
- [A broad pattern such as `target/**` pulls a whole output directory] → `--stats` shows the
  bytes; the same as leaving the directory out of `output_dirs`.
- [inotify watch limits on a large output directory] → only directories a pattern can reach are
  watched; overflow falls back to the end scan, with the same results.
- [The staging copy doubles disk writes for pulled bytes] → only pulled files, at disk speed;
  reflink removes it where the file system has it.
- [A stale local copy left after the host state expired] → acola no longer knows it put it
  there, so it stays; a rebuild pulls the current file over it.
- [Root-relative presets need `**/target/...` for per-module directories] → `**` reaches every
  module; the walk's pruning still skips subtrees outside output directories.

## Verification

- Unit tests with fakes (filesystem, clock, watcher, link): pattern matching with directory
  patterns and kinds, the walk's pruning, the manifest's skip rules, replay as results, the
  removal rules, the overlay-mode exclusions; the smoke suite with a Cargo tree and a make tree;
  a SwiftPM check from a Mac client.
