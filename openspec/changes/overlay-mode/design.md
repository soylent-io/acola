# Design: overlayfs mode for Linux build hosts

## Context

- Today (native-protocol D13, D23, D25): the build's writes go through acola's FUSE file system
  into `~/.acola/work/<tree id>/staging/<session>/` and come back to the client 100 ms after
  their last close; `output_dirs` are bind mounts in the build's namespace from
  `~/.acola/work/<tree id>/output/` whose files come back only where `pull_files` names them
  (change pull-files). A staged
  file of a killed session goes with the next session, unsent.
- overlayfs can be mounted without privileges in a user namespace since Linux 5.11 with
  `userxattr`: its xattrs are `user.overlay.*` on the upper layer [v] 2026-12-15, a Linux build host with kernel 7.0, probes inside an acola build: over acola's FUSE
  mount the options in effect are `redirect_dir=nofollow,uuid=on,xino=off,userxattr`; the upper
  root gets `user.overlay.uuid` and `user.overlay.impure`, files get no `origin`.
- With `userxattr` the kernel turns `redirect_dir` to `nofollow` and `metacopy` off [v] 2026-12-15, a Linux build host with kernel 7.0, probes inside an acola build: renaming a directory that exists in the lower layer then fails with EXDEV, and any
  copy-up, a `chmod` or `touch` too, copies the whole file.
- `index` needs file handles of the lower layer, which acola's FUSE file system does not give
  ([v] as above: `index` is off); without it a copy-up breaks hard links of the lower layer: the build's write to
  one name does not reach the other ([v] as above).
- Unprivileged overlayfs creates whiteouts (character device 0/0) itself; the kernel allows
  that device without `CAP_MKNOD` since 5.8 [v] 2026-12-15, a Linux build host with kernel 7.0, probes inside an acola build: a whiteout has 2 links, the second a shared
  whiteout in the work directory; a removed lower directory with new entries gets
  `user.overlay.opaque=y`. Renaming a lower directory fails with EXDEV.
- A FUSE file system is accepted as a lower layer, and overlayfs calls its `d_revalidate` for
  entries not copied up [v] 2026-12-15 (V9): FUSE as the lower layer works; a file the build had
  not read reaches the agent and shows a local edit. Whether `d_revalidate` drops a cached entry
  is still open, since nothing invalidates one yet. The kernel documentation calls changes to a layer while
  mounted undefined, "though it will not result in a crash or deadlock".
- The upper and work directories must be on one file system that has `user.*` xattrs and
  `RENAME_WHITEOUT` (ext4, XFS, btrfs; tmpfs from 6.6) [v] 2026-12-15, a Linux build host with
  kernel 7.0, mounts over acola's FUSE mount inside a build: ext4, a tmpfs mounted in the user
  namespace and the host's `/dev/shm` tmpfs all work, with copy-up and whiteouts; XFS and btrfs
  need root to mount there, so they were not tried.
- After SIGKILL of everything mid-write, the overlay mounts again over the same upper and work
  directories, with and without emptying the work directory first; the upper layer keeps what
  was written [v] as above. overlayfs leaves `work/work` with mode 000, which a plain `rm -r`
  cannot remove; acola's removals restore the mode first.
- A process killed or a connection lost leaves the upper layer's files as written (the page
  cache stays); a power loss can leave files the build wrote 0 bytes long or torn, and the
  workdir with leftovers.
- `/proc/sys/kernel/random/boot_id` changes at every boot.

## Goals / Non-Goals

- Goals: in-tree builds keep objects on the host; writes at disk speed; after any interrupt or
  power loss on either side, the next build starts from a known state, no torn file replaces a
  good local file, and no local edit stays hidden behind the host's copy of a file that comes
  back.
- Non-goals: the mode on FreeBSD or macOS hosts (no overlayfs; changes freebsd-overlay and
  macos-overlay bring it there); privileged
  overlay features (`redirect_dir`, `metacopy`, `index`); two builds of one tree at once in the
  mode.

## Decisions

### V1. Turning the mode on, and the mount stack

- `overlay = true` in `.acola` turns the mode on; it is a project setting, read by the agent
  through the mount as `output_dirs` is today. (Superseded 2026-12-19, task 6.2: on a Linux
  build host the mode is on unless `.acola` sets `overlay = false`; on FreeBSD and macOS build
  hosts it stays opt-in. The client asks for it unless `.acola` turns it off and says whether
  `.acola` set it (RUN `overlay_explicit`); the agent takes a request by default only where its
  platform runs the mode by default. A host that refuses a mode taken by default says nothing,
  and the agent sends PLAIN so the client syncs none of the build's results. D23's measurement found the mode no
  slower and, on an in-tree build, sending 59 % fewer bytes back. Accepted with the default, for
  trees D23 did not measure: results come back at the build's end, a renamed directory of the
  tree fails with `EXDEV`, and builds of one tree in the mode take turns (V8); `overlay = false`
  is the remedy. A kernel that refused the mode is recorded in
  `~/.acola/overlay-refused` with its release, so later default builds skip the attempt and its
  exclusive lock for a day, or until the kernel changes; a mount that works removes it. The
  client syncs results only from an agent that offers the `OVERLAY` capability: an older agent
  runs every build plain and sends no PLAIN.)
