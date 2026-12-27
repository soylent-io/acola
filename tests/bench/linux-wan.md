# Linux over the WAN: where the time goes

The Linux rows of [BENCHMARKS-32cpu.md](BENCHMARKS-32cpu.md) over the WAN (the Mac to the builder, 113 ms
round trip), split into the config step and `make` (seconds):

| `allmodconfig` | config | make | total |
|---|---:|---:|---:|
| Local | not recorded | not recorded | 1299.5 |
| LAN acola PoC, `-j32` | 7 | 1446 | 1453.0 |
| WAN acola PoC, `-j32` (7cbc3a2) | 416 | 1637 | 2053.0 |
| WAN acola PoC, `-j64` (cab9733) | 402 | 1635 | 2037.0 |

`defconfig` over the WAN: 398 + 232 = 630 s, against 8 + 110 over the LAN.

Native acola since then (sections below, commit 5c98cb0): `defconfig` over the WAN takes
218.9 + 252.1 = 472 s with every directory listing pushed, and 11.2 + 233.8 = 245 s with the
Kconfig files pushed as well; `allmodconfig`'s config step takes 214 s and 12 s.

## More jobs than CPUs

`make -j64` takes as long as `make -j32` over the WAN (1635 s against 1637 s). The compile is
bound by the builder's CPUs, not by the link:

- Over the WAN, make takes 13% longer than over the LAN, although the round trip is about 1,500
  times longer (113 ms against 0.077 ms). Over the LAN, make takes about 12% longer than Local,
  which is the cost of the FUSE file system on the builder, not of the link.
- `-j32` already keeps the builder's 32 vCPUs (16 cores × 2 threads) busy. At `-j64` the load
  average was 43 during make, with a peak of 56: about 11 jobs at a time waited for a CPU, not
  for a file.
- Memory in use peaked at 10.7 GiB at `-j64` (2.1 GiB idle), so memory is not a limit either.

No serialization in acola shows here: extra jobs help only where CPUs sit idle waiting for reads,
and they do not. The remaining ~190 s that make takes over the WAN against the LAN is probably
in make's own single-threaded stretches (`make prepare`, which generates headers and builds
`objtool` and the host tools, then `modpost` and the `vmlinux` link), each a smaller chain of
dependent reads like the config step. That is an inference; it is not measured.

## The config step

Before the pushes below, `conf --allmodconfig` (and `defconfig`) parses `Kconfig`, which pulls
in about 1,800 more files through `source "…/Kconfig"` lines. Each file's name is known only after the file that sources
it has been parsed, so the reads form one chain, and each waits a full round trip:

- 400 s ÷ 113 ms is about 3,500 round trips, about 2 per Kconfig file: a listing of its new
  directory and the file itself.
- `defconfig` parses the same Kconfig tree and its config step takes the same ~400 s.
- Over the LAN the same step takes 7–9 s, so the client is not the limit: even 2 ms of client
  work per request would add 7 s over 3,500 requests.
- The link's rate is not the limit: the Kconfig files are a few MB, about a second at its rate.

The client serves requests with 16 I/O threads on the Mac (2 × its 8 hardware threads,
`Pool::default_threads`), plus a reader and a writer for the link and the session's main thread;
ssh runs as its own process. During the config step only one request is in flight, so the
thread count does not matter; during make, 16 threads are enough.

## Where the round trip is

Each read crosses two hops: the kernel to the agent through FUSE, on the builder, and the agent
to the client over the link, only when the agent does not yet hold the listing or the content.
The first costs tens of microseconds, so the ~3,500 FUSE requests of the config step add well
under a second; the time is in the second. A FUSE change would not help: FUSE notify store
already puts pushed content into the page cache, and a notify that added directory entries
before a LOOKUP would save only the local hop. The protocol can already push listings and
contents to the agent unasked (native-protocol D12); what is missing is the client knowing what
to push.

Pushing the whole tree would remove the waits too, but the build reads only part of the tree,
it would copy the tree to the builder's memory, which acola avoids, and the agent's store is
bounded (native-protocol D10). Names and attributes alone are small next to the contents, so
pushing every listing is the cheaper half.

## Metadata breadth (native-protocol 7.8)

