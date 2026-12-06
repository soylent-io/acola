# Design: File push

Marks: **[v]** checked, with how and when; **[?]** still to check, with the task that checks it.

## Context

native-protocol D12 pushes data ahead of the build. Source 5, metadata breadth (change
metadata-breadth), walks the tree from RUN and pushes every listing in C3. Over a WAN link that
removed the directory round trips (Linux `defconfig`: 2,062 directory requests to 0, config step
440 s to 209 s), and what remains is reads: in `allmodconfig`'s config step all 1,756 reads
stalled for 205 s of the 212 s job, about one round trip each [v] (tests/bench/linux-wan.md,
2026-12-06). Those reads are build-description files, read early and one after another; the
project can name them.

Pushed contents are DATA messages with no request id (D12). Until this change the agent dropped
them: `State::on_msg` returned on a DATA without a request id.

**Goals:** a build that reads named files one after another reads them from the build host's
memory; the build's own requests never wait behind the push.

**Non-Goals:** guessing which files to push (sources 2–4 of D12); following local changes during
the session (the watcher, task 6.3); filling the kernel's page cache ahead of the build (F3).

## Decisions

### F1. The key and its patterns

- `.acola` key: `push_files = ["**/Kconfig*", "scripts/kconfig"]`, a list of patterns, matched
  against paths relative to the tree root.
- Syntax: extended shell patterns with `globset` and `literal_separator`, the same builder
  acola-tools uses for `returns` and `keep`. `*`, `?` and `[...]` match within one name; `**`
  crosses directories, so `**/Kconfig*` matches `Kconfig` at the root and at any depth; `{a,b}`
  alternates.
- A pattern that matches a directory matches every file below it: `scripts/kconfig` pushes that
  directory's files and its subdirectories'. The walk carries "everything below" down from a
  matching directory, so the patterns are tested once per name.
- Only the tree's `.acola` sets it: which files a build reads early is the project's knowledge,
  not the host's or the client's. No environment variable.
- `Config::check` compiles the patterns, so an invalid one is an invalid `.acola`: the agent reports
  it before the build starts, naming the pattern, and the client, which ignores an `.acola` it
  cannot read, pushes nothing.
- The walk carries the push: `breadth = false`, in `.acola` or for the host, turns it off too.
- Rejected: plain names (`Kconfig`, `Makefile`) matched at any depth. Patterns cover those
  (`**/Kconfig*`) and also a subtree or a single path.

### F2. Riding on the walk

- The walk's tap sees every DIR the client sends, pushed or answered. For each page it queues the
  regular files that match, up to 256 KiB (one chunk, so one DATA message) and not empty, that it
  has not queued before. An answered listing counts as well: the build has reached that directory
  and will read its build files next.
- Walk threads take queued files before directories, so a listing's files are queued right after
  it. Pushed contents are DATA in C4 (D5), which the scheduler sends only when C2 and C3 are
  empty: contents follow the listings already queued, and never delay the build's reads. The
  agent needs a file's listing before its contents; C3 before C4 keeps that order.
- Before each push the walk waits until the push's class holds under 256 KiB (C3 for a listing,
  C4 for contents), and a thread takes a file only while C4 has room, so contents waiting for the
  link never hold back listings. It pauses while requests wait for the client's I/O threads,
  before it takes an item and again right before the push.
- A file pushed is a READ of its first chunk without a request id: the same code, so the bytes
  carry the version they were read at. A file that grew past a chunk since its listing sends that
  one piece without eof, which the agent drops; nothing more is read.
- Not twice, and not after the build: the tap also sees DATA answers; a file the build has read
  is not queued, and a file queued is pushed once.
- Skipped: output directories and temporary files (never listed by the walk), files over 256 KiB,
  empty files, and every file after 64 MiB of contents pushed in the session.
- 64 MiB: Linux's `Kconfig*` are 7.2 MB in 1,945 files and FreeBSD's `Makefile*` 10.8 MB in
  7,122 files (one over 256 KiB) [v] (counted in the corpus trees, 2026-12-06); the cap leaves
  room for larger lists and bounds a pattern that matches too much to about 40 s on a 1.7 MB/s link.
- The waste cap (D12: precision per source, C5 below 50%, stop at 30% waste) needs the scheduler
  of task 7.1. Pattern push is a declared source: the project named the files. Until 7.1 it is
  bounded by the 64 MiB cap and the store bound (F3), and `--stats` reports its precision (F4),
  which the waste cap will use when it comes.
- The entry cap of breadth (1M entries) ends the walk and so the file push with it.

### F3. On the build host

- A pushed DATA is kept in the content store (D10) when all of these hold; otherwise it is dropped
  and counted:
  - the node is known (its listing came first, in C3 or C1) and is a regular file the build has not
    written or copied up;
  - the version matches the node's, the piece starts at offset 0, has eof and is the file's whole
    size: a file that changed or grew since its listing is read on demand;
  - the store holds it without evicting anything and stays within half its cap, so pushes never
    push out what the build read and leave room for demand. With the default store (25% of RAM,
    at least 64 MiB) a 64 MiB push fits on any host with 512 MiB of RAM or more.
