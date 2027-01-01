# Design: Host state of deleted source trees goes by itself

## Context

- See proposal.md for the motivation. Tree ids, the client's registry and the host's directories
  are native-protocol D24; results left by an interrupted build are overlay-mode V5–V7.
- [v] The client already remembers its trees: the registry (`trees` in its data directory) maps
  each tree's id to its volume id, file id, last path and last use. Entries leave it only by
  `--forget` (read in `identity.rs`, 2026-12-27).
- [v] On the development client (2026-12-27, a script applying C2 to the real registry): 2570
  entries, 102 with their folder, 2468 deleted, none on another volume, all used within 30 days
  and 89 within the last one. Reading and checking all of them took 63 ms.
- [v] Ids are 128 random bits, so two clients never share one, even at the same path (D24's
  tests).
- [v] `expire` deletes inside the agent, on a thread that starts with the session. A session
  shorter than the deletion leaves the tree half removed, and once `used` is gone its age is read
  from the directory, which was just modified: another 30 days (read in `workdir.rs`, 2026-12-27).

## Goals / Non-Goals

**Goals:**
- Deleted worktrees and scratch folders stop costing disk about a day after their last build.
- No state the client has to keep per host, and none the host has to keep per client.

**Non-Goals:**
- A disk quota or removal by size. Trees whose folder exists stay.
- Cleaning a host nobody builds on: like the expiry, the cleanup needs a session there.
- Pruning the client's registry: an entry is a line, and a moved tree needs it.

## Decisions

### C1. The client decides, from the registry it has

- Each session sends the ids of all the client's deleted trees used within the last 31 days,
  whichever host they were built on. The host removes those it holds and ignores the others. Older
  ones are the expiry's.
- So the client needs no record of which host holds what, trees built before this change are
  covered, and an id names only the client's own tree. The host's `mount-path` plays no part.
- Cost: 16 bytes per tree, 39 KB for the 2468 above, in each session until they are 31 days old.
- Trees in no client's registry (a removed registry, a throwaway client) are the expiry's.
- Rejected: a list of hosts per tree on the client. It misses every tree from before the change,
  and one host has several names (ssh aliases). An id sent to a host without the tree says
  nothing about it.
- Rejected: the host names its trees and the client answers which are gone. It shows each client
  the ids and paths of the others.
- Rejected: matching paths. Two clients can have the same path, and with `same_path = false` the
  record is the host's own path.
- Rejected: a client command such as `acola --prune HOST`. Nobody runs `--forget` today.

### C2. What counts as deleted

- `lstat` of the entry's path fails with ENOENT or ENOTDIR, and the nearest existing directory
  above it has the entry's volume id. Everything else is "not deleted": EACCES, EPERM, EIO,
  ESTALE, a volume id that cannot be read, or anything at the path, also another directory (the
  registry hands the id to the tree there).
- An unmounted disk leaves its mount point's parent, or an empty mount point, which is on another
  volume. The same holds for a network share, and for a registry seen from another machine or a
  container.
- A volume id that changed (a reboot on some Linux file systems, native-protocol task 10.2) means
  no tree on it counts as deleted: the expiry removes them.
- A tree moved within its volume looks deleted until it builds again. It cannot be told apart on
  Linux without privileges (D24), so C3's waits cover it.
- Rejected: finding a moved root by its file id on macOS only. It adds a platform path to save a
  rebuild that C3 already makes rare.

### C3. A day, or 7 days with results not copied back

- The agent removes a reported tree when `used` is more than 1 day old, or more than 7 days when
  the tree has one of these, checked under its exclusive lock, where each is a dead session's:
  - a session marker (`overlay/session-*`), which both modes write and a clean end removes;
  - a log of streamed results (`pull/streamed`), which the end's scan removes;
  - `pull/unsent`, for results no marker covers: written before a commit's build starts and when a
    pull is cut short or fails in part, removed once all came back.
- `used` is set when a session opens the tree and again when it ends, as a session may run for days.
- The day covers a tree moved or replaced between two builds, and scripts that delete and make a
  worktree again. Both times are the host's clock, so clock skew does not matter.
- Losing output directories costs a rebuild. Losing results not copied back can cost more: part
  of an interrupted build's results may be in the local tree already, and a build tool may take
  the missing ones for made. The next build normally settles them, so they get a week. After it
  they go: with the folder deleted they have nowhere to go, and one interrupted worktree can
  hold tens of gigabytes.
- Rejected: leaving such trees to the 30 days. Interrupting a build and deleting the worktree is
  common.
- Rejected: recording on the client since when a folder is missing. It needs another file (an
  older client refuses a changed registry) for little more than the last use tells.

### C4. The message

- `DELETED_TREES`, client to agent, optional, class C5: a list of 16-byte ids, at most 1024 per
  message, several messages if there are more.
- It goes on lane 0: the client sends only file contents on the extra lanes, as the agent takes
  nothing else there.