From the start of the build, the client pushes every directory listing of the tree in the
background (the metadata-breadth change, archived as `2026-12-06-metadata-breadth`). Cold
start, the Mac to the builder, about 110 ms round trip, commit 29051a0 (seconds). That commit switched the walk with a variable; later commits
switch it with `breadth` in `.acola` and `config.toml` and leave the walk as it was.

| | config | make | total | directory requests |
|---|---:|---:|---:|---:|
| `defconfig`, walk on | 209.0 | 234.0 | 443.0 | 0 |
| `defconfig`, walk off | 440.1 | 233.9 | 674.0 | 2062 |
| `allmodconfig`, config step only, walk on | 212.0 | — | — | 0 |

- The walk pushed 6,287 listings (about 103,000 entries, 2 MB in C3); the agent had every listing
  whole before the build asked for it. Both `defconfig` rows read the same 9,979 files (118 MB).
- The config step's remaining wait is file reads: in the `allmodconfig` row, 1,756 reads stalled
  205 s of the 212 s, about one round trip each. Item 1 below is what remains for it.

## File push (native-protocol 7.9)

The walk also pushes the contents of the files `push_files` in `.acola` names, after their
listing (the file-push change, archived as `2026-12-06-file-push`); the corpus names
`**/Kconfig*`. Cold start as above, push on, commit 5c98cb0 (built as c80b7c7, before its rebase
onto main), in seconds, with and without `push_files` (the walk on in both):

| | config | make | total | reads | data stall |
|---|---:|---:|---:|---:|---:|
| `defconfig`, push off | 218.9 | 252.1 | 472.0 | 9,979 | 1,230 |
| `defconfig`, push on | 11.2 | 233.8 | 245.0 | 8,265 | 998 |
| `allmodconfig`, config step only, push off | 214.0 | — | — | 1,756 | 207 |
| `allmodconfig`, config step only, push on | 12.0 | — | — | 42 | 4.8 |

The push-off rows match the walk-only rows of 29051a0 above (209 + 234 and 212). Make's 252 s
against 234 s is the link's variance: that run was 4 hours later, and it read the same files but
for the pushed ones. The data stall is summed over the build's parallel reads.

- The walk pushed all 1,945 Kconfig files (7.2 MB, in C4) after their listings; the agent stored
  every one and dropped none. In the `defconfig` row the build read 1,715 of them from the
  agent's memory and never read 230.
- In the `allmodconfig` row 42 reads still went to the client: files that are not Kconfig
  files, such as the config step's scripts.
- What is left of `defconfig` is make (234 s), which the push does not touch. Its remaining waits
  are data reads; those are for trace replay (item 2 below) and the C include scanner (task 7.6).
- The smoke suite passes with this client and agent (23 checks). The FreeBSD rows come later.

## Push hints (native-protocol 7.12)

`--stats` now names the waits the build made one after another and the `push_files` patterns
that would remove them (the push-hints change). Cold start as above, commit de51453, `--stats`
and `--trace-out`, in seconds; hints are the trace's `H` lines, ranked, with the seconds each
would save and the MB it would push:

| | config | make | total | serial wait | hints |
|---|---:|---:|---:|---:|---|
| `defconfig`, push off | 240.8 | 270.2 | 511 | 477.0 | `**/Kconfig*` 225 s, 7.2 MB; `include/**` 117 s, 44.3 MB; `arch/x86/**` 35 s, 12.4 MB; `**/Makefile*` 15 s, 3.2 MB |
| `defconfig`, push on | 19.1 | 234.9 | 254 | 220.5 | `include/**` 98 s, 44.3 MB; `arch/x86/**` 30 s, 12.4 MB; `**/Makefile*` 14 s, 3.2 MB |
| FreeBSD kernel-toolchain, no `push_files` | — | — | 532 | 336.7 | `contrib/bmake/**` 112 s, 3.3 MB; `contrib/llvm-project/llvm/include/**` 72 s, 22.1 MB; `…/llvm/lib/Transforms/**` 27 s, 12.3 MB; `…/llvm/lib/CodeGen/**` 21 s, 10.0 MB; `**/X86*` 12 s, 6.8 MB; `**/*.mk` 6 s, 0.7 MB |
| FreeBSD buildkernel, no `push_files` | — | — | 218 | 207.9 | `**/module*` 21 s, 14.8 MB; `sys/sys/**` 14 s, 3.1 MB; `**/net*` 12 s, 35.2 MB; then six under 8 s |