- In the build's namespace the agent mounts acola's FUSE file system read-only at
  `~/.acola/work/<tree id>/lower` and the overlay at the mount path `src` (D24), with
  `lowerdir=lower`, `upperdir=upper`, `workdir=ovl-work` (both under the tree's directory) and
  `userxattr`. The mount path stays the same, so absolute paths in outputs stay valid.
- The overlay never writes the lower layer, so the FUSE mount is read-only: staging, journaling
  of writes and fuse-no-open's append invalidations are unused in the mode.
- No probe of the kernel version: the agent tries the mount. Any failure (an older kernel, an
  upper file system without `user.*` xattrs, a lower layer refused) falls back to staging for
  the session with one line on stderr and `overlay: off, refused by the host` in `--stats`. The fallback
  never fails a build that staging can run.
- Before mounting, with the tree's lock held (V8), the agent empties `ovl-work`: it may hold
  leftovers of a power loss, and nothing in it is needed.

### V2. Host outputs by pattern

Superseded in its keys by change pull-list (2026-12-19): `outputs` and `output_dirs` are `!`
entries of `pull_files`; what stays on the host and what comes back are as below.

- `outputs` lists what stays on the host: directories (as `output_dirs` today, with its
  forms: paths, globs in the last component, `{ marker, dir }`) and file globs with `**`
  (`"**/*.o"`, `"**/.deps"`, matched against the path from the tree root). `output_dirs` stays
  an alias; both may be given, and their entries add up. Presets fill it as they fill
  `output_dirs` (tool-integration T3).
- In the overlay mode nothing is bind-mounted: matching entries are written to the upper layer
  by the kernel and stay there. A directory entry's upper directory is made opaque when the
  agent first creates it (before the mount), so local content under it stays hidden from the
  build, as the bind mount hides it today. A file glob hides nothing: a local file that matches
  is read from the client until the build writes it.
- In plain mode (FUSE and staging) directory entries are bind mounts of their upper directories
  (V12); file globs have no effect there, with a warning naming them: their files come back as
  other results do.
- `pull_files` (change pull-files P8) names files of host outputs that also come back: each
  stays in the upper layer and is never pending copy-back. Its scan reads directory host
  outputs in `upper/` in both modes, and files kept by file globs when the overlay is mounted;
  V6's check takes a pulled local copy as no change (pull-files P8).
- A whiteout matching a file glob is not a host output: it always comes back as a deletion,
  so no whiteout stays in the upper layer after a clean end or a reconcile.

### V3. Copy-back

- What comes back: every upper entry that matches no host output pattern (files `pull_files` names
  come back after it, through the same replay, V13): regular files and symlinks with their mode
  and the build's mtime, new directories, whiteouts as deletions, opaque directories as the
  deletion of every lower entry beneath them that the upper directory does not hold. Directory
  times do not come back, as in staging mode. A file renamed by the build comes back as a new file
  and a deletion: overlayfs keeps no rename. Files of the upper layer sharing an inode come back
  as hard links.
- The agent reads the upper layer directly, never through the overlay, and never writes it while
  the overlay is mounted.
- Streaming: the agent watches every upper directory outside directory host outputs with
  inotify (`IN_CLOSE_WRITE`, `IN_MOVED_TO`, `IN_CREATE`, `IN_DELETE`, `IN_ATTRIB` for the opaque
  xattr), adding a watch to each new directory and listing it after adding the watch. A file is
  sent 100 ms after its last close or move, as D13 sends; a change during the read (size or
  mtime moved, or an event) sends it again. The client applies during the build, as today.
  - [v] 2026-12-15, a Linux build host with kernel 7.0, an inotify log on the upper layer inside
    an overlay build: a new file gives `CREATE`, `OPEN`, `MODIFY`, and `CLOSE_WRITE` at the
    build's close. A copy-up gives `CREATE` once overlayfs has read the whole file through FUSE
    (300 ms for a cold file), with no close of its own; the data comes with the build's later
    `CLOSE_WRITE`, and a `chmod` or `touch` copy-up has none, so such a file is sent at the end.
    Renaming a lower file gives a copy-up `CREATE` under the old name, then `MOVED_FROM` and
    `MOVED_TO`. A directory copied up for a whiteout or a new entry arrives as `MOVED_TO|ISDIR`
    from the work directory, not `CREATE`, with the whiteout already inside and no event for it;
    an opaque directory arrives as a burst of `MOVED_FROM`/`MOVED_TO` on its name. Entries made
    in a new directory before its watch is added raise no event (seen: a file's `CREATE`). So
    watches follow `CREATE|ISDIR` and `MOVED_TO|ISDIR`, and each new watch lists its directory.
- At the build's end the agent unmounts the overlay, scans the upper layer, which is the truth,
  and sends what the stream missed or sent stale. Without inotify (a watch limit, a queue
  overflow) everything goes at the end.
- Removal: an entry leaves the upper layer only once the client confirmed it (V5) and the
  overlay is unmounted: whiteouts and copied-back files are removed, the opaque xattr is taken
  off directories that stay (they hold host outputs), and upper directories left with neither
  host outputs nor a reason to stay go, deepest first. Then the lower layer, now the local
  tree with the results, is what the next build sees.
- D25's kept outputs still apply to files that came back.

### V4. Base versions

- The base of an upper entry is what the client had at that path when the build changed it:
  the version (file id, birth time, mtime, size, D3) the agent last served for the path in the
  session, with the content's hash where the agent holds it, or "absent" for a path the agent
  answered ENOENT for or never served under a listed parent.
- The agent learns of a copy-up, a new file, a whiteout or an opaque directory from the watch
  and appends `(path, base)` to the tree's journal `~/.acola/work/<tree id>/overlay/journal`;
  without the watch it writes the bases at the end from its node table. Records are batched
  and fsynced before the agent sends the entry's content or deletion. The journal, not xattrs
  on upper files, because the upper layer is not written while mounted and one fsync covers a
  batch.
- After a confirmed apply, the entry's base becomes what the client reported (APPLIED carries
  the local version after the apply, as D25 does): a file rewritten after it came back is
  compared with what the client has now. An interrupt can lose the confirmation or the
  copy-back itself, so until then the version sent counts as unchanged beside the base (V13).
- An upper entry without a record (the agent died before writing it, or a pattern removed from
  `outputs` releases files that were kept) has an unknown base.

### V5. Phases

Each pending entry is in one phase, recorded in the journal:

| Phase | Reached when | The step to repeat after an interrupt |
|---|---|---|
| based | base record fsynced | send |
| sent | content or deletion queued to the client | reconcile (V6) |
| applied | the client's confirmation fsynced in the journal | remove from upper |
| removed | removed from upper, the directory fsynced | none; the record is dropped at compaction |

- The client applies by temporary file (D13's `.acola-<content id>-<random>.tmp`), `fsync`,
  atomic rename, `fsync` of the directory, and only then confirms. On macOS `fsync` does not
  reach the disk: a file gets `F_BARRIERFSYNC` before its rename, and the client issues one
  `F_FULLFSYNC` before each batch of confirmations. On an older Intel Mac client (APFS, internal
  SSD) 10,000 results of 200 bytes in 100 directories apply in 19.6–20.1 s with the syncs
  against 4.0–7.4 s without, about 1.5 ms more per result [v] 2026-12-18, two runs of each with
  acola-local's ignored test `apply_cost` on the development Mac (task 4.1).
- Before it creates a temporary file, the client records its path in
  `<data directory>/pending-<tree id>` (fsynced); at the start of every session of the tree it
  removes the temporary files listed there, then clears the list. This closes D13's open point
  of temporary files left by a killed acola for the mode, and for a plain build's copy-back at
  its start (results up to PLAIN); a plain build's own results are not recorded.
- Every step is repeatable: sending an applied file again meets "client equals upper" (V6);
  removing a removed entry finds nothing.

### V6. Reconcile at the next build's start

- At the start of a session in the mode, with the tree's lock held and before the mount, the
  agent reads the journal and scans the upper layer for entries outside host outputs. If any
  are pending, it sends their paths with their bases and the upper content's hash; the client
  answers per entry from its tree:

| Client's file at the path | Verdict |
|---|---|
| equals the base | copy back (V3), then remove |
| equals the upper entry (content and mode, or both absent) | remove |
| neither (changed locally since the base) | keep the local file; the upper file goes beside it as D13's `<name>.acola-build-<content id>`; remove; report a conflict |
| unknown base, client absent | copy back, then remove |
| unknown base, client present and differs | as "neither" |

- Deletions follow the same table: a whiteout over a file that equals its base removes it; one
  over a changed file keeps it and reports. Setting the build's file aside, as D13 does for a
  file edited during the build, means an interrupt never loses the build's output without the
  user seeing it.
- A partial file from an interrupted build comes back as it is, as a killed local build leaves
  it.
- Then host outputs are checked: a kept file whose path the client reports changed since the
  last session (D11's delta, or a version check where the delta cannot tell) is dropped from
  the upper layer, so a local file that matches a glob is not hidden by an older host copy. A
  kept entry whose parent directory is gone from the client goes too.
- The verdicts and conflicts appear on stderr and in `--stats` (`reconciled`, `conflicts`).

### V7. Blackouts

- Session marker, written in both modes (V12): before the mount the agent writes
  `~/.acola/work/<tree id>/overlay/session`
  holding the boot id and the start time, fsyncs it and its directory. At a clean end, after the
  last removal, it calls `syncfs` on the upper file system, so host outputs are on disk, then
  removes the marker and fsyncs the directory.
- At the next start, a marker with the current boot id means an interrupt (Ctrl-C, client gone,
  agent killed): reconcile as V6. A marker with another boot id means the host lost power during
  that session: its entries in phase based or sent, and upper entries without a record, are
  dropped without being sent and listed on stderr. Their files may be 0 bytes or torn, and must
  not replace good local files such as a lockfile. Entries in phase applied are only removed.
  As implemented, the journal goes with the loss, so every upper entry is dropped; one whose
  local file has its size and mtime came back before the loss and is counted as already here,
  not listed (2026-12-18, after 5.3 listed applied results as dropped). A clean restart after an
  interrupt looks the same as a power loss, so the message says "restarted" (2026-12-28).
- Host outputs stay after a power loss, with a warning that files written in the lost session
  may be torn; if that build then fails, acola offers a one-shot cleanup of the tree's host
  outputs (V10). Files from earlier sessions were synced at their clean end.
- The journal and the marker are written by temporary file or append, then fsynced, before the
  agent acts on them, so after a reboot every entry is in a known phase. A torn last journal
  record (checked by its length and checksum) is dropped as never written.
- Client power loss is a disconnect for the host: the session ends as for Ctrl-C, and the next
  build reconciles. The client's files are whole or absent (V5). Both down: each side recovers
  as above, the host by the boot id, the client by its temp-file list.

### V8. One build per tree

- A session in the mode takes `~/.acola/work/<tree id>/overlay/lock` exclusively (`flock`)
  from before the reconcile until its last removal, besides D24's shared tree lock. A second
  session of the tree waits for it, saying which session holds it. A plain-mode session takes
  the same lock shared, as it bind-mounts the upper directory: plain sessions still run side by
  side (D23), never beside an overlay session, which would change its upper layer while mounted. Expiry and `--forget` take
  the tree lock as today, which the session holds.

### V9. Local edits while mounted

- One invalidation goes out while the overlay is mounted: of a file whose content came at another
  version than its attributes (native-protocol D10), as its view has changed already. It drops
  attributes and pages, no name. [v] 2026-12-27, a Linux build host: the file then shows its new
  size and content.
- No other FUSE invalidation of the lower layer goes out while the overlay is mounted: nothing
  makes one today, and those to come (D11's INVAL, persistent mode's watcher) are to be held:
  the kernel's cached entries, attributes and pages stay as the build first saw them, so the
  overlay's view does not change under it. A lookup or read the kernel had not cached reaches the
  agent and gets the client's current version.
- So an edit during the build is seen by the build where the kernel had not cached the file,
  and not where it had; remote-tree-view's "Local edits during a build" does not hold in the
  mode. After the build the invalidations are dropped with the mount. A file the build changed
  and the user edited meanwhile is a conflict at copy-back (V6's third row, D13's check).
- Holding invalidations rather than sending them avoids overlayfs's undefined case. Task 1.2
  checks what sending them would do; if overlayfs only revalidates entries not copied up, as
  expected, sending could become the default later.
  - [v] 2026-12-15, a Linux build host with kernel 7.0, local edits 5 s into an overlay build:
    a file the build had read stays as it read it; one it had not read shows the edit; one it
    copied up keeps its upper version; a new local file stays invisible, since its directory
    was listed. The same with an agent that sends invalidations: nothing differs, because
    nothing sends them for local edits yet (D11's INVAL is not implemented; the only
    invalidation, fuse-no-open's append one, needs a write through FUSE, which the mode never
    makes). Decision: hold them, as above; revisit when INVAL exists. A file the build copied
    up and the user edited is set aside by the client's D13 check as
    `<name>.acola-build-<n>` (exit 70); a kept file does not hold back BYE, so the agent does not
    set it aside again at the next start.

### V10. Cleanup offer

- After a host power loss, when the next build fails, acola prints the command that drops the
  tree's host outputs on that host (`acola --drop-outputs [HOST]`), which removes them under
  the tree's lock at the next session's start; it runs only when the user runs it.

### V11. Protocol

- (Superseded by V13.) New: `PENDING` (agent → client: path, base, upper hash, kind) and
  `VERDICTS` (client → agent), before the build starts; APPLIED gains a flag saying its files were fsynced and
  renamed (V5). Negotiated (native-protocol D5): with a peer that lacks them the mode is off,
  with a notice. Whether an older agent rejects `.acola` with the new keys or ignores them [?]
  task 2.2; either way it must not build with file globs taken as directories.

### V12. One host state for both modes

- One layout: host outputs live at their tree paths in `~/.acola/work/<tree id>/upper/` in both
  modes. Plain mode bind-mounts each directory entry (`upper/target`) onto the mount as it
  bind-mounts `output/` entries today; the overlay mode uses the same directory as `upperdir`.
  No conversion and no copying at a switch, and no upgrade of an earlier `output/`.
- Between builds the state is the same in both modes: after a reconcile (V6) the upper
  directory holds only host outputs, with nothing pending; after a plain-mode build staging is
  empty, and a killed plain session's staging goes at the next start, as D13 does now.
- Order at every build's start, whatever the mode: take the tree lock and the overlay lock
  (V8); handle the session marker (V7: a power loss drops the lost session's pending results);
  remove a killed session's staging; reconcile (V6), which needs no mount; then pick the mode
  from `.acola` and the host (V1) and mount. A switch happens only there, so the blackout rules
  hold across it: a marker with another boot id is handled before either mode mounts.
- Plain-mode sessions write the marker too: after a power loss nothing of theirs is pending
  (staging is dropped unsent, as now), but host outputs they wrote may be torn, and the same
  warning and cleanup offer (V10) apply.
- Overlay leftovers: plain mode ignores them, with no cleaning at a switch. After a reconcile no
  whiteout is left (V2, V3), and opaque directories left are only directory host outputs and
  their parents; what remains is `user.overlay.*` xattrs (`opaque` on directory host outputs,
  and whatever copy-up sets, such as `origin` or `impure` [?] task 1.1). Plain mode bind-mounts
  directory host outputs, where the build sees those xattrs only through `getxattr`, and never
  reads the other upper directories. Cleaning them would mean walking the whole upper
  directory at each switch, and the overlay mode would set them again. A whiteout is expected to
  be a character device 0/0 created by overlayfs itself [?] task 1.1; should one show up inside
  a directory host output in plain mode, the build would see a device file, so the agent
  removes any whiteout it meets when it creates the bind mounts' targets, and task 1.1 checks
  that none is left.
- File globs on a switch to plain mode stay dormant in the upper directory until a switch back,
  rather than being dropped. In plain mode the build does not see them and rebuilds those
  objects into the local tree, where they come back as results (the bytes over the link that
  plain mode costs anyway). At the switch back, V6's check drops every dormant file whose path
  changed locally since the last overlay session (by D11's delta from that session's token),
  so the plain builds' local objects win, and keeps the rest: a switch back with no local
  objects rebuilt costs nothing, where dropping would rebuild every object of the tree (a whole
  Linux `defconfig` build). Where the delta cannot tell, dormant glob files are dropped at the
  switch back, at that full rebuild's cost.

### V13. As implemented (2026-12-15)

Where the first implementation differs from V1–V12; the decisions above stand otherwise.
- The overlay is mounted on `src` itself, over acola's FUSE mount (`lowerdir=src`), which stays
  read-write; no separate `lower` mount. A home path with a comma or colon breaks the options:
  the mode is then off with the kernel's reason.
- No `PENDING`/`VERDICTS` messages (V11): the agent compares the client's current attributes,
  from lookups through its own file system, with the journal's bases and decides V6's verdicts
  itself. Copy-back replays the upper layer's entries into that file system's write path, so
  D13's journal and uploads carry them as any build's writes. RUN gains `overlay`, `outputs`
  and `output_globs`; an older agent refuses the new `.acola` keys, so no build takes globs as
  directories.
- A client sends `overlay` only when `.acola` loads and plans: without it (an older client, or
  an invalid `.acola`) the agent settles nothing and the host outputs stay, instead of coming
  back or being dropped as results.
- Confirmation (V5) is the client's BYE, which it sends after `finish()`: with `overlay = true`
  each result is `fdatasync`ed (`F_BARRIERFSYNC` on macOS) before its rename and the volume
  synced once (`syncfs`, `F_FULLFSYNC`). The temp-file list is `<data dir>/pending-<tree id>`,
  one directory per line.
- Streaming (V3, task 3.3; 2027-01-01), on Linux build hosts, and on FreeBSD ones as below (`stream.rs`, shared with pull-files
  P4):
  - Only whole files with one name are streamed. Left to the end: deletions, symlinks, hard links,
    a file whose client version the kernel has read (overlayfs holds it below the upper file: new
    content there would reach its readers), one the client changed, one without a known base, and
    anything below a directory the client has as something else.
  - The watch is `IN_CLOSE_WRITE`, `IN_MOVED_TO` and `IN_CREATE`, without `IN_DELETE` and
    `IN_ATTRIB`: the scan at the end finds deletions and opaque directories.
  - A file is copied to staging first and sent only if its inode, mode, size, mtime and ctime are
    the same before and after the copy, so a torn file never goes out. The ctime at that moment is
    in the journal: a file whose ctime moved since is sent again at the end, whatever its size and
    mtime say.
  - A file there when its directory is first listed may still be open. On Linux a read lease tells
    (`F_SETLEASE`, refused while the file is open for writing): one that is waits for its close.
    FreeBSD has nothing as cheap, so there such a file waits for a later close or move, or the end:
    any file there within 50 ms of its directory's making, or of the build's first write to a
    directory of the client's, which makes it in the upper layer.
  - What streaming adds to the lower layer is hidden from the kernel (`Node::veiled`): a new file
    the build removes leaves no whiteout, and would show through from below.
  - Such a file, and a directory made for it, goes on the client at the end, or at the next start
    after an interrupt, where the client still has what was streamed. The journal marks these
    records; an older agent reads the base and the version sent, and skips the mark.
  - A file goes again only after the client answered for its last version. One the client did not
    take is left to the end, where a later version goes beside the local file.
  - A lost event or a watch limit ends streaming for the session: the scan at the end sends
    everything that changed, and sends again what was streamed.
  - A client that loses power after three versions of a file within a few seconds may have one the
    journal no longer names: the file is then reported as changed, and both are kept.
- Streaming on FreeBSD build hosts (2027-01-01): the same watcher on `unionfs`'s upper directory
  (pull-files P4 for the kernel's interface).
  - [v] 2027-01-01, the FreeBSD build host (15.2, `unionfs` with the
    [`rmdir`](https://github.com/freebsd/freebsd-src/pull/2697) and
    [rename](https://github.com/freebsd/freebsd-src/pull/2696) fixes, which no release has yet),
    writes through the union, watches on the upper directory: a rename into place, a hard link, a
    new directory and the `CREATE` of a new file or a copy-up are reported. The close of a new
    file is not, nor are later writes to it, until something looks the file up in the upper
    directory itself; from then on every close is. Cause, from the 15.2 source: as with `nullfs`
    a close reaches the directories whose name cache holds the file, and `unionfs_create` passes
    `VOP_CREATE` on without the flag that puts the new file there.
  - So files moved into place are streamed, and files written again or held open past the
    watcher's next look (50 ms), as the look at a `CREATE` is such a lookup. A new file closed
    before it goes at the end. A missed close is never a wrong result: the end compares ctimes.
  - A directory that holds a whiteout cannot be watched: from the 15.2 source,
    `vn_inotify_add_watch` looks up every entry and gives up with ENOENT at one it does not find.
    So where the build removed something within 50 ms of its first write to a directory, what it
    puts there later goes at the end. [v] on the same host. An entry removed during that walk
    fails it too, in any mode: the agent tries again.
  - Not done: sending a file some time after its `CREATE` without a close (it can go half
    written). Alternatives with a cost: one line in `unionfs_create` (and its module on each
    host) that sets `MAKEENTRY` where the upper directory is watched, after which this code
    streams every close; or a watch on the union's directories too, which sets the flag from
    above but holds `unionfs` vnodes in a way nobody has tested.
  - What the union holds below an upper file: `unionfs` looks a name up in both layers and keeps
    the lower vnode, as overlayfs does, so files the kernel has read stay left to the end, and
    what streaming adds stays hidden from the kernel. A rename of a file only the upper layer has
    leaves no whiteout, so a file that showed through would come back in the build under its old
    name.
  - `unionfs` leaves a whiteout for every removal, also of what only the upper layer had. Before
    the copy-back or a reconcile, those over what streaming made where the client had nothing are
    taken out (`Host::drop_made_whiteouts`): what was streamed then goes as on Linux, and
    freebsd-overlay G5's guard, which would keep a directory for want of a listing, does not
    apply to one streaming made.
  - Below a directory G5 keeps (renamed by `unionfs` without its entries, then made again),
    streaming adds new files but replaces none of the client's.
- Streaming on macOS build hosts (2027-01-01): the agent's own file system tells the watcher
  (`feed.rs`), without FSEvents or kqueue. No build write goes past it: the union serves the
  tree with its host outputs in the mode, `OutDirs` the output directories in plain mode.
  - An event is the RELEASE of a handle open for writing, a rename, or a hard link, each at the
    path the file has by then. macFUSE keeps one handle per file and way of opening, so RELEASE
    comes after the last close, and after the unmapping of a file still mapped then. One that
    comes after the build's end is missed without harm: the end compares ctimes, as for lost
    events.
  - A file moved or linked while it is open for writing waits for its close: the agent counts the
    handles open for writing by device and inode, so under any name, and looks again every 100 ms. It looks once more when the file's stamp is
    taken, and sends only what has not changed since its pages were written: what is written from
    then on changes the stamp.
    - macOS may send the RELEASE of a file changed through a mapping seconds late: such a file then
      waits for it, at most until the end. Seen 2027-01-02 on a macOS build host: a handle still
      open 4 s after the unmapping, in 2 of 16 builds.
  - Pages changed through a mapping after the last close stay in the kernel past RELEASE, until
    something opens the file or the unmount [v] 2027-01-01, a macOS build host, requests traced: a
    file closed, then written through its mapping and unmapped, was all zeros in the upper layer.
    So before a file goes the agent opens it in the mount and calls `msync`, which writes them (a
    write-back raises its own event). 0.4 to 0.6 ms a file, on a thread of its own, as a mount that
    hangs would hold the session's end; without an answer before that, streaming leaves the files
    to the end. The kernel keeps pages for each name of a file, so a hard link (a pulled
    `target/debug/app` of `deps/app-…`) goes once all its names were opened; one with a name that
    was not linked in this build, was moved or removed since or is not ASCII, or with more than 8,
    goes at the end.
  - Nothing is listed but a directory that moved, as every file closed since the build started has
    its event. 65,536 events wait at most; beyond that they are lost, as an overflow.
  - The kernel holds no page of the lower layer under the upper file, but the union copies a file
    up by reading it whole, also for `O_TRUNC` (change union-metacopy). That copy does not count
    as the build reading the client's version (`Fs::read_copy`); opening it for reading does, from
    the open on, as a handle on the lower file stays there after the copy-up. So a file the build
    only rewrites is streamed, as on Linux. A copy-up replaces nothing the build put at the name
    meanwhile: it may have read what was streamed of that.
  - A whiteout is an empty file here: pulls skip it, streamed or at the end.
  - Nanosecond ctimes on APFS: a rewrite always moves the ctime, also one that sets the mtime back.
  - [v] 2027-01-01, a macOS build host, both modes: new, moved, linked and rewritten files and a
    linked executable were local 0.3 to 1.3 s after the start of a build of 5 s, a rewrite of the
    same size and mtime and one just before the exit came back too, a file the build had read came
    at the end; after Ctrl-C the next start removed a streamed temporary file the build had
    removed.
  - [v] 2027-01-02, the same host, the mode on, 1,000 files of 512 bytes made, closed and moved in
    a kept directory, agents without and with streaming alternating, 12 rounds each, medians: 632
    and 618 µs per file made, 466 and 456 µs per move; single rounds 606–671 and 599–700, 436–497
    and 425–489. While the files made are streamed themselves, 6 rounds: 804 µs per file made, 733
    µs per move.
- The copy-back and pulls (change pull-files) share one client over the file system
  (`replay.rs`): a copied-back entry replaces whatever the client has at its path, a pulled file
  does not replace a local directory.
- A signal (one Ctrl-C) stops the copy-back between entries, after the file in progress, and
  the pull between files: the rest waits for the next start's reconcile and the next pull, acola
  says how many, and the session ends as interrupted. Copy-back stages results at most 16 MiB ahead
  of their upload, so the stop leaves only that much to finish; 100 results of 1 MiB stopped
  3 s after the Ctrl-C, and the next build settled the 75 left [v] 2026-12-18, the development
  build host. A signal during the build stops the build and then the copy-back before its
  first entry: the client forwards only one signal, and a second one gives up on the session
  without applying the results (2026-12-18, after 5.4 found one Ctrl-C did not stop copy-back).
- Before a reconcile sends anything, the agent replaces the journal with new records of every
  pending entry: for one it sends or drops, the base is what the client has now, and the
  record also holds the version sent; for a conflict, the earlier bases stay. When the same
  session's build changes such a path again, the copy-back and the next start take either
  version as unchanged, so the build's own output is no conflict whether or not the client applied the
  reconcile, and also when the agent was killed. Any other version is the user's change and
  stays. A symlink sent is known by its target, as its time is the client's own. (2026-12-26:
  until then the base stayed what the session first saw, and a build after an interrupted one
  had its results set aside.)
- A directory the start made or wrote into is known within the session as the start left it, so
  a build can remove it.
- For a directory the build removed, or replaced with a file, the journal also holds the base of
  every entry the session's listings named below it: an edit deep in it does not change its own
  mtime. The next start removes the client's directory only when every entry it now holds has a
  record and is as recorded, whatever the directories' own times; missing ones are no change, as
  the client may have applied part of the removal. Otherwise the whole directory stays, as a
  conflict; so it does without records (a killed agent, one before this). The check reads the
  listings the removal needs anyway, so a removal takes no more round trips. (2026-12-27: until then only the
  directory's own mtime was compared, and an edit in it was removed with it.)
- A directory of the build comes back over a file or symlink only when that is a version the
  journal has for the path: a directory that replaces one has a base record too. Else the user
  put it there: it stays, and the whole directory goes beside it as
  `<name>.acola-build-<12 hex>`, as a file does; a name too long for that is cut. It is renamed in the upper layer before the new
  journal is written; its entries need no records, being new under that name. A directory made on
  the host only as the parent of an output directory replaces nothing: a file or symlink in its
  place is reported, and stays. (2026-12-27: until then it was removed without a word.)
- During a live copy-back the client itself keeps what changed since the build saw it (D13): an
  edited file, a directory with new entries, an object of another kind, and a symlink put in
  the place of a file or of another symlink (2026-12-27: until then such a symlink was removed).
- overlayfs marks only the top directory of a new tree opaque. Every upper directory below an
  opaque one hides the client's entries as well, so a live copy-back removes those there too
  (2026-12-27: until then `rm -rf gen; mkdir -p gen/sub` left the old `gen/sub/x` on the client).
  Below a directory that stays because `unionfs` renamed it (freebsd-overlay G5), nothing the
  client has is removed or replaced: the build's version goes beside it.
- Where the build left an upper directory read-only or unreadable, the agent gives it the owner's
  permissions while it lists it or removes an entry, and its mode back after it (2026-12-27:
  until then the confirmation failed, and so did every later start).
- A file copied back over one that has other hard links on the client takes the name by a
  rename: the other names keep their content, as in the upper layer (2026-12-26: until then
  every name got the new content).
- Not covered: a plain build (`overlay = false`) that changes a path its start reconciled, and is
  interrupted before BYE. Its newer result is on the client, and the next start sets the older
  one aside.
- A deletion the client still has as its base is sent; one already gone is dropped. A
  conflicting file goes to the client as `<name>.acola-build-<12 hex>`. A reconcile, unlike a
  live copy-back, keeps local children an opaque directory hid, and takes the opaque mark off:
  the build sees them, and one that makes the directory again removes them (2026-12-26: until
  then the mark stayed, and they stayed on the client).
- Host outputs are checked at a start in the mode that settles, once nothing is pending,
  without D11's delta (a plain build never sees file globs): `overlay/kept` holds the client's version (kind, size, mtime) of each
  kept file it also has. A kept file whose client version differs from the recorded one, or
  has none recorded, goes; a host directory outside outputs that the client lacks goes with
  everything below it. Dormant file globs (V12) are thus dropped at the switch back where a
  plain build rebuilt them locally, and kept where it did not; a later host copy of a dropped file
  stays until the client's changes again. A directory a glob matches is kept as it is, and so
  is a parent of an output directory. Results still pending hold the check off. The count
  goes to stderr and `--stats` (`overlay_kept_dropped`).
- The namespace script removes whiteouts (character devices) from output directories as it
  makes the bind mounts, when the last mount (`overlay/mounted`) was the overlay: at a switch
  to plain mode and for a build refused the mode.
- In the mode a directory host output is not created in the client's tree, as it is in plain
  mode (the smoke suite's "target/ stays remote" holds either way).
- The agent asks for the mode before it knows whether the kernel grants it; the namespace
  script says which mode it mounted on the socket that handed over the FUSE descriptor.
  The client applies durably in every session; a build refused the mode shares the tree's lock from then on, and
  the agent sends the optional PLAIN with the last journal operation of the start: later
  results need no sync (the reconciled ones before it still do). An agent sends PLAIN for
  every plain build, `overlay = false` included, so a copy-back at its start is synced too
  (2026-12-19, after a review found it applied without syncs).
- A plain session joins running plain sessions without waiting, unless a session waits for the
  tree's lock exclusively: every such waiter holds `overlay/turn` meanwhile, and plain sessions
  pass through `turn` shared first, so they queue behind it. A session turns its exclusive
  lock shared only while it can hold `turn` shared, as flock's conversion would let a waiter in;
  with a waiter it stays exclusive, so a waiting plain session keeps waiting until it ends.
- The client sends BYE only when every result was applied: after a failure the agent keeps the
  session's marker and journal, and the next session reconciles.
- The output directories of older agents (`output/`, `scratch/`) are removed at a session's
  start, not moved.
- Every session's end syncs the upper layer's file system before it removes its marker, in
  plain mode too, so that a later power loss is not taken for this session's.

## Risks / Trade-offs

- [Renaming a directory of the lower layer fails with EXDEV] → `mv` copies instead; tools that
  call `rename(2)` on a source directory fail. Builds rarely rename directories they did not
  make; task 1.1 lists what fails, and task 6.2's corpus runs show whether any build does.
- [Every copy-up copies the whole file, a `chmod` too] → files the build changes are outputs or
  generated sources; large lower files appended to are read whole once.
- [Hard links of the lower layer split at copy-up] → the build writing one name of a linked
  source file is rare; reported in docs.
- [The lower layer frozen in the kernel's cache during the build] → V9; staging stays the
  default.
- [Results come back late when inotify cannot keep up] → all at the end, the same results.
- [More fsyncs on the client] → only in the mode; about 1.5 ms per result on an older Intel Mac
  (V5, task 4.1), so a build with many small results pays seconds at the end.
- [Upper layer content at rest] → as staging and output directories today: results until they
  come back, and host outputs; remote-tree-view's rule names the upper layer in the mode.

## Later work

Performance options beyond this change, each a new change if a measurement asks for it:

- `metacopy`: a copy-up of metadata only (`chmod`, `touch`, `chown`), the data staying in the
  lower layer until the build writes it. On macOS, acola's union (fuse-union) can do it itself:
  a no-op git build in the mode is about 40% slower than plain, nearly all of it 275 `setattr`
  copy-ups of whole files (macos-overlay, union-async measurements). On Linux the kernel turns
  it off under `userxattr` (V1 context), so it needs a privileged mount or a kernel that allows
  it unprivileged [?].
- `redirect_dir`: a renamed lower directory recorded as a redirect instead of `EXDEV`, so `mv`
  no longer copies the directory. The same split: acola's union can do it on macOS; Linux turns
  it to `nofollow` under `userxattr`; FreeBSD's `unionfs` with the rename fix
  ([PR 2696](https://github.com/freebsd/freebsd-src/pull/2696),
  [bug 126552](https://bugs.freebsd.org/bugzilla/show_bug.cgi?id=126552); no release has it yet) returns `EXDEV`.

## Verification

- Unit tests with fakes (a filesystem that can drop unsynced writes, a clock, a boot id): the
  reconcile table, the phases, the boot-id check, torn files and torn journal records, the
  client's temp-file list.
- Crash injection: the agent and the client killed at each phase, and a power loss of the host,
  the client and both, simulated by dropping unsynced writes in the fake (task 5.1); kills on a
  Linux build host (task 5.2).
- Host checks only for kernel behaviour (group 1): overlay over FUSE in a user namespace,
  whiteouts, copy-up, `redirect_dir`, inotify on the upper layer, lower changes while mounted.
- Measurement against staging (task 6.2, native-protocol task 9.5).
