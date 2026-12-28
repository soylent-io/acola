# Design: a git index that matches the mount

## Context

See proposal.md for why. Marks: [v] checked, [?] still to check, with the task.

- git compares each index entry with `lstat`: mtime, ctime, uid, gid, inode (32 bits), size, mode.
  Any difference makes it read and hash the file.
- The mount passes size, mode, mtime and ctime through (native-protocol D3, D10). Its inode is a
  counter per session, and its owner is uid and gid 0, the build's user in its namespace, so the
  owner differs for every client that is not root. [v] In the code, and in a build's `stat`,
  2026-12-27.
- A NodeRef is the client's inode number (native-protocol D3), so the agent already knows it.
- overlayfs shows a lower file's FUSE inode. [v] `stat` in an overlay build on a Linux build host,
  2026-12-27.
- Contents do not stay on the host between sessions (requirement R2), so each such read is a
  round trip in every build.

Measured on a Linux build host with the client on the same machine and 100 ms added, 26.12.7,
2026-12-27, one run each [v]. "Emulated": the index was refreshed inside the mount before the
build, which works only while two sessions number the files alike.

| No-op build | Wall | Reads | Serial wait |
|---|---|---|---|
| Nushell, 26.12.7 | 338 s | 2,649 | 290 s |
| Nushell, emulated | 69 s | 199 | 20 s |
| Nushell, prototype (task 1.1), 3 runs | 67, 69, 80 s | 198 | 20–23 s |
| Nushell, groups 1 and 2 with GI3's check, 2 runs on a busier host | 86, 107 s | 198 | 20 s |
| Nushell, 26.12.7 between the prototype's runs | 322 s | 2,649 | 273 s |
| Prometheus, 26.12.7 | 224 s | 1,773 | 222 s |
| Prometheus, index the last build wrote back | 131 s | 1,063 | 129 s |

The prototype's first build of Nushell took 232 s with 1,384 reads (26.12.7: 313 s, 2,648 reads);
one run each, on a host under other load. On a small project the prototype's git reported an edit
that kept size and mtime and a change the build made, and gave the right answer for an index
recorded under another uid, in the overlay mode and in plain mode [v] (2026-12-27).

After groups 1–3, on the same setup, builds of the two versions in turn, 2026-12-28 [v]. The host
had other load, so compile time is noisy; reads and serial wait are not. "One commit later" builds
the commit after the pinned one on the pinned one's outputs, one run each.

| Build | 26.12.7: wall, reads, serial wait | With this change |
|---|---|---|
| Nushell, no-op | 355, 334 s; 2,649; 288, 285 s | 72, 68 s; 198; 20 s |
| Nushell, one commit later | 267 s; 2,655; 217 s | 132 s; 1,064; 72 s |
| Prometheus, no-op | 217, 211 s; 1,773; 215, 209 s | 17 s, twice; 454; 17 s |

The Linux kernel's index (96,106 entries, 10 MB): the first read in a build takes 1.5 s matched and
1.6 s as it is, one run each; `git status` in it takes 13.5 s, 123 reads one after another. A first
build right after a clone still reads most files (2,558 for Nushell): probably because git distrusts
entries as new as the index until it writes the index again, as it does locally.

From a Mac client, on a Linux build host and with the merged code, the spec's scenarios pass in both
modes, and so does the smoke suite [v] (2026-12-28).

The gate (task 4.2), client VM to builder VM over a link shaped to 100 ms and 48 Mbit/s each way, 3
rounds against 26.12.8 [v] (2026-12-28), passes: Nushell's no-op takes 282 s less, 86.4 s against
368.5 s, where at least 200 s was asked. The table is in `tests/bench/BENCHMARKS.md`. The binaries were
built from d4bf05c, before the merge with the reads of edited files. The kernel's index takes 2.7 s to
serve matched and 1.3 s as it is, one run each: matching waits for the listings of its 6,000
directories and asks for each once more (GI3), 12,090 requests in that session.

## Goals / Non-Goals

**Goals:**

- git's answers in a build stay those of its default checks; an error costs a read, never a
  missed change.
- No round trip added, and no change to what is kept on the host.

**Non-Goals:**

- Fewer runs of `git status`, or the crates cargo rebuilds because of it.
- Indexes of submodules and linked worktrees (`.git/modules/**`, `.git/worktrees/*`): served as
  they are.
- macOS and FreeBSD build hosts: acola's own union numbers inodes itself, and unionfs's numbers
  are not checked. They serve the index as it is.
- `--git` builds: the host's git writes that index.

## Decisions

### GI1. The agent rewrites the index when it serves it

A read of a regular file `index` directly in a directory `.git` of the client's tree waits for the
whole file, then is answered from a rewritten copy in RAM, kept per version of the file. Only
fixed-width fields change, so the size the kernel holds stays right.