- `defconfig` push off: `**/Kconfig*` comes first, at 225 s against the 222 s the push saved
  in the config step (240.8 → 19.1 s; 219 → 11 s in the run above). It names the 1,945 files
  file push sends, 1,715 of them read.
- `defconfig` push on: no Kconfig hint is left. The waits that start in the config step's
  19.1 s hold 12.7 s of serial wait, 0.3 s of it under `include/` and 1.0 s under `arch/x86/`;
  the hints left are make's.
- buildkernel reused kernel-toolchain's objdir without `--forget`. It made 241 directory
  requests (20.0 s serial): 9,731 listings pushed, 9,629 of them whole before asked.

### The whole corpus, with presets

All rows again at de51453, cold after `acola --forget` (buildkernel reuses kernel-toolchain's
tree), with `push_files` presets: `**/Kconfig*` for Linux. For FreeBSD the presets are the
patterns the hints above named: `contrib/bmake/**`, `contrib/llvm-project/llvm/include/**`,
`…/llvm/lib/Transforms/**`, `…/llvm/lib/CodeGen/**`, `**/X86*`, `**/module*`, `sys/sys/**`,
`**/net*` and `**/*.mk`. BENCHMARKS-32cpu.md's WAN acola push-uncapped column takes the rows without
`push_files` from this run. Serial wait and hints in seconds:

| Row | total | serial wait | chained data waits | top hints (s saved, MB pushed) |
|---|---:|---:|---|---|
| acola PoC | 29 | 6.6 | 52 of 52 | none over the 1 s floor |
| curl | 75 | 53.9 | 393 of 1,334 | `docs/**` 39, 3.4; `**/*.h` 8, 1.2 |
| git, Meson | 55 | 49.8 | 289 of 1,437 | `**/*.adoc` 18, 5.6; `**/*.h` 5, 1.5 |
| git, tarball | 43 | 38.4 | 240 of 1,392 | `**/*.adoc` 18, 5.6; `**/*.c` 9, 10.7 |
| Protocol Buffers | 65 | 29.7 | 157 of 768 | `src/google/protobuf/compiler/**` 15, 4.5 |
| Nushell | 334 | 271.1 | 2,173 of 2,653 | `**/nu*` 201, 16.3; `**/test*` 26, 1.0 |
| Prometheus | 149 | 95.7 | 818 of 818 | `**/*.go` 83, 11.6 |
| pydantic-core | 88 | 14.8 | 130 of 130 | `**/*.rs` 14, 1.2 |
| TypeScript, npm | 35 | 29.3 | 107 of 526 | `src/lib/**` 12, 0.6 |
| TypeScript, Bun | 24 | 19.9 | 108 of 534 | `src/lib/**` 11, 0.6 |
| Apache Maven | 221 | 195.8 | 1,624 of 1,768 | `**/src*` 177, 9.3 |
| JUnit 5 | 251 | 170.8 | 1,384 of 2,192 | `**/*.java` 108, 7.3; `**/*.txt` 18, 0.1; `**/junit*` 15, 0.3 |
| Jellyfin | 59 | 37.5 | 198 of 2,603 | `**/*.json` 19, 1.2 |
| Linux `defconfig` | 261 | 229.3 | 989 of 8,265 | `include/**` 100, 44.3; `arch/x86/**` 31, 12.4; `**/Makefile*` 14, 3.2 |
| Linux `allmodconfig` | 1,660 | 1,349.8 | 1,498 of 52,467 | `include/**` 191, 44.3; `**/Makefile*` 56, 3.3; `arch/x86/**` 38, 12.4 |
| FreeBSD kernel-toolchain | 411 | 192.5 | 1,022 of 4,647 | none: see below |
| FreeBSD buildkernel | 188 | 176.7 | 196 of 8,471 | none: see below |
| FreeBSD buildworld | 1,658 | 838.9 | 4,032 of 40,117 | none: see below |

buildworld ran on 2026-12-10, after two attempts lost the client's connection. Like the other
FreeBSD rows it pushed up to the cap: 7,955 files (67.1 MB), 7,953 stored, 2 dropped (de51453
names no reason), 3,859 read and 4,094 never read; its hints are `none` for the same reason.

What the diagnostics show, each with what removing it would save:

1. **The FreeBSD presets name more than the push carries.**
   - The walk pushes at most 64 MiB of files per session. The presets name about 72 MB in their
     five subtrees alone.
   - kernel-toolchain pushed 7,920 files (67.0 MB), of which the build read 1,881. buildkernel
     pushed 7,963 (67.1 MB) and read 2,442.
   - In kernel-toolchain, 1,947 waits (109.5 s serial) were on files a preset names that the cap
     left out, such as LLVM's `include/llvm/Support` headers, one round trip each. In
     buildkernel there were 174 such waits (4.8 s).
   - The hints count every file `push_files` names as pushed already, and the room they rank
     against is the cap less what the presets name, which is none. So both rows say `none`,
     while the serial wait is 192 s and 177 s.
   - Presets within the cap, for the files read, would save about 110 s in kernel-toolchain.
   - `--stats` could say when `push_files` names more than the cap, and the hints could count
     named files left unpushed.
2. **buildkernel still asks for listings.**
   - It made 116 directory requests, all in its first minute, 12.7 s serial and all chained.
   - The `make.py` bootstrap asks for `tools/build`, `share/mk`, `sys/conf` and `sys/sys` before
     the walk reaches them; 9,754 of 9,787 listings were whole before asked.
   - A walk that starts with what the last run asked for first, or the metadata cache (M2),
     would save the 12.7 s.
   - buildkernel's first 30 s hold 28.4 s of serial wait: the bootstrap reads its files one
     after another.
3. **buildkernel pushes the same files again.**
   - With no `--forget` the agent already holds kernel-toolchain's pushed files, but the client
     sends all 7,963 again: 15.2 MB on the wire, about 5 s of the link.
   - The 159 s of buildkernel's serial wait that no preset covers is spread over 8,297 waits all
     over `sys/` (`sys/contrib/dev` 15 s, `sys/contrib/openzfs` 9 s, then 6 s and less per
     directory). No pattern within the cap removes it; trace replay (task 7.3) or M2 would.
4. **Linux's remaining hints just fit the cap.**
   - `include/**` and `arch/x86/**` with the Kconfig files make 63.9 MB, against the cap of
     67.1 MB.
   - They would save about 130 s of `defconfig`'s 261 s and about 230 s of `allmodconfig`'s
     1,660 s.
   - `**/Makefile*` (14 s and 56 s) would go over the cap.
5. **Source trees are read one file at a time.** One pattern covers most of each row's serial
   wait, and each one fits the cap:
   - Nushell: `**/nu*`, the crates' sources, 201 s of 271 s. Nushell gained nothing over
     26.12.0 (334 s against 312 s).
   - Maven: `**/src*`, 177 s of 196 s.
   - JUnit 5: `**/*.java`, 108 s of 171 s.
   - Prometheus: `**/*.go`, 83 s of 96 s; every data wait was chained.
   - curl: `docs/**`, 39 s of 54 s; the man pages are generated one file at a time.
   - Smaller gains: Jellyfin `**/*.json` 19 s, protobuf 15 s, pydantic-core `**/*.rs` 14 s,
     TypeScript `src/lib/**` 12 s.
   - These are per-language source sets: the case for predictive push (task 7.6) or trace
     replay (7.3) without `.acola`.
6. **git with Meson ran warm.**
   - The WAN acola 26.12.0 run's `git describe --dirty` refreshed `.git/index` on the builder and
     wrote it back to the client.
   - With the builder's stat fields in the index, this run read 1,413 files instead of 4,946 and
     took 55 s against 511 s.
   - That confirms the index as the cause of git's slow setup over the WAN.
   - It also makes the row depend on which side last wrote the index, so the corpus should
     restore a client-written index before each run.
7. **Smaller items.**
   - TypeScript took 35 s with npm and 24 s with Bun, against 22 s and 19 s with 26.12.0; most of
     the difference is serial wait. One run each, unexplained.
   - TypeScript with Bun made 28 directory requests (0.3 s serial) and Jellyfin 5 (0.2 s),
     despite the walk.

## No push cap (push-uncapped)

