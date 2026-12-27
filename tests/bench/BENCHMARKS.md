# Benchmarks

Measured build times. Every row is a clean build from a fresh checkout using every CPU of the builder.
Download caches (registries, modules, ~/.m2, npm, NuGet) are warm, except Bun's, which every
Bun run empties; build caches (Go's build cache, Gradle's compiled caches) always start empty. The
Build cache column says whether the row's download cache was warm or cold, or "—" for a row
with neither cache. The method and the corpus are in
[native-protocol design.md D27](../../openspec/changes/native-protocol/design.md#d27-benchmark-corpus-and-smoke-suite);
the project pins are in [corpus.toml](corpus.toml). "…" is queued, "—" is not
run. Percentages compare with the Local column, the baseline (for a range, its midpoint). Measurements from 2026-12-04 to 2026-12-07.

## Machines and links

| Machine | CPU | Memory | OS | Disk |
|---|---|---|---|---|
| WAN client (Mac) | Intel Core i5-1038NG7 (4 cores, 8 threads, AES-NI) | 16 GiB | macOS 26.7, OpenSSH 10.5p1 with LibreSSL 3.3.6 | local SSD |
| LAN client (client VM) | 4 vCPUs (2 cores × 2 threads) on the builder's host | 8 GiB | Ubuntu 26.04.1, kernel 7.0, OpenSSH 10.2p1 with OpenSSL 3.5.5 | as the builder |
| Builder (builder VM) | 32 vCPUs (16 cores × 2 threads) of a 2 × Xeon Silver 4516Y+ host, pinned to whole cores on one NUMA node; AES-NI, VAES, AVX-512 | 64 GiB, 1 GiB hugepages on the same node | Ubuntu 26.04.1, kernel 7.0, OpenSSH 10.2p1 with OpenSSL 3.5.5 | 1 TB virtio-blk on an LVM thin pool on NVMe: 223K / 234K random 4 KiB read / write IOPS, 68 / 15 µs at depth 1, 1.9 / 3.3 GB/s sequential |

The VMs run on OpenShift Virtualization 4.22, with C6 off on their NUMA node's CPUs.

| Link | Path | Round trip | Throughput |
|---|---|---|---|
| WAN: Mac → builder | ssh through the cluster's API server (`virtctl ssh`) | 113 ms (median of 20 one-byte echoes) | … |
| LAN: client VM → builder | the cluster's pod network | 0.33 ms (median of 20 pings) | 3.1 GB/s (one TCP stream), 0.77 GB/s (ssh, aes128-gcm) |

## Conclusions

- Over the WAN, Linux's config step (`make defconfig` or `allmodconfig`) took ~400 s against
  7–9 s over the LAN: `conf` reads ~1,800 Kconfig files one after another, each a round trip.
  Pushing every directory listing halved it (209 s), and pushing the Kconfig files named in
  `.acola` as well takes it to 11–12 s.
- More jobs than CPUs do not help: `make -j64` takes as long as `-j32` over the WAN, because the
  compile is bound by the builder's CPUs, not by the link.

The analysis is in [linux-wan.md](linux-wan.md).

## Benchmark results

- **Local**: the tree on the builder's own disk, built there directly.
- **LAN reverse sshfs**: the tree on the client VM, built on the builder through the prototype
  (`sshfs/acola`).⁸
- **WAN reverse sshfs**: the tree on the Mac, built on the builder through the prototype.
- **LAN acola 26.12.0**⁸: the tree on the client VM, built on the builder through native acola,
  with release v26.12.0 as client and agent, and the
  v26.12.0 corpus: directory listings are pushed, and the Linux and FreeBSD rows push the files
  their `push_files` names (`**/Kconfig*`; `**/Makefile*` and `**/*.mk`).
- **WAN acola 26.12.0**: the tree on the Mac, built on the builder through native acola, with release v26.12.0 and its corpus as in LAN acola
  26.12.0; each row starts cold after `acola --forget` (`buildkernel` reuses `kernel-toolchain`'s).
- **LAN acola push-uncapped**: as LAN acola 26.12.0, with commit 3f2e4cc as client and agent (as
  WAN acola push-uncapped) and the corpus of 5e5e4b4: directory listings are pushed, and only the
  Linux and FreeBSD rows push files, with WAN acola push-uncapped's patterns. Each row starts
  cold after `acola --forget` (`buildkernel` reuses `kernel-toolchain`'s); push counts are in
  [linux-wan.md](linux-wan.md).
- **WAN acola push-uncapped**: as WAN acola 26.12.0, with commit 3f2e4cc (no cap on the
  pushed bytes, drops counted by reason; `--stats` and `--trace-out` on) and the presets of 5fcd114: Linux pushes `**/Kconfig*`,
  `include/**`, `**/Makefile*` and `arch/**/include/**`; FreeBSD pushes `**/Makefile*`, `**/*.mk`,
  `contrib/bmake/**`, `sys/sys/**` and `contrib/llvm-project/llvm/include/**`. Only the Linux
  and FreeBSD rows ran with it; the other rows come from de51453 (footnote 9).
- **WAN acola push-all**: as WAN acola push-uncapped, with release v26.12.1 as client and agent
  and the corpus of 526a806, with `push_files = "**/*"` on every row: the walk pushes every file
  of the tree up to 256 KiB that the build has not read yet. Pushes may fill the whole store, and
  a full store evicts unread pushed files first; the store was the default 4 GiB and no row
  evicted. Totals are each session's wall from `--stats`, rounded. Each row ran next to the same
  row with 3f2e4cc (pushes capped at half the store), on 2026-12-14; push counts and those pairs
  are in [linux-wan.md](linux-wan.md). git (Meson), Apache Maven and Linux `defconfig` are queued
  ("…"): their 3f2e4cc runs failed, and the pairs run again once the WAN link is back to its
  rate of that day. Containerization, added later, is queued too.
- **LAN acola 26.12.3**: as LAN acola 26.12.0, with release v26.12.3 as client and agent and
  the corpus of 6d71dbd: directory listings are pushed, and only the Linux and FreeBSD rows push
  files, with WAN acola push-uncapped's patterns. Over v26.12.1 it keeps OPEN and RELEASE in the
  kernel where it offers `NO_OPEN_SUPPORT` (change fuse-no-open), answers FLUSH with ENOSYS, and
  adds FUSE requests per opcode in `--stats` and the `fuse_queues` host setting (default 1); the
  `store_size` host setting (K, M, G, T; 3845882's `store_mib`) came with v26.12.1. FUSE over
  io_uring is compiled out, so the builder's `enable_uring=Y` has no effect. Each row starts
  cold after `acola --forget` (`buildkernel` reuses `kernel-toolchain`'s), on 2026-12-19.

|  | Version |
|---|---|
| LAN sshfs | sshfs 3.7.3 with libfuse 3.18.2<br>OpenSSH 10.2p1 `sftp-server` |
| WAN sshfs | sshfs 3.7.3 with libfuse 3.18.2<br>OpenSSH 10.5p1 `sftp-server` |
| Containerization | Swift 6.3.3 (swift.org's Ubuntu 24.04 build, through swiftly) with the Swift SDK `macosx`: MacOSX26.5.sdk and swift-6.3.3-RELEASE's macOS runtime; LLVM 21's `ld64.lld` |

The 26.12.0 columns ran after the builder's toolchain environment was rebuilt
(Python's `build` and `maturin` now come through uv); the Local column predates that, which is
why some of them are faster than Local.

| Project | Build | Build cache | Local | LAN reverse sshfs | WAN reverse sshfs | LAN acola 26.12.0 | WAN acola 26.12.0 | LAN acola push-uncapped | WAN acola push-uncapped | WAN acola push-all | LAN acola 26.12.3 |
|---|---|---|---|---|---|---|---|---|---|---|---|
| curl (v8.23.0) | configure, make | — | 23.4 s | 31.5 s (+35%) | 750.0 s (+3105%) | 24.4 s (+4%) | 74.0 s (+216%) | 24.6 s (+5%) | 75.0 s (+221%)⁹ | 26.0 s (+11%) | 26.1 s (+12%) |
| git (v2.56.1) | Meson, ninja | — | 6.6 s | 10.5 s (+59%) | — | 7.7 s (+17%) | 511.0 s (+7642%) | 6.8 s (+3%) | 55.0 s (+733%)⁹ | … | 7.2 s (+9%) |
| git (v2.56.1, release tarball) | Meson, ninja | — | 6.0 s | 7.9 s (+32%) | — | 6.3 s (+5%) | 35.0 s (+483%) | 6.4 s (+7%) | 43.0 s (+617%)⁹ | 10.0 s (+67%) | 6.6 s (+10%) |
| Protocol Buffers (v36.2) | CMake | — | 56.0 s | 78.6 s (+40%) | 1044.0 s (+1764%) | 57.6 s (+3%) | 65.0 s (+16%) | 57.5 s (+3%) | 65.0 s (+16%)⁹ | 58.0 s (+4%) | 58.4 s (+4%) |
| Nushell (v0.117.0) | Cargo | warm download | 183.4 s | 185.5 s (+1%) | 1887.0 s (+929%) | 128.4 s (-30%) | 312.0 s (+70%) | 128.7 s (-30%) | 334.0 s (+82%)⁹ | 131.0 s (-29%) | 130.8 s (-29%) |
| Prometheus (v3.16.0) | `go build` | warm download | 52.0 s | 55.3 s (+6%) | 1170.0 s (+2150%) | 54.9 s (+6%) | 281.0 s (+440%) | 52.0 s (+0%) | 149.0 s (+187%)⁹ | 58.0 s (+12%) | 51.8 s (+0%) |
| pydantic-core (v2.41.5) | maturin wheel | warm download | 104.8 s | 115.7 s (+10%) | 196.0 s (+87%) | 71.2 s (-32%) | 97.0 s (-7%) | 71.3 s (-32%) | 88.0 s (-16%)⁹ | 84.0 s (-20%) | 71.4 s (-32%) |
| TypeScript (v6.0.3) | npm, hereby | warm download | 18.5 s⁴ | 19.7 s (+6%)⁴ | 120.0 s (+549%) | 18.8 s (+2%)⁶ | 22.0 s (+19%) | 19.2 s (+4%) | 35.0 s (+89%)⁹ | 20.0 s (+8%) | 19.0 s (+3%) |
| TypeScript (v6.0.3) | Bun, hereby | cold | 15.4 s | 16.6 s (+8%) | 109.0 s (+608%) | 15.6 s (+1%) | 19.0 s (+23%) | 16.0 s (+4%) | 24.0 s (+56%)⁹ | 19.0 s (+23%) | 16.8 s (+9%) |
| Containerization (0.60.1), cross-built for macOS x86_64 | SwiftPM, Swift SDK `macosx` | warm download | 217.0 s | — | — | — | — | — | — | … | 233.7 s (+8%)¹⁰ |
| **No output dirs on the host** |  |  |  |  |  |  |  |  |  |  |  |
| Apache Maven (v3.10.2) | Maven, `-T 1C` | warm download | 23.4 s | ❌ failed¹ | — | 25.6 s (+9%)⁷ | 213.0 s (+810%)⁷ | 25.3 s (+8%)⁷ | 221.0 s (+844%)⁷,⁹ | … | 25.9 s (+11%) |
| JUnit 5 (v5.14.5) | Gradle, `--parallel` | warm download | 123.3 s | 141.1 s (+14%) | — | 124.7 s (+1%) | 270.0 s (+119%) | 124.8 s (+1%) | 251.0 s (+104%)⁹ | 125.0 s (+1%) | 126.1 s (+2%) |
| Jellyfin (v12.4) | .NET SDK 11 | warm download | 29.0 s⁵ | 41.3 s (+42%)⁵ | — | 30.2 s (+4%) | 60.0 s (+107%) | 29.7 s (+2%) | 59.0 s (+103%)⁹ | 31.0 s (+7%) | 29.2 s (+1%) |
| **Kernel/world** |  |  |  |  |  |  |  |  |  |  |  |
| Linux (v7.3.7) | `defconfig` | — | 105.2 s | 169.8 s (+61%)<br>9 + 161 | — | 116.1 s (+10%)<br>6 + 110 | 250.0 s (+138%)<br>15 + 235 | 116.6 s (+11%)<br>6 + 111 | 136.0 s (+29%)<br>10 + 125 | … | 108.4 s (+3%)<br>6 + 102 |
| Linux (v7.3.7) | `allmodconfig` | — | 1299.5 s | 2094.6 s (+61%)<br>8 + 2086 | — | 1436.3 s (+11%)<br>6 + 1431 | 1615.0 s (+24%)<br>13 + 1603 | 1435.5 s (+10%)<br>6 + 1429 | 1592.0 s (+23%)<br>64 + 1521 | 1656.0 s (+27%)<br>190 + 1466 | 1312.8 s (+1%)<br>6 + 1306 |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `kernel-toolchain` through `make.py`, objdir `obj-GENERIC` | — | 354.6 s | 365.6 s (+3%) | — | 357.6 s (+1%) | 454.0 s (+28%) | 357.9 s (+1%) | 386.0 s (+9%) | 410.0 s (+16%) | 356.4 s (+1%) |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `buildkernel` GENERIC through `make.py`, objdir `obj-GENERIC` | — | 96.6 s | ❌ failed² | — | 104.3 s (+8%) | 190.0 s (+97%) | 105.1 s (+9%) | 164.0 s (+70%) | 156.0 s (+61%) | 99.9 s (+3%) |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `buildworld` through `make.py`, objdir `obj-world` | — | 1419.5 s | ❌ failed³ | — | 1441.0 s (+2%) | 1783.0 s (+26%) | 1447.3 s (+2%) | 1710.0 s (+20%) | 1560.0 s (+10%) | 1424.9 s (+0%) |

Under each Linux time is its split into the config step (`make O=$obj defconfig` or
`allmodconfig`, which first builds kconfig's `conf`) and `make -j32`, as config + make in
seconds, each rounded. The splits come from file times in each run's output directory on the
builder: the config step ends at `include/config/auto.conf`'s mtime, and the run starts when the
clean step moved the previous output directory aside (to the second), or its total counted back
from the last file it wrote. Local's output directories were not kept, so its split is not known
without a new run.

Over the WAN, two pushes ahead of the build shorten the config step, measured cold after
`acola --forget` (config + make in seconds; details in [linux-wan.md](linux-wan.md)):

| Linux (v7.3.7), WAN | Commit | `defconfig` | `allmodconfig`, config step only |
|---|---|---|---|
| Neither push | 29051a0 | 440 + 234 | — |
| Directory listings (metadata breadth) | 29051a0 | 209 + 234 | 212 |
| Directory listings (metadata breadth) | 5c98cb0 | 219 + 252 | 214 |
| Listings and `push_files = ["**/Kconfig*"]` (file push) | 5c98cb0 | 11 + 234 | 12 |
| Listings and the four `push_files` patterns (push-uncapped) | 3f2e4cc | 10 + 125 | 64 (in the whole run) |

More jobs than CPUs do not hide the WAN's waits: `allmodconfig` over the WAN with `make -j64`
and acola PoC @ cab9733 took 402 + 1635 = 2037.0 s, against 416 + 1637 at
`-j32` with acola PoC @ 7cbc3a2 ([linux-wan.md](linux-wan.md)). The builder's memory in use peaked at 10.7 GiB (2.1 GiB idle); the load average
was 43 during make, with a peak of 56. The WAN's extra cost over the LAN is in the
single-threaded config step (about 395 s) and about 190 s in make.

git splits into `meson setup`, which also runs git's version script (`git describe --dirty`),
and the compile, as setup + compile in seconds. Setup ends at `build.ninja`'s mtime; each run's
start is its total counted back from the last file it wrote:

| git (v2.56.1) | Local | LAN reverse sshfs | WAN acola PoC |
|---|---|---|---|
| Meson, ninja | 2.9 + 3.7 | 6.4 + 4.1 | 623.2 + 3.8 |
| Meson, ninja, release tarball | 2.4 + 3.6 | 3.8 + 4.1 | 13.8 + 27.2 |

Over the WAN, almost all of setup is git's version script: `git describe --dirty` refreshes the
index and reads every tracked file again, one round trip at a time. Both links read the same
~5,000 files (70 MB); over the WAN (110 ms) `--stats` counts a data stall of 609 s, about
5,000 × 110 ms, while the compile then finds the files cached (3.8 s, as over the LAN). The
index was written on the client, and its inode, device and ctime fields do not match the
builder's, so every file looks changed. Once a run had written the builder's index back to the
client, the next read 1,413 files (46.8 MB) instead of ~5,000 (footnote 9).
`core.checkStat=minimal` with `core.trustctime=false` compares only mtime, size and mode, which
acola keeps.
The release tarball has no `.git`: its version comes from the `version` file, so its setup runs
no git. The build then reads 1,350 files (32.6 MB) instead of ~5,000, and setup over the WAN
takes 13.8 s instead of 623.2 s. Its compile over the WAN takes 27.2 s against 3.8 s, because
the sources are now read during the compile instead of during `git describe`.

`make.py` builds its own bmake in each objdir, so `buildworld` (in `obj-world`) and
`kernel-toolchain` (in `obj-GENERIC`) each include that bootstrap; `buildkernel` reuses
`obj-GENERIC`'s.

WAN reverse sshfs is skipped ("—") for git and from Apache Maven onward: at 20 to 30 times
Local on the rows before them, the rest would have taken days.

In the remote columns, output directories in `.acola` keep build outputs and installed
packages on the builder's disk: `node_modules/` and `built/` for TypeScript.

The rows under "No output dirs on the host" ran without them, so everything they wrote crossed
the link back to the client. What each writes, from a Local build's tree on the builder
(`git clean -ndx` and `du`); the corpus now lists these directories for the next runs:

| Project | Output directories | Count | Size |
|---|---|---:|---:|
| Apache Maven | `target/` at the root and in each module | 16 | 31 MiB |
| JUnit 5 | `build/` in each project; `.gradle/` and `.kotlin/` in each of the 3 Gradle builds (the root, `gradle/base`, `gradle/plugins`) | 36 | 110 MiB |
| Jellyfin | `bin/` and `obj/` beside each `.csproj` (41 of 43 projects build; `bin/` holds a copy of every dependency) | 82 | 5.6 GiB |

1. apache-rat failed `maven-settings` with 4 unapproved files in its `target/`: `.plxarc`,
   `checkstyle-cachefile`, `checkstyle-result.xml` and `spotless-index`. A local build passes.
   `.git` and `.gitignore` (`**/target/**`) are visible on the build host, so the cause is not
   known.
2. clang could not open headers in the tree over sshfs ("Operation not permitted", e.g.
   `sys/vm/uma_align_mask.h`, `sys/sys/_task.h`) under the 32-job build, after 20.4 s. The first
   attempt failed earlier, in `make.py`'s bmake bootstrap, because the prototype ran builds with
   SIGINT ignored (fixed in e3f25a3).
3. bmake stopped in the `libraries` stage of `buildworld` after 502.8 s. The next run overwrote
   the log before the error line was read, so the cause is not known.
4. The median of 3 runs on 2026-12-05, one column after the other in each round: Local
   18.3–18.5 s, LAN reverse sshfs 19.6–19.9 s. Single runs on 2026-12-04 took 21.7 s and 19.7 s.
5. The clean step now stops .NET's build servers (MSBuild nodes and the compiler server), which
   earlier runs found still running from the previous build. LAN: the median of 3 runs on
   2026-12-05, one column after the other in each round: Local 28.2–31.0 s, LAN reverse sshfs
   39.8–44.0 s. With warm build servers, Local took 9.1–9.8 s and LAN reverse sshfs 39.8 s.
6. The first run took 6.0 s: hereby skipped its type-check steps (`build-tsc` and the others,
   13 s in the other runs). A second run, the one shown, did not skip them.
7. apache-rat counted the tree's `.acola` as an unapproved file; the corpus now excludes it
   (`-Drat.InputExcludeFile`). These columns ran with Maven's, JUnit 5's and Jellyfin's output
   directories on the host.
8. Run from an earlier client VM of the same size on the builder's host, linked to the builder by
   an SR-IOV VF (0.077 ms idle by ping; 4.8 GB/s for one TCP stream, 0.78 GB/s over ssh).
9. Ran with commit de51453 (the push-hints change) and its corpus, which names no `push_files`
   for these rows: they push only directory listings, and the cap 3f2e4cc removed applies only
   to file pushes. git (Meson) was not cold: the run before it had written the builder's
   `.git/index` back to the client, so `git describe --dirty` read 1,413 files (46.8 MB) instead
   of 4,946 (67.9 MB).
10. `acola --forget` drops the builder's `.build` too, so SwiftPM refills its 30 dependency
    checkouts from its own cache on the builder within the timed build. A run without the
    forget, after the warm-up, took 218.4 s (+1%).

## Build hosts with 16 CPUs

The corpus on three build hosts of 16 vCPUs each, measured from 2026-12-18 to 2026-12-20, with
each row cold after `acola --forget` (`buildkernel` reuses `kernel-toolchain`'s). Percentages
compare with the Linux host's Local column; Linux splits as above.

- **Linux**: 16 vCPUs (16 cores, one thread each) of a Xeon (Granite Rapids) host, one NUMA node;
  AES-NI, VAES, AVX-512; 31 GiB; Ubuntu 26.04.1, kernel 7.0, `enable_uring=Y`; 1 TB virtio-blk. Its
  toolchains are the first builder's, except that Java 21 comes through `JAVA_HOME` (the host's
  default is 25) and Maven is 3.9.16 (3.9.12 on the first builder). **Local** builds on its own
  disk; **LAN acola 26.12.3** from the client VM above, with release v26.12.3 as client and agent
  and the corpus of 6d71dbd.
- **FreeBSD**: the same kind of VM (16 vCPUs of a Granite Rapids host, 31 GiB), FreeBSD
  15.2-RELEASE, 483 GB disk. Toolchains from packages (Java 21, Node 24.24.0, Python 3.11, CMake
  3.31, Meson 1.12) and in `~/.acola/env` (Rust, Go, Maven 3.9.16). The FreeBSD rows build
  natively with `make` instead of `make.py`; Containerization cross-builds with the `swift6`
  package (Swift 6.4.0). The client, the agent and the corpus are those of the macOS column.
- **macOS**: a macOS 26 VM, 16 vCPUs (Skylake), 32 GiB, 500 GB disk; Command Line Tools 26.6
  (Apple clang 21, Swift 6.3.3), and in `~/.acola/env`: Rust, Go, Java 21, Maven 3.9.16, Node
  24.11.1, Bun 1.4.5, .NET SDK 11.0.101, Python 3.9 (the system's) with Meson, CMake and maturin,
  curl's autotools, OpenSSL 3.5.4 and libpsl 0.21.5, built from source; from MacPorts, LLVM 21.1.8
  (`make.py`'s cross compiler) and xz.
- **LAN acola 26.12.4** (FreeBSD and macOS): the tree on a client VM on the same pod network,
  with release v26.12.4 as client and agent and the corpus of this commit's `corpus.toml`, whose
  `_freebsd` and `_darwin` fields adapt rows to the host.

| Project | Build | Linux: Local | Linux: LAN acola 26.12.3 | FreeBSD: LAN acola 26.12.4 | macOS: LAN acola 26.12.4 |
|---|---|---|---|---|---|
| curl (v8.23.0) | configure, make | 30.0 s | 38.3 s (+28%) | 26.3 s (-12%) | 80.4 s (+168%) |
| git (v2.56.1) | Meson, ninja | 8.8 s | 13.5 s (+53%) | 14.5 s (+65%) | 53.5 s (+508%) |
| git (v2.56.1, release tarball) | Meson, ninja | 8.4 s | 10.2 s (+21%) | 10.9 s (+30%) | 48.4 s (+476%) |
| Protocol Buffers (v36.2) | CMake | 72.5 s | 90.0 s (+24%) | 73.6 s (+2%) | 94.3 s (+30%) |
| Nushell (v0.117.0) | Cargo | 150.9 s | 176.1 s (+17%) | 157.4 s (+4%) | 247.1 s (+64%) |
| Prometheus (v3.16.0) | `go build` | 71.2 s | 97.9 s (+38%) | 108.3 s (+52%) | 115.8 s (+63%) |
| pydantic-core (v2.41.5) | maturin wheel | 61.9 s | 81.8 s (+32%) | 82.1 s (+33%) | 105.4 s (+70%) |
| TypeScript (v6.0.3) | npm, hereby | 20.5 s | 22.9 s (+12%) | 22.5 s (+10%) | 33.0 s (+61%) |
| TypeScript (v6.0.3) | Bun, hereby | 17.8 s | 19.5 s (+10%) | 15.0 s (-16%)¹ | 31.0 s (+74%) |
| Containerization (0.60.1), cross-built for macOS x86_64 | SwiftPM, Swift SDK `macosx` | 263.1 s | 265.9 s (+1%) | 264.7 s (+1%)⁶ | 338.0 s (+28%)⁵ |
| Apache Maven (v3.10.2) | Maven, `-T 1C` | 30.1 s | 37.4 s (+24%) | 25.2 s (-16%) | 46.3 s (+54%) |
| JUnit 5 (v5.14.5) | Gradle, `--parallel` | 138.6 s | 144.9 s (+5%) | 111.3 s (-20%)² | 202.6 s (+46%) |
| Jellyfin (v12.4) | .NET SDK 11 | 40.1 s | 44.3 s (+10%) | —³ | 77.7 s (+94%) |
| Linux (v7.3.7) | `defconfig` | 167.5 s<br>9 + 159 | 166.6 s (-1%)<br>8 + 159 | —⁴ | —⁴ |
| Linux (v7.3.7) | `allmodconfig` | 2495.2 s<br>9 + 2486 | 2323.3 s (-7%)<br>9 + 2314 | —⁴ | —⁴ |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `kernel-toolchain` through `make.py`, objdir `obj-GENERIC` | 496.9 s | 511.1 s (+3%) | 666.6 s (+34%) | 588.7 s (+18%)⁷ |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `buildkernel` GENERIC through `make.py`, objdir `obj-GENERIC` | 152.3 s | 146.4 s (-4%) | 139.0 s (-9%) | 342.7 s (+125%)⁷ |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `buildworld` through `make.py`, objdir `obj-world` | 2151.6 s | 2183.9 s (+2%) | 2022.3 s (-6%) | 3509.7 s (+63%)⁷ |

1. With Bun's FreeBSD build 1.4.5 and `bun install --ignore-scripts`, as the row now runs: dprint's
   postinstall has no FreeBSD binary. The other columns ran that postinstall.
2. With `patches/junit5-kotlin-2.2.21.patch`: Kotlin 2.2.21 (2.1.21 stops on an unknown host OS),
   language and API version 1.8, and the ported JDK 8. A different workload from the other columns.
3. FreeBSD's .NET port is SDK 9; the row needs SDK 11.
4. Linux builds only on a Linux host.
5. Built natively for macOS with the host's Swift 6.3.3, not cross-built.
6. With the native build system (SwiftPM 6.4's default finds no `macosx` platform), swift-crypto's
   FreeBSD switch to its BoringSSL build turned off, and LLVM 21's `ld64.lld` and `dsymutil`.
7. With MacPorts' stock LLVM 21 as cross compiler, as Linux uses Ubuntu's (the clang of swift.org's
   Swift 6.4.0 toolchain stops on iwlwifi's `__typeof__` of a `__counted_by` array), and
   `patches/freebsd-libcrypto-bootstrap.patch`.

## FUSE requests

OPEN and RELEASE kept in the kernel (change fuse-no-open) against the build before it (FLUSH off),
one queue, warm, `make -j32`, over the LAN, base commit b032c73 against b21b601, 2026-12-15, runs
alternating; queue log `q47-fuse-no-open-1.5`. The new build ran without io_uring, as released
agents now do, except `allmodconfig`, which ran only with it (on `defconfig` and curl the walls
match either way). Earlier FUSE measurements: [fuse-requests.md](fuse-requests.md).

| Project | Build | Wall | FUSE requests | Agent CPU |
|---|---|---|---:|---:|
| Linux `defconfig` | base | 116.1, 116.3, 116.8 s | 9.0M | 32–33% |
| Linux `defconfig` | fuse-no-open | 109.9, 111.0, 110.4 s | 48k | 2% |
| Linux `allmodconfig` | base | 1460.7, 1465.6 s | 114M | 33% |
| Linux `allmodconfig` | fuse-no-open, io_uring | 1365.0, 1367.3 s | 0.30–0.32M | 2% |
| curl | base | 24.6, 24.9, 25.0 s | 100k | 0% |
| curl | fuse-no-open | 24.6, 24.6, 24.8 s | 4.6k | 0% |

## Large and small reads on one link

Paced large reads and connections of each session's own (change separate-flows) against 26.12.6,
2026-12-25. The bulk is a command that reads one large file from the client's tree, or writes one
result; the small reads are 4 KiB files read one after another by other sessions of the same
client. "Beside" columns count the reads issued while the bulk ran. 1 and 2 lanes: the data
connections of a session, 2 by default. Medians (range where it is wide).

Client VM → builder VM over a link shaped to 100 ms and 48 Mbit/s each way, no random loss; 150 MB of
bulk, 3 rounds; commits e716857 (1 lane) and a30542e (2 lanes):

| Load | Figure | 26.12.6 | 1 lane | 2 lanes |
|---|---|---|---|---|
| small reads alone | p95 wait | 101 ms | 101 ms | 101 ms |
| a large read alone | rate | 5.60 MB/s | 5.53 MB/s | 5.21 MB/s |
| a large read, one session of small reads | p95 wait beside it | 356–367 ms | 109 ms | 124 ms (121–184) |
| the same | the large read's rate | 5.61 MB/s | 5.36 MB/s | 5.34 MB/s |
| a large read, two sessions of small reads | p95 wait beside it | 356 ms | 110 ms | 121 ms (117–166) |
| a 150 MB result, two sessions of small reads | p95 wait beside it | 111 ms | 110 ms | 115 ms |
| the same | copy-back | 27.8 s | 27.6 s | 28.5 s |

Mac on Wi-Fi → a general Linux build host through a port-forward, 127 ms round trip; 40 MB of bulk, 8
rounds in rotating order; commit a30542e with `--lanes 1` and 2, and 26.12.6's client, all against
a30542e's agent:

| Load | Figure | 26.12.6 | 1 lane | 2 lanes |
|---|---|---|---|---|
| a large read alone | rate | 4.7 MB/s (3.4–11.4) | 5.7 MB/s (4.4–7.7) | 6.6 MB/s (2.6–8.5) |
| a large read, one session of small reads | the large read's rate | 3.8 MB/s (2.9–8.3) | 6.6 MB/s (5.1–7.9) | 7.3 MB/s (6.1–9.1) |
| the same | p50 wait beside it | 311 ms | 128 ms | 128 ms |
| the same | p95 wait beside it | 383 ms (279–542) | 135 ms (130–143) | 147 ms (134–268) |

Three sessions at once, 26.12.7 (2 lanes), 2026-12-27: Mac on a slow wireless link → a general Linux
build host through a port-forward, 115 ms round trip (134 ms in round 1); 600 small reads per session,
40 MB of bulk. Rounds during which another build used the link were repeated. Waits are medians (range)
over the sessions of small reads; the serial wait is against one session alone in the same round.

| Load | Rounds | p95 wait, whole session | p95 wait beside the bulk | Serial wait / alone | Bulk rate |
|---|---|---|---|---|---|
| one session of small reads | 5 | 129 ms (121–194) | – | 1 | – |
| three sessions of small reads | 4 | 127 ms (120–137) | – | 0.98 (0.88–0.99) | – |
| a large read, two sessions of small reads | 3 | 130 ms (123–154) | 158 ms (125–171) | 1.00 (0.88–1.09) | 1.9 MB/s (0.5–2.9) |
| a 40 MB result, two sessions of small reads | 4 | 200 ms (157–223) | 366 ms (178–443) | 1.06 (0.90–1.18) | 3.3 MB/s (2.2–5.1) |

## Delta copy-back

Results that replace a file the client has come back as deltas (change delta-copy-back), against
26.12.6, 2026-12-25: Nushell (the corpus's pin) with its `target/` in the client's tree and
`incremental/` kept on the host, rebuilt after one changed line in `crates/nu-engine/src/env.rs`.
Overlay mode, client VM → builder VM over a link shaped to 100 ms and 48 Mbit/s each way; medians
(ranges) of 3 rounds in rotating order, commit c5f0b60. The client's files matched the host's in every
run. Bytes are counted before compression.

| Build | Figure | 26.12.6 | delta-copy-back |
|---|---|---|---|
| dev | copy-back | 74.1 s (74.0–74.1) | 13.2 s (12.9–14.8) |
| dev | wall | 718.0 s (717.1–718.6) | 656.0 s (655.6–659.2) |
| dev | result bytes received | 2335.5 MB | 9.3 MB (9.3–20.7) |
| release | copy-back | 15.4 s | 3.7 s (3.7–5.7) |
| release | wall | 650.4 s (650.3–651.7) | 638.9 s (637.1–640.5) |
| release | result bytes received | 320.7 MB | 14.0 MB (10.7–43.8) |

## Building a commit with `--git`

The build host fetches the commit itself (change git-source), against the same commits from a full
clone on the client, 26.12.7, 2026-12-25: Nushell from its public repository, `cargo build --release
--locked`, `target/` kept on the host, crates downloaded beforehand. Client VM → builder VM over a link
shaped to 100 ms and 48 Mbit/s each way; the host's own link to the repository's server is not shaped.
Medians (ranges) of 3 rounds in alternating order, each from no state of the tree or the repository on
the host. Bytes are over the client's link: `--stats` counts them before compression, the interface
counters after it and with ssh.

| Build | Figure | Local clone | `--git` |
|---|---|---|---|
| first (0.117.0's parent commit) | wall | 294.4 s (289.9–329.9) | 131.5 s (131.1–131.6) |
| | `--stats` sent / received | 29.6 MB / 108 kB | 10 kB / 22 kB |
| | interface sent / received | 32.0 MB / 1.9 MB | 190 kB / 227 kB |
| | host's fetch | – | 5.9 MB in 1.1 s |
| no-op (same commit) | wall | 356.2 s (327.5–358.3) | 54.5 s (54.4–54.5) |
| | `--stats` sent / received | 29.6 MB / 86 kB | 3 kB / 0.5 kB |
| | interface sent / received | 31.9 MB / 1.7 MB | 62 kB / 63 kB |
| | host's fetch | – | none |
| step (0.117.0, 2 files) | wall | 299.3 s (296.2–300.2) | 86.3 s (86.2–86.4) |
| | `--stats` sent / received | 28.3 MB / 88 kB | 5 kB / 3 kB |
| | interface sent / received | 30.5 MB / 1.8 MB | 89 kB / 93 kB |
| | host's fetch | – | 84 kB in 0.2 s |

Both sides compiled the same number of crates: 592, 2 and 35. The no-op compiles `nu-cmd-lang` and
`nu` again on both sides.