- Not on the client: it does not know the inodes the mount will show.
- Rejected: `core.checkStat=minimal` in the build's environment, a few lines and as fast. git 2.53
  then ignores ctime too, though its documentation says otherwise: it reported a file edited with
  its size and mtime kept as clean [v] (2026-12-27; default checks reported it). libgit2 has no
  such setting.
- Rejected: the client's inode numbers on the mount. The owner would still differ, showing the
  client's would fail git's ownership check, and the FUSE library uses one number for the node
  and the inode.
- Rejected: contents or a refreshed index kept on the host (R2). Persistent mode keeps contents in
  RAM and helps repeated builds only within its idle limit; this also helps the first one.

### GI2. An entry is rewritten only while it matches

For each entry the agent finds the node by path in the listings. It writes the node's inode and
the build's owner when all of these hold:

- the node is a regular file or symlink, not written by the build;
- the recorded inode equals the NodeRef's low 32 bits, and the size equals the listing's;
- mtime and ctime equal the listing's in seconds, and in nanoseconds unless recorded as 0.

Owner and device need no comparison: a change of owner changes ctime, and git does not compare the
device by default. Entries git marked to be read again (size 0) do not match and stay as they are.
The index's own mtime is unchanged, so git's check for files written in the same second as the
index works as before.

After that git decides by comparing the entry with the mount. A later change by the build changes
what the mount shows and so fails the comparison; one by the client is GI3's matter.

### GI3. Listings first

The agent asks at once for every missing listing of a directory with entries, level by level, and
answers when they are here. git would ask for them one by one right after. Listings are usually
pushed before (477 of 477 in the measured builds [v]). If a listing fails, its entries stay as
they are.

A session never replaces a whole listing, so the mount does not show an edit made on the client
since. Without a further check git reported such a file clean, where it had read the file before
this change [v] (2026-12-27). So the agent then asks for the listings of all the index's
directories once more, all at once, and leaves each entry whose file differs from what the mount
shows, or whose listing fails: git reads those files. The mount itself does not change.

- An edit after this check is seen only once the build reads the file. One matched copy per version
  stays, as the kernel may hold parts of it.
- Rejected: leaving the check out and documenting the limit; a version stamp would call a build
  clean that holds the edit (maintainer's decision, 2026-12-27).

### GI4. Formats

Versions 2, 3 and 4, SHA-1 and SHA-256 (told apart by the trailing checksum that verifies). A
trailing checksum of zeros (`index.skipHash`) stays zeros, and the object format is the one the
entries parse whole in. Extensions are copied. A split index (`link`), an unknown version, a required
extension the agent does not know (a sparse index's too), a wrong checksum, a length that does not
add up, or a file over 64 MiB or half the content store: the file is served as it is. The parser is the agent's own, bounds-checked and fuzzed; the hashes come from
aws-lc-rs, already in the workspace. Rejected: `gix-index`, a large dependency to change four
fields in place.

### GI5. The way back

An index the build wrote records the mount's numbers. Left so, the client's next `git status`
reads every file, and the next build's index matches nothing in GI2, so the slow case returns.
Before such a file is hashed or sent, the agent undoes GI2: an entry whose path, inode and owner
are those the mount shows, and whose size and times are still the listing's, gets the NodeRef's
low 32 bits and the client's owner. The owner comes from the entries GI2 matched, when they all
have one; without it the index goes back as written.

The uploader does it, for a file named `index` or `index.lock` in a `.git` directory (git may run
hooks before the rename). The upload gets a staged file of its own; the build goes on reading what
it wrote. The overlay mode's copy-back writes its files through the same uploader, so one place
serves both modes, and the client compares the hash of what it gets.

- An entry of a file the build changed stays as written: the client's git reads that file.
- The index of an interrupted overlay build goes back in the next session, whose inode numbers
  differ, as written: valid, with its staged files, but the client's next `git status` reads every
  file, and until then a build matches nothing [v] (2026-12-27).
- Rejected: replacing the overlay's upper file before the scan. It needs a crash-safe replacement
  and gains nothing.

### GI6. Setting and statistics

`git_index` in `.acola`, default true, goes in an optional field of RUN, where the tree's other
settings are; absent means on. `--stats` prints `git index: N entries matched, M left` when an
index was served, with the reason when it was served as it is.

## Risks / Trade-offs

- [A wrong match hides a change from git] → GI2 is stricter than git's own comparison; tests edit a
  file in each way that keeps some of the fields, and compare with the client's git.
- [The build sees an index that is not the client's, byte for byte] → only the fields the spec
  names differ; the setting turns it off.
- [An index damaged on the way back loses staged work] → only the named fields change, the result is
  parsed again before it replaces the build's, and any doubt sends the build's own bytes.
- [Large indexes cost time] → the work is linear; the Linux kernel's index (about 90,000 entries) is
  measured in task 4.2.
- [Parsing, hashing and the walk hold the file system's lock] → kept: an index of 90,000 entries
  (10 MB) in 4,500 directories takes 110 ms, once per version however many reads wait [v]
  (2026-12-27, with the listings here).