The client no longer stops file push at 64 MiB; only the agent's store bound (half its store)
remains. Cold after `--forget` at 5715331, with `--stats --trace-out`, on 2026-12-08; buildkernel
reuses kernel-toolchain's tree. Presets: `**/Makefile* **/*.mk contrib/bmake/** sys/sys/**` for
FreeBSD (17.3 MB, under the old cap) and `**/Kconfig* include/** **/Makefile* arch/**/include/**`
for Linux (69.6 MB, over it). In seconds:

| Row | total | serial wait | pushed | dropped | read | waits on named files | earlier rows |
|---|---:|---:|---:|---:|---:|---|---|
| FreeBSD kernel-toolchain | 412 | 218.0 | 8,642 files, 17.3 MB | 2 | 1,170 | 13 (1.9 s) | no `push_files` 532 / 336.7; nine-pattern presets 411 / 192.5 |
| FreeBSD buildkernel | 179 | 165.8 | 8,615 files, 17.4 MB | 2 | 1,330 | 40 (6.5 s) | no `push_files` 218 / 207.9; nine-pattern presets 188 / 176.7 |
| Linux `defconfig` | 148 (22 + 126) | 115.5 | 16,035 files, 69.6 MB | 1 | 5,411 | 87 (10.5 s) | `**/Kconfig*` only 254 (19.1 + 234.9) / 220.5 |

- Linux pushed 69.6 MB, more than the old cap's 67.1 MB, and its serial wait halved (220.5 →
  115.5 s): `defconfig` takes 148 s against 254 s, make 126 s against 235 s.
- FreeBSD's narrower presets fit the old cap, so these rows show the presets' gain (kernel-toolchain
  120 s, buildkernel 39 s against no `push_files`), not the cap's removal. Waits on files a preset
  names fell to 13 in kernel-toolchain, against 1,947 under the cap with the nine patterns.
- Hints now rank without a room: FreeBSD offers `contrib/llvm-project/llvm/**` (~183 s for
  119.7 MB) and `sys/**` (~148 s for 340.6 MB) instead of `none`; Linux has only
  `drivers/gpu/drm/i915/**` (16 s), `scripts/**` (6 s) and `tools/include/**` (3 s) left.
- These rows dropped 2, 2 and 1 pushed files, far below the store bound. Three runs with an
  agent that printed each drop dropped none, so the push line now names each drop's reason.

Again at 3f2e4cc, whose push line names the reasons, with the FreeBSD preset plus
`contrib/llvm-project/llvm/include/**` (39.7 MB) and the same Linux preset, cold under the
corpus's new path, on 2026-12-08:

| Row | total | serial wait | pushed | dropped | read | top hint |
|---|---:|---:|---:|---|---:|---|
| Linux `defconfig` | 136 (10 + 125) | 103.4 | 16,089 files, 69.7 MB | 0 | 5,466 | `drivers/gpu/drm/i915/**` 16 s, 12.2 MB |
| FreeBSD kernel-toolchain | 386 | 158.3 | 10,814 files, 39.7 MB | 1 (read first) | 2,895 | `contrib/llvm-project/llvm/**` 126 s, 97.6 MB |
| FreeBSD buildkernel | 164 | 154.2 | 10,808 files, 39.6 MB | 0 | 1,357 | `sys/**` 144 s, 340.6 MB |

- Linux: 69.7 MB pushed, all of it stored; serial wait 103.4 s against 220.5 s with
  `**/Kconfig*` alone, and `defconfig` 136 s against 254 s.
- FreeBSD: LLVM's headers take kernel-toolchain from 412 to 386 s and its serial wait from 218.0
  to 158.3 s; buildkernel 179 → 164 s. Against no `push_files` (532 s, 218 s) the presets save
  146 s and 54 s.
- The one drop was a file the build read on demand before its push arrived: the agent already
  held it, so the drop cost nothing. The earlier drops' counts fit the same race.

The rest of these presets' rows over the WAN, at 3f2e4cc and cold, on 2026-12-10:

| Row | total | serial wait | pushed | dropped | read | top hints |
|---|---:|---:|---:|---|---:|---|
| Linux `allmodconfig` | 1,592 (64 + 1,521) | 1,263.9 | 15,794 files, 68.9 MB | 4 (read first) | 10,775 | `**/dr*` 910 s, 601.1 MB; `**/*.c` 201 s, 211.4 MB |
| FreeBSD buildworld | 1,710 | 877.1 | 10,814 files, 39.7 MB | 0 | 5,562 | `**/c*` 629 s, 692.3 MB; `**/lib*` 58 s, 39.6 MB |