- A reader waiting for that chunk's READ is woken and answered from the store.
- The store marks a pushed chunk until its first read, so eviction and replacement need no
  bookkeeping outside it; that first read is the "read" count of F4.
- A READ of a pushed file is answered from the store: kernel, `/dev/fuse`, the agent's lock and a
  copy, a local hop of microseconds, with no message to the client.

**Is FUSE notify store needed? No.** Evidence from the code:

- The agent does not use FUSE notifications at all today: `acola-remote` has no notifier, and
  READs are always answered from the store or the network (`State::read`).
- With `FOPEN_KEEP_CACHE` (`fuse.rs`, `open`) and `EXPLICIT_INVAL_DATA` (D10), the kernel keeps a
  file's pages across opens once read. The first read of a pushed file costs one FUSE READ served
  from agent memory; later reads come from the page cache.
- What costs time is the network round trip (113 ms); a FUSE READ served from memory costs tens
  of microseconds. For 1,945 Kconfig files that is under 0.1 s of a step that takes 200 s.
- Notify store needs the kernel to know the inode: at push time the build has not looked the file
  up yet, so most stores would fail with ENOENT and the agent would have to retry them after
  LOOKUP.
- Notify store is still useful later, as an optimisation for large pushed files read in
  128 KiB READs (D10, D28), and is kept in D10 as such.

Invalidation: a pushed file is the file as of its push, as a listing is as of its push and an
answered read as of its answer. Until the watcher (task 6.3) nothing in a session follows local
changes, and the store's version check drops a push whose version differs from the listing's.
When the watcher comes, its INVAL drops the store's chunks of a changed file as for one read on
demand; with notify store it would also have to invalidate the kernel's pages (notify inval
inode), which it must do anyway for pages kept with `FOPEN_KEEP_CACHE`.

### F4. Statistics

- Client: files and bytes of contents pushed.
- Agent: pushed files stored and their bytes, pushed files dropped (F3), and pushed files later
  read (the build's first read of one hit the store); never read is stored minus read.
- `--stats`: `push: N listings, N entries, N pauses, N files (N B); agent: N pages received,
  N listings whole before asked, N files stored (N B), N dropped, N read, N never read`.

### F5. The corpus and the presets

- Linux rows: `**/Kconfig*`. `conf` parses every Kconfig file of the tree, one `source` after
  another, before it writes `.config`.
- FreeBSD rows: `**/Makefile* **/*.mk`. bmake reads the Makefile, Makefile.inc and
  Makefile.depend of each directory it enters, and the obj stage of buildworld and
  kernel-toolchain (`make obj`) descends the whole tree doing so, one directory after another.
  Each Makefile includes `share/mk`'s `bsd.*.mk`, and the kernel build `sys/conf`'s `kern.*.mk`:
  every make process reads them, so only their first read waits on the link, but the first
  reads come early and in a chain. `**/*.mk` is 659 files and 1.8 MB [v] (counted in the corpus
  tree, 2026-12-06), so adding it costs about a second on a 1.7 MB/s link and is kept; the never
  read count in `--stats` shows whether it pays.
- Presets: the Linux kernel and FreeBSD src presets (tool-integration T3) should carry these
  patterns as defaults, so such a tree needs no `.acola`: the files are the build system's, the
  same in every checkout. `.acola`'s `push_files` then adds to the presets' patterns, as
  `output_dirs` adds to theirs, and `[preset.linux] push_files = []` drops them. Recommended, but
  not built here: the client does not apply presets yet (it plans without them, for output
  directories too), so a preset default would have no effect until tool-integration wires presets
  into the client; that change adds `push_files` to the presets' rules.

## Risks / Trade-offs

- [A pattern that matches too much floods the link] → the 64 MiB cap, C4 below demand, the room
  and the pause; `--stats` shows never-read files.
- [Pushed contents crowd out the build's] → stored only without eviction, in half the store.
- [A pushed file changed locally] → as stale as a read one until the watcher (task 6.3); a change
  between listing and push is dropped by the version check.
- [An older agent refuses `push_files` in `.acola`] → client and agent are installed together.

## Verification

- [v] Pattern syntax, directory patterns, an invalid pattern: acola-tools unit tests (2026-12-06).
- [v] The walk pushes matching files after their listing, not twice, not after the build's read,
  not over the size or the cap, and not when the walk is off: unit tests with a fake tree and
  transport (2026-12-06).
- [v] The agent stores a pushed file and answers its read without a request, wakes a waiting
  reader, drops a push of another version, size or a partial piece, and keeps the store bound:
  agent unit tests with a fake upstream (2026-12-06).
- [v] Linux `defconfig` and `allmodconfig`'s config step, cold over a WAN link with `push_files`:
  config step 209 s to 11.2 s and 212 s to 12.0 s against the walk alone; 1,945 files pushed,
  none dropped, 1,715 read (tests/bench/linux-wan.md, 2026-12-06).
- [?] FreeBSD kernel-toolchain and buildkernel with and without `push_files`, and the Linux rows
  without it at the same commit (native-protocol task 7.10).