- Sent only when the agent's HELLO lists its code in `decodes`, as for every optional message. No
  capability bit and no reply. An older client never sends it; an older agent never gets it.
- A client thread started after RUN reads the registry and checks the paths; the session sends
  what it found when it is done. Nothing waits for it: a build that ends first, or a path that
  hangs (a dead network mount), means no report this time.
- Every kind of session sends it, `-R` and `--git` too: a results directory is a tree like others.

### C5. Set aside, then removed

- A removal first renames `work/<id>` to `work/gone-<id>-<random>` under the tree's exclusive lock,
  after the checks and steps of today's removal: no session, the condition still holds,
  the same-path directories released, leftover mounts cleared, no mount among its entries. Then it
  lets the lock go and deletes `gone-*`.
- A session that waited for the lock finds the tree's name gone and makes the tree again, as
  `open_tree` does today, so it waits for a rename and not for the deletion.
- `gone-*` is not a tree id: expiry, the git caches' use check and older agents skip it. It needs
  no other record, so whoever finds one may delete it.
- Expiry, of trees and of repository caches, and `--forget` go the same way and still delete at
  once. An expiry cut short leaves a `gone-*` for the next sweep, which ends the restart of the 30
  days.
- A mount found deeper stays with its `gone-*`, as today, and is tried again by later sweeps (C6).

### C6. The sweep

- At the end of a session the agent starts `acola-agent sweep` if a reported tree can go (C3) or
  a `gone-*` exists. It is detached: its own process group, no terminal, `/dev/null` as output so
  that ssh does not wait for it, ids on stdin.
- It sets the reported trees aside, takes `~/.acola/sweep.lock` or ends if another sweep has it, and
  deletes `gone-*` until there is none, also those set aside meanwhile. A repository cache no tree
  uses any more goes as with `--forget` (git-source G3), set aside below `~/.acola/git` as a tree
  is. A session names its cache in its tree before it fetches, so a removal at that moment keeps the
  cache.
- One thread at nice 19, 100 ms of setting aside or deleting, then 400 ms of rest. Other builds may
  always be running on a shared host, so it is slow at all times instead of waiting for a quiet
  moment that may never come.
- The reported trees are checked on a thread when the report arrives, so neither EXIT nor the
  session's end waits for thousands of them. A check still running 500 ms after the end leaves it to
  the sweep, which checks each tree again in any case.
- What a sweep could not delete whole is noted in `~/.acola/sweep.left` and tried again a day later,
  not after every session.
- Failures are silent and nothing is lost: the client reports the tree again, and `gone-*` stays.
- A host that kills what a login leaves behind (systemd's `KillUserProcesses=yes`) or stops with
  the session (a container) removes only a part each time. The expiry still runs inside sessions.
  [v] The sweep outlives the ssh connection on a Linux host (task 3.2, 2027-01-01).
- [v] With a deleted tree of 100,000 files reported, acola exits as fast as without (task 3.2).
- Rejected: deleting on a thread of the session, as the expiry does. It competes with the build,
  and dies with a short one.
- Rejected: a timer or service on the host. It needs setup, and nothing else of acola runs there
  between sessions.

### C7. What the user sees

- EXIT gains the statistic `deleted_trees`: the reported trees that can go now. `--stats` prints
  `deleted trees: 3, their state on the host is being removed`, and nothing when there are none.
  Sizes are not given: finding them means walking the trees.
- A build shorter than about a round trip ends before the report arrives: no line, and the sweep
  still starts for what arrives before the session's end.
- No line without `--stats`: the user asked for a build and has nothing to do.
- No setting to turn it off: what goes belongs to a folder that no longer exists, and a mistake
  costs a rebuild. A per-host key of `config.toml` can be added if someone needs one.

### C8. Short-lived trees

- Nothing of their own. Test runs and temporary folders go a day after their last build.
- The smoke suite, which makes most of them, runs with a registry of its own, so that no test
  reports the user's deleted trees. That registry goes with the run, so the suite forgets its trees
  at its end.
- Rejected: no wait for trees under the temporary directory. A second rule for small trees.

## Risks / Trade-offs

- [A tree moved and not built for over a day loses its host outputs] → a rebuild, once.
- [Two clients with a copied registry and the same volume id, such as cloned VMs] → one reports a
  tree the other still has: a rebuild. The tree's lock protects a running build.
- [`lstat` hangs on a dead network mount and holds the client's exit] → the check has its own
  thread and nothing waits for it; Linux ends such a call when the process is killed. [v] With a
  stopped FUSE server below a registry path, a Linux client exits as fast as without (1.10 s and
  1.09 s, 2027-01-01).
- [A full disk] → the removal writes only a rename and, once, an empty lock file.
- [Clients that have not been updated] → their trees stay for 30 days, as today.
- [A disk that fills within a day] → not solved here; that is a quota's work.

## Migration Plan

- Client and agent update in any order (C4). Trees deleted before the update go in the first
  session after both have it.
- Going back leaves at most some `gone-*` directories, which older agents skip: a later update
  removes them, or the user.