- `allmodconfig`'s config step takes 64 s, against 10 s for `defconfig` with the same preset:
  the build read about 300 of the named files before the push reached them, so 15,794 of
  16,091 were pushed.
- buildworld with these five patterns (1,710 s) is no faster than with the nine capped ones
  (1,658 s) or with no push at 26.12.0 (1,783 s): its waits are in the sources the build
  compiles, which no pattern under 40 MB covers.

### Over the LAN

Every row from the client VM at 3f2e4cc with the corpus's presets (Linux and FreeBSD only),
cold after `--forget`, on 2026-12-10; totals are in BENCHMARKS-32cpu.md's LAN acola push-uncapped
column. The rows without `push_files` pushed listings only.

| Row | total | pushed | dropped | read | never read | serial wait |
|---|---:|---:|---:|---:|---:|---:|
| Linux `defconfig` | 116.6 (6 + 111) | 16,091 files, 69.7 MB | 0 | 5,468 | 10,623 | 3.3 |
| Linux `allmodconfig` | 1,435.5 (6 + 1,429) | 16,091 files, 69.7 MB | 0 | 11,076 | 5,015 | 31.5 |
| FreeBSD kernel-toolchain | 357.9 | 10,817 files, 39.7 MB | 0 | 2,899 | 7,918 | 3.3 |
| FreeBSD buildkernel | 105.1 | 10,817 files, 39.7 MB | 0 | 4,004 | 6,813 | 16.1 |
| FreeBSD buildworld | 1,447.3 | 10,817 files, 39.7 MB | 0 | 5,565 | 5,252 | 28.0 |

- No LAN row dropped a pushed file, and no row ran out of store room.
- Over the LAN the push changes little: these rows are 0–1.6% faster than LAN acola rc0, which
  pushes nothing; the serial wait is at most 2% of the build except buildkernel's 15%.

## Push everything (`push_files = "**/*"`)

Every corpus row over the WAN with `push_files = "**/*"`, client and agent release v26.12.1,
`--stats` on, each row cold (buildkernel reuses kernel-toolchain's tree), on 2026-12-14. Pushes
may fill the whole store, and a full store evicts unread pushed files first; the store was the
default 4 GiB. Each row ran next to the same row with 3f2e4cc, whose pushes take at most half
the store, the order alternating from row to row (buildkernel stays with its kernel-toolchain).
Totals are each session's wall from `--stats`, rounded, and are in BENCHMARKS-32cpu.md's WAN acola
push-all column; the 3f2e4cc column is the pair. Pushed is what the client sent; read is how
many pushed files the build read, and reads on demand are what it still asked for over the link:

| Row | 3f2e4cc | total | pushed | MB | dropped | read | never read | evicted | reads on demand | serial wait |
|---|---:|---:|---:|---:|---|---:|---:|---:|---:|---:|
| acola PoC | 27 | 27 | 270 | 1.3 | 0 | 51 | 219 | 0 | 5 | 0.4 |
| curl | 26 | 26 | 4,640 | 19.9 | 0 | 1,326 | 3,314 | 0 | 10 | 0.6 |
| git, Meson | failed | 13 | 4,885 | 32.6 | 0 | 1,302 | 3,583 | 0 | 112 | 6.7 |
| git, tarball | 11 | 10 | 4,800 | 32.3 | 0 | 1,270 | 3,530 | 0 | 76 | 3.4 |
| Protocol Buffers | 60 | 58 | 3,523 | 35.7 | 1 read first | 734 | 2,788 | 0 | 16 | 1.0 |
| Nushell | 133 | 131 | 2,590 | 17.8 | 1 read first | 2,572 | 17 | 0 | 83 | 9.0 |
| Prometheus | 62 | 58 | 1,717 | 17.0 | 2 read first | 765 | 950 | 0 | 164 | 8.6 |
| pydantic-core | 73 | 84 | 292 | 3.4 | 0 | 131 | 161 | 0 | 0 | 0.0 |
| TypeScript, npm | 22 | 20 | 16,831 | 49.1 | 29 read first | 296 | 16,412 | 0 | 188 | 2.3 |
| TypeScript, Bun | 18 | 19 | 19,234 | 49.6 | 0 | 138 | 19,000 | 0 | 380 | 4.2 |
| Apache Maven | failed | 28 | 2,251 | 9.5 | 0 | 1,760 | 491 | 0 | 14 | 2.8 |
| JUnit 5 | 127 | 125 | 2,200 | 9.0 | 1 read first | 990 | 1,209 | 0 | 18 | 1.7 |
| Jellyfin | 32 | 31 | 2,675 | 15.5 | 0 | 2,601 | 74 | 0 | 6 | 0.5 |
| Linux `defconfig` | failed | 276 (158 + 118) | 94,529 | 1,068.9 | 1 read first | 8,583 | 85,945 | 0 | 1,408 | 179.3 |
| Linux `allmodconfig` | 1,627 (134 + 1,493) | 1,656 (190 + 1,466) | 93,377 | 1,065.9 | 0 | 49,084 | 44,293 | 0 | 3,852 | 287.5 |
| FreeBSD kernel-toolchain | 391 | 410 | 110,575 | 942.2 | 0 | 3,257 | 107,318 | 0 | 3,118 | 160.9 |
| FreeBSD buildkernel | 196 | 156 | 83,747 | 724.5 | 9 read first | 6,330 | 77,381 | 0 | 4,170 | 141.0 |
| FreeBSD buildworld | 1,577 | 1,560 | 111,620 | 961.3 | 0 | 38,957 | 72,663 | 0 | 2,976 | 185.0 |

- Three 3f2e4cc runs failed. git (Meson) lost its connection ("Broken pipe", at a round trip
  of 18 s). Apache Maven's apache-rat counted 4 unapproved files in a module's `target/`, as in
  BENCHMARKS-32cpu.md's footnote 1. Linux `defconfig` stopped in make when the client's disk filled
  ("No space left on device" writing the build's output). These pairs run again once the link is
  back to that day's rate; until then BENCHMARKS-32cpu.md shows "…" for them.
- 3f2e4cc's buildkernel ran at a measured link rate of 231 kB/s, against 1.8 MB/s for
  v26.12.1's.
- Each session's agent starts with an empty store, so a store fills only within one run.

### First run, 3f2e4cc

Every row on an earlier night with 3f2e4cc alone. The store was the default 4 GiB, so pushes
could take up to 2 GiB:

| Row | total | pushed | MB | dropped | read | never read | reads on demand | serial wait |
|---|---:|---:|---:|---|---:|---:|---:|---:|
| acola PoC | 27 | 271 | 1.3 | 1 read first | 51 | 219 | 4 | 0.3 |
| curl | 26 | 4,640 | 19.9 | 0 | 1,326 | 3,314 | 10 | 0.6 |
| git, Meson | 17 | 4,887 | 32.6 | 0 | 4,845 | 42 | 126 | 10.4 |
| git, tarball | 11 | 4,787 | 32.2 | 0 | 1,257 | 3,530 | 87 | 4.8 |
| Protocol Buffers | 59 | 3,520 | 35.7 | 0 | 732 | 2,788 | 18 | 1.0 |
| Nushell | 132 | 2,590 | 17.8 | 1 read first | 2,572 | 17 | 84 | 6.9 |
| Prometheus | 66 | 1,716 | 17.0 | 1 read first | 1,698 | 17 | 180 | 10.3 |
| pydantic-core | 74 | 292 | 3.4 | 0 | 131 | 161 | 0 | 0.0 |
| TypeScript, npm | 21 | 70,275 | 164.5 | 0 | 403 | 69,804 | 75 | 2.1 |
| TypeScript, Bun | 19 | 47,973 | 134.8 | 1 read first | 397 | 47,406 | 86 | 2.6 |
| Apache Maven | 27 | 2,251 | 9.5 | 0 | 1,760 | 491 | 14 | 1.2 |
| JUnit 5 | 125 | 2,200 | 9.0 | 1 read first | 990 | 1,209 | 18 | 1.6 |
| Jellyfin | 31 | 2,655 | 15.5 | 0 | 2,581 | 74 | 25 | 0.8 |
| Linux `defconfig` | 256 (141 + 114) | 94,467 | 1,064.7 | 1 read first | 8,739 | 85,727 | 1,243 | 144.1 |
| Linux `allmodconfig` | 1,532 (101 + 1,431) | 94,721 | 1,065.8 | 1 read first | 50,864 | 43,856 | 2,079 | 152.1 |
| FreeBSD kernel-toolchain | 380 | 112,219 | 962.2 | 0 | 4,901 | 107,318 | 1,472 | 60.7 |
| FreeBSD buildkernel | 145 | 99,594 | 881.0 | 5 read first | 7,303 | 92,150 | 3,146 | 118.7 |
| FreeBSD buildworld | 1,515 | 111,893 | 963.1 | 2 read first | 39,228 | 72,663 | 2,720 | 137.2 |

- No row ran out of store room: every drop was a file the build read before its push arrived
  (`read first`); none was `no room`. The largest pushes, about 1.06 GB for Linux and 0.96 GB for
  FreeBSD, stayed under the 2 GiB the store allows.
- TypeScript with npm (68 files), with Bun (169) and FreeBSD buildkernel (136) pushed files the
  agent neither stored nor dropped: the build ended while they were still on the way.
- Pushing everything removes most reads on demand in the smaller rows: curl, protobuf, Maven,
  JUnit 5 and Jellyfin wait 1.6 s or less serially and run within 1–15% of Local; Nushell waits
  6.9 s.
- Linux `defconfig`'s config step takes 141 s, against 10 s with the four patterns of
  push-uncapped. Its Kconfig reads still waited one round trip each, 1,080 waits for 129 s of
  serial wait: the push sends 1 GB in the walk's order, and the files the config step reads
  next are not ahead of the rest. `allmodconfig`'s config step takes 101 s for the same reason.
  make then finds what it reads pushed (114 s against 125 s).
- FreeBSD buildkernel still waits 118.7 s serially, 7.8 s of it on 82 directory requests at
  its start, before the walk reaches them.

### Smaller stores

A smaller store, set with `store_size` in the build host's entry of `config.toml`, with 3845882,
FreeBSD kernel-toolchain cold and then buildkernel (3845882 named the setting `store_mib`, in MiB):

| `store_size` | Row | total | pushed | stored | dropped | read | never read | evicted | serial wait |
|---:|---|---:|---:|---:|---|---:|---:|---:|---:|
| "1G" | kernel-toolchain | 445 | 109,662 | 109,658 (923 MB) | 4 read first | 2,340 | 107,318 | 0 | 259.1 |
| "1G" | buildkernel | 278 | 30,828 | 30,441 (254 MB) | 5 read first | 1,223 | 29,218 | 0 | 269.4 |
| "512M" | kernel-toolchain | 405 | 110,973 | 66,238 (520 MB) | 44,735 no room | 2,196 | 64,042 | 7,506 | 203.9 |
| "512M" | buildkernel | 153 | 79,873 | 59,418 (446 MB) | 2 read first, 20,383 no room | 4,566 | 54,852 | 19,291 | 135.9 |

The 1G runs were on a slower link (rates measured at start 543 and 443 kB/s, against 1.9
and 1.6 MB/s for the 512M runs).

## What would shorten it

These are in native-protocol's design and tasks, and none needs a kernel change:

1. Done for the config step by file push above (12 s against 214 s), with the files named in
   `.acola`. A reference
   scanner for Kconfig (task 7.6, predictive push) would need no `.acola`: when the client sends a Kconfig
   file, it parses its `source` lines and pushes the files they name, recursively. The whole
   Kconfig tree crosses the link in a few round trips and the bandwidth it needs, instead of
   ~3,500 round trips: the step would take seconds. Kconfig joins the languages task 7.6 already
   lists.
2. Trace replay (task 7.3): a repeated build pushes what the previous run read, in its order;
   the same gain without a scanner.
3. File contents with a new directory's listing: the walk now sends every listing ahead (7.8),
   which halved the step; file push (7.9) sends the contents. What is left of this item is
   sending small files with a listing without naming them in `.acola`.
4. The metadata cache (M2): directory listings kept on the builder between runs remove the
   listing round trip from later runs.

The `--stats` of the runs above confirm the round trips: with listings pushed, each Kconfig
file cost one round trip (1,756 reads, 207 s of stall); with their contents pushed too, 42 reads
are left (4.8 s). The next gain for Linux is in make (234 s over the WAN against 110 s over the
LAN for `defconfig`), for items 2 and 4.
