# Benchmarks

Measured build times. Every row is a clean build from a fresh checkout using every CPU of the builder.
Download caches (registries, modules, ~/.m2, npm, NuGet) are warm, except Bun's, which every
Bun run empties; build caches (Go's build cache, Gradle's compiled caches) always start empty. The
Build cache column says whether the row's download cache was warm or cold, or "—" for a row
with neither cache. The method and the corpus are in
[native-protocol design.md D27](../../openspec/changes/native-protocol/design.md#d27-benchmark-corpus-and-smoke-suite);
the project pins are in [corpus.toml](corpus.toml). "…" is queued, "—" is not
run. Percentages compare with the Local column, the baseline (for a range, its midpoint). ❓ marks an acola time slower than reverse sshfs over the same link. Measurements from 2026-12-04 to 2026-12-07.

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

- **Mac**: the tree on the WAN client (Mac), built there directly, for comparison.
- **Local**: the tree on the builder's own disk, built there directly.
- **LAN reverse sshfs**: the tree on the client VM, built on the builder through the prototype
  (`sshfs/acola`).⁸
- **WAN reverse sshfs**: the tree on the Mac, built on the builder through the prototype.
- **LAN acola rc0**: the tree on the client VM, built on the builder through native acola, with
  release v26.12.0-rc0 as client and agent; rc0 pushes neither listings nor files.
- **WAN acola PoC (~rc0)**: the tree on the Mac, built on the builder through native acola.
- **LAN acola 26.12.0**⁸: as LAN acola rc0, with release v26.12.0 as client and agent, and the
  v26.12.0 corpus: directory listings are pushed, and the Linux and FreeBSD rows push the files
  their `push_files` names (`**/Kconfig*`; `**/Makefile*` and `**/*.mk`).
- **WAN acola 26.12.0**: as WAN acola PoC (~rc0), with release v26.12.0 and its corpus as in LAN acola
  26.12.0; each row starts cold after `acola --forget` (`buildkernel` reuses `kernel-toolchain`'s).
- **WAN acola push-hints**: as WAN acola 26.12.0, with commit de51453 (the push-hints change,
  `--stats` and `--trace-out` on) and main's corpus. Linux pushes `**/Kconfig*`; FreeBSD pushes
  the files the push hints of a run without `push_files` named: `contrib/bmake/**`,
  `contrib/llvm-project/llvm/include/**`, `…/llvm/lib/Transforms/**`, `…/llvm/lib/CodeGen/**`,
  `**/X86*`, `**/module*`, `sys/sys/**`, `**/net*` and `**/*.mk`. The waits left and the hints
  for each row are in [linux-wan.md](linux-wan.md).
- **LAN acola push-uncapped**: as LAN acola rc0, with commit 3f2e4cc as client and agent (as
  WAN acola push-uncapped) and the corpus of 5e5e4b4: directory listings are pushed, and only the
  Linux and FreeBSD rows push files, with WAN acola push-uncapped's patterns. Each row starts
  cold after `acola --forget` (`buildkernel` reuses `kernel-toolchain`'s); push counts are in
  [linux-wan.md](linux-wan.md).
- **WAN acola push-uncapped**: as WAN acola push-hints, with commit 3f2e4cc (no cap on the
  pushed bytes, drops counted by reason) and the presets of 5fcd114: Linux pushes `**/Kconfig*`,
  `include/**`, `**/Makefile*` and `arch/**/include/**`; FreeBSD pushes `**/Makefile*`, `**/*.mk`,
  `contrib/bmake/**`, `sys/sys/**` and `contrib/llvm-project/llvm/include/**`. Only the Linux
  and FreeBSD rows ran; details in [linux-wan.md](linux-wan.md).
- **WAN acola push-all**: as WAN acola push-uncapped (3f2e4cc, the corpus of 526a806), with
  `push_files = "**/*"` on every row: the walk pushes every file of the tree up to 256 KiB that
  the build has not read yet. The agent's store was the default 4 GiB, so pushes could take up to
  2 GiB; no row ran out of room. Push counts are in [linux-wan.md](linux-wan.md).
- **WAN acola store-size**: as WAN acola push-all, with commit 3845882 as client and agent:
  pushes may fill the whole store, and a full store evicts unread pushed files first. The store
  was the default 4 GiB; no row evicted. Each row ran right after or before the same row with
  3f2e4cc, alternating the order; push counts and those pairs are in [linux-wan.md](linux-wan.md).

|  | Version |
|---|---|
| LAN sshfs | sshfs 3.7.3 with libfuse 3.18.2<br>OpenSSH 10.2p1 `sftp-server` |
| WAN sshfs | sshfs 3.7.3 with libfuse 3.18.2<br>OpenSSH 10.5p1 `sftp-server` |
| acola PoC | @ 7cbc3a2, 2026-12-04<br>@ 1a17134, 2026-12-05: LAN JUnit 5, Jellyfin and TypeScript with npm<br>@ 3bcc827, 2026-12-05: WAN Apache Maven, JUnit 5 and Jellyfin<br>@ cab9733, 2026-12-06: git |

These commits precede release v26.12.0-rc0, which contains them all. The 26.12.0 and rc0
columns ran on 2026-12-06 and 2026-12-07, after the builder's toolchain environment was rebuilt
(Python's `build` and `maturin` now come through uv); the Local column predates that, which is
why some of them are faster than Local.

| Project | Build | Build cache | Mac | Local | LAN reverse sshfs | WAN reverse sshfs | LAN acola rc0 | WAN acola PoC (~rc0) | LAN acola 26.12.0 | WAN acola 26.12.0 | WAN acola push-hints | LAN acola push-uncapped | WAN acola push-uncapped | WAN acola push-all | WAN acola store-size |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| acola PoC (its Cargo workspace) | `cargo build --release` | warm download | 96.8 s | 33.2 s | 34.1 s (+3%) | 54.0 s (+63%) | 26.4 s (-20%) | 38.0 s (+14%) | 26.5 s (-20%) | 28.0 s (-16%) | 29.0 s (-13%) | 26.4 s (-20%) | — | 27.0 s (-19%) | 27.0 s (-19%) |
| curl (v8.23.0) | configure, make | — | — | 23.4 s | 31.5 s (+35%) | 750.0 s (+3105%) | 24.5 s (+5%) | 76.0 s (+225%) | 24.4 s (+4%) | 74.0 s (+216%) | 75.0 s (+221%) | 24.6 s (+5%) | — | 26.0 s (+11%) | 26.0 s (+11%) |
| git (v2.56.1) | Meson, ninja | — | — | 6.6 s | 10.5 s (+59%) | — | 8.7 s (+32%) | 627.0 s (+9400%) | 7.7 s (+17%) | 511.0 s (+7642%) | 55.0 s (+733%)⁹ | 6.8 s (+3%) | — | 17.0 s (+158%) | 14.0 s (+112%) |
| git (v2.56.1, release tarball) | Meson, ninja | — | — | 6.0 s | 7.9 s (+32%) | — | 6.4 s (+7%) | 41.0 s (+583%) | 6.3 s (+5%) | 35.0 s (+483%) | 43.0 s (+617%) | 6.4 s (+7%) | — | 11.0 s (+83%) | 11.0 s (+83%) |
| Protocol Buffers (v36.2) | CMake | — | — | 56.0 s | 78.6 s (+40%) | 1044.0 s (+1764%) | 57.1 s (+2%) | 72.0 s (+29%) | 57.6 s (+3%) | 65.0 s (+16%) | 65.0 s (+16%) | 57.5 s (+3%) | — | 59.0 s (+5%) | 58.0 s (+4%) |
| Nushell (v0.117.0) | Cargo | warm download | — | 183.4 s | 185.5 s (+1%) | 1887.0 s (+929%) | 128.1 s (-30%) | 404.0 s (+120%) | 128.4 s (-30%) | 312.0 s (+70%) | 334.0 s (+82%) | 128.7 s (-30%) | — | 132.0 s (-28%) | 130.0 s (-29%) |
| Prometheus (v3.16.0) | `go build` | warm download | — | 52.0 s | 55.3 s (+6%) | 1170.0 s (+2150%) | ❓ 56.3 s (+8%) | 296.0 s (+469%) | 54.9 s (+6%) | 281.0 s (+440%) | 149.0 s (+187%) | 52.0 s (+0%) | — | 66.0 s (+27%) | 61.0 s (+17%) |
| pydantic-core (v2.41.5) | maturin wheel | warm download | — | 104.8 s | 115.7 s (+10%) | 196.0 s (+87%) | 71.3 s (-32%) | 132.0 s (+26%) | 71.2 s (-32%) | 97.0 s (-7%) | 88.0 s (-16%) | 71.3 s (-32%) | — | 74.0 s (-29%) | 73.0 s (-30%) |
| TypeScript (v6.0.3) | npm, hereby | warm download | — | 18.5 s⁴ | 19.7 s (+6%)⁴ | 120.0 s (+549%) | 18.7 s (+1%) | 24.0 s (+30%) | 18.8 s (+2%)⁶ | 22.0 s (+19%) | 35.0 s (+89%) | 19.2 s (+4%) | — | 21.0 s (+14%) | 21.0 s (+14%) |
| TypeScript (v6.0.3) | Bun, hereby | cold | — | 15.4 s | 16.6 s (+8%) | 109.0 s (+608%) | 15.7 s (+2%) | 22.0 s (+43%) | 15.6 s (+1%) | 19.0 s (+23%) | 24.0 s (+56%) | 16.0 s (+4%) | — | 19.0 s (+23%) | 20.0 s (+30%) |
| **No output dirs on the host** |  |  |  |  |  |  |  |  |  |  |  |  |  |  |  |
| Apache Maven (v3.10.2) | Maven, `-T 1C` | warm download | — | 23.4 s | ❌ failed¹ | — | 25.9 s (+11%)⁷ | 430.0 s (+1738%) | 25.6 s (+9%)⁷ | 213.0 s (+810%)⁷ | 221.0 s (+844%)⁷ | 25.3 s (+8%)⁷ | — | 27.0 s (+15%)⁷ | 28.0 s (+20%)⁷ |
| JUnit 5 (v5.14.5) | Gradle, `--parallel` | warm download | — | 123.3 s | 141.1 s (+14%) | — | 123.9 s (+0%) | 287.0 s (+133%) | 124.7 s (+1%) | 270.0 s (+119%) | 251.0 s (+104%) | 124.8 s (+1%) | — | 125.0 s (+1%) | 129.0 s (+5%) |
| Jellyfin (v12.4) | .NET SDK 11 | warm download | — | 29.0 s⁵ | 41.3 s (+42%)⁵ | — | 29.2 s (+1%) | 493.0 s (+1600%)⁵ | 30.2 s (+4%) | 60.0 s (+107%) | 59.0 s (+103%) | 29.7 s (+2%) | — | 31.0 s (+7%) | 31.0 s (+7%) |
| **Kernel/world** |  |  |  |  |  |  |  |  |  |  |  |  |  |  |  |
| Linux (v7.3.7) | `defconfig` | — | — | 105.2 s | 169.8 s (+61%)<br>9 + 161 | — | 118.0 s (+12%)<br>7 + 111 | 630.0 s (+499%)<br>398 + 232 | 116.1 s (+10%)<br>6 + 110 | 250.0 s (+138%)<br>15 + 235 | 261.0 s (+148%)<br>15 + 245 | 116.6 s (+11%)<br>6 + 111 | 136.0 s (+29%)<br>10 + 125 | 256.0 s (+143%)<br>141 + 114 | 260.0 s (+147%)<br>143 + 116 |
| Linux (v7.3.7) | `allmodconfig` | — | — | 1299.5 s | 2094.6 s (+61%)<br>8 + 2086 | — | 1452.4 s (+12%)<br>7 + 1446 | 2053.0 s (+58%)<br>416 + 1637 | 1436.3 s (+11%)<br>6 + 1431 | 1615.0 s (+24%)<br>13 + 1603 | 1660.0 s (+28%)<br>16 + 1641 | 1435.5 s (+10%)<br>6 + 1429 | 1592.0 s (+23%)<br>64 + 1521 | 1532.0 s (+18%)<br>101 + 1431 | 1605.0 s (+24%)<br>168 + 1436 |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `kernel-toolchain` through `make.py`, objdir `obj-GENERIC` | — | — | 354.6 s | 365.6 s (+3%) | — | 358.9 s (+1%) | 545.0 s (+54%) | 357.6 s (+1%) | 454.0 s (+28%) | 411.0 s (+16%) | 357.9 s (+1%) | 386.0 s (+9%) | 380.0 s (+7%) | 387.0 s (+9%) |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `buildkernel` GENERIC through `make.py`, objdir `obj-GENERIC` | — | — | 96.6 s | ❌ failed² | — | 106.8 s (+11%) | 637.0 s (+559%) | 104.3 s (+8%) | 190.0 s (+97%) | 188.0 s (+95%) | 105.1 s (+9%) | 164.0 s (+70%) | 145.0 s (+50%) | 163.0 s (+69%) |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `buildworld` through `make.py`, objdir `obj-world` | — | — | 1419.5 s | ❌ failed³ | — | 1447.6 s (+2%) | 2011.0 s (+42%) | 1441.0 s (+2%) | 1783.0 s (+26%) | 1658.0 s (+17%) | 1447.3 s (+2%) | 1710.0 s (+20%) | 1515.0 s (+7%) | 1536.0 s (+8%) |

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
| Listings and `push_files = ["**/Kconfig*"]` (push-hints) | de51453 | 15 + 245 | 16 (in the whole run) |
| Listings and the four `push_files` patterns (push-uncapped) | 3f2e4cc | 10 + 125 | 64 (in the whole run) |

The FreeBSD rows with `push_files` are in the main table's WAN acola push-hints column.

More jobs than CPUs do not hide the WAN's waits: `allmodconfig` over the WAN with `make -j64`
and acola PoC @ cab9733 took 402 + 1635 = 2037.0 s, against 416 + 1637 at
`-j32` above. The builder's memory in use peaked at 10.7 GiB (2.1 GiB idle); the load average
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
client, the next read 1,413 files instead of ~5,000 (footnote 9).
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

In the remote columns, `output_dirs` in `.acola` keeps build outputs and installed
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
   39.8–44.0 s. WAN: one
   run with acola PoC @ 3bcc827, of which dotnet reported 108.6 s; single runs with earlier
   builds took 473.0 s (Mac client @ 7cbc3a2, agent @ 1a17134; dotnet 102.9 s) and 1163.0 s
   (8f64023; dotnet 118.1 s). With warm build servers, Local took 9.1–9.8 s, LAN reverse sshfs
   39.8 s, and acola PoC 427.0 s over the WAN.
6. The first run took 6.0 s: hereby skipped its type-check steps (`build-tsc` and the others,
   13 s in the other runs). A second run, the one shown, did not skip them.
7. apache-rat counted the tree's `.acola` as an unapproved file; the corpus now excludes it
   (`-Drat.InputExcludeFile`). These columns ran with Maven's, JUnit 5's and Jellyfin's output
   directories on the host.
8. Run from an earlier client VM of the same size on the builder's host, linked to the builder by
   an SR-IOV VF (0.077 ms idle by ping; 4.8 GB/s for one TCP stream, 0.78 GB/s over ssh).
9. Not cold: the WAN acola 26.12.0 run's `git describe --dirty` refreshed `.git/index` on the
   builder and wrote it back to the client's tree. With the builder's stat fields in the index,
   `git describe` no longer reads every tracked file again: this run read 1,413 files (46.8 MB)
   against 4,946 (67.9 MB). That confirms the index as the cause of the slow setup below.

## FUSE requests

FUSE requests that reached the agent per corpus build over the LAN, from `--stats` (native-protocol
task 9.6, fuse-dispatch task 1.3): commit 8b7da0d as client and agent, one `/dev/fuse` queue,
2026-12-14. Each row ran cold after `acola --forget`, then warm straight after (`buildkernel`
reuses `kernel-toolchain`'s objdir). Wall is the row's total; requests and the open, flush and
release share are the warm run's (cold differs by under 1%). Time to reply is summed over requests
from their arrival in the agent to the reply, including waits on the network; the percentage is
of the session's wall. Lookups and READDIRPLUS are the warm run's.

| Project | Wall, cold / warm | FUSE requests | open, flush, release | Time to reply, cold / warm | of it in `read` | lookups / READDIRPLUS |
|---|---:|---:|---:|---:|---:|---:|
| acola PoC | 26.4 / 26.4 s | 419 | 38% | 0.0 / 0.0 s (0%) | 0.0 s | 163 / 2 |
| curl | 24.7 / 24.7 s | 149k | 97% | 1.8 / 1.6 s (7%) | 0.6 s | 752 / 31 |
| git | 6.9 / 6.8 s | 87k | 88% | 2.3 / 1.6 s (24%) | 1.0 s | 6462 / 497 |
| git, release tarball | 6.4 / 6.4 s | 82k | 93% | 1.7 / 1.5 s (24%) | 0.9 s | 1957 / 451 |
| Protocol Buffers | 57.1 / 57.1 s | 215k | 98% | 1.5 / 1.4 s (2%) | 0.5 s | 2422 / 46 |
| Nushell | 128.0 / 128.0 s | 42k | 69% | 1.3 / 0.9 s (1%) | 0.8 s | 2378 / 946 |
| Prometheus | 51.4 / 49.2 s | 17k | 67% | 0.4 / 0.3 s (1%) | 0.2 s | 926 / 547 |
| pydantic-core | 71.3 / 71.1 s | 1156 | 37% | 0.1 / 0.0 s (0%) | 0.0 s | 292 / 80 |
| TypeScript, npm | 19.0 / 18.9 s | 4165 | 61% | 2.4 / 3.3 s (18%) | 3.3 s | 449 / 61 |
| TypeScript, Bun | 16.0 / 16.3 s | 4148 | 61% | 2.6 / 4.5 s (28%) | 4.5 s | 455 / 65 |
| Apache Maven | 25.5 / 24.9 s | 92k | 30% | 0.8 / 0.6 s (3%) | 0.5 s | 618 / 3104 |
| JUnit 5 | 126.0 / 123.7 s | 47k | 56% | 0.6 / 0.5 s (0%) | 0.3 s | 3707 / 1548 |
| Jellyfin | 28.8 / 30.8 s | 22k | 43% | 2.8 / 3.0 s (10%) | 2.8 s | 2577 / 980 |
| Linux `defconfig` | 117.0 / 117.1 s | 13.5M | 100% | 39.6 / 39.9 s (34%) | 3.3 s | 12k / 3795 |
| Linux `allmodconfig` | 1449.9 / 1459.0 s | 171.2M | 100% | 564.9 / 562.7 s (39%) | 33.4 s | 95k / 9506 |
| FreeBSD `buildworld` | 1446.8 / 1451.5 s | 12.2M | 96% | 84.6 / 74.5 s (5%) | 27.6 s | 256k / 8481 |
| FreeBSD `kernel-toolchain` | 358.0 / 358.7 s | 939k | 96% | 7.4 / 8.0 s (2%) | 3.3 s | 20k / 785 |
| FreeBSD `buildkernel` | 105.6 / 105.5 s | 3.9M | 90% | 31.4 / 27.6 s (26%) | 14.4 s | 106k / 6704 |

The agent answered each open, flush and release in 2–15 µs on average per row (Linux: 2.7 µs); FLUSH did nothing but
reply. The data requests (`reads` in `requests:`) were the same cold and warm, since the agent's
store and metadata do not outlive a session. Raw `--stats` blocks: queue log
`q37-fuse-dispatch-9.6`.

FUSE queues (native-protocol task 9.9, fuse-dispatch task 1.5): the same agent with
`fuse_queues` 1, 2, 8 and 0 (32 on the builder), warm, over the LAN, 2026-12-14. Wall; then the
agent's CPU time over the build's elapsed time, and the time to reply summed:

| Build | 1 queue | 2 | 8 | 32 |
|---|---:|---:|---:|---:|
| curl, `make -j16` | 27.1 s | 26.9 s | 27.0 s | 26.9 s |
| curl, `make -j32` | 24.7 s | 24.6 s | 24.7 s | 24.8 s |
| Linux `defconfig`, `make -j32` | 117.6 s | 116.7 s | 120.2 s | 124.0 s |
| Linux, agent CPU | 43% | 55% | 93% | 137% |
| Linux, time to reply | 40.4 s | 50.0 s | 170.3 s | 314.9 s |

curl's agent used 4% of a CPU in every run. Queue log `q39-fuse-dispatch-9.9`.

FLUSH answered ENOSYS (fuse-dispatch task 1.7, commit 5071001), Linux as in the requests table,
2026-12-14; the kernel then sent one FLUSH per session. Queue log `q41-fuse-dispatch-1.7`.

| Build | Wall, cold / warm | FUSE requests | Time to reply, cold / warm |
|---|---:|---:|---:|
| Linux `defconfig` | 115.4 / 115.7 s | 9.0M | 30.4 / 30.6 s |
| Linux `allmodconfig` | 1420.2 / 1422.0 s | 114.2M | 414.8 / 413.0 s |

2-CPU build host (native-protocol task 9.1, fuse-dispatch task 1.4): curl, `make -j2`, warm,
from the client VM over the LAN to a 2-vCPU VM (1 thread per core, unpinned, 8 GiB, kernel 7.0)
on the builder's host, commit 8b7da0d, 2026-12-15, runs alternating. Queue log
`q42-fuse-dispatch-9.1`.

| Queues | Wall | FUSE requests | Time to reply |
|---:|---|---:|---|
| 1 | 76.9, 78.3, 81.4 s | 149k | 0.92–0.97 s |
| 2 | 78.4, 76.2, 76.9 s | 149k | 1.02–1.06 s |

FUSE over io_uring (native-protocol task 9.2, fuse-uring task 1.3): `fuse_uring` off and on,
one queue, warm, `make -j32`, over the LAN, commit 2c0a778, 2026-12-15, runs alternating; the
build host's kernel 7.0 with the `fuse` module's `enable_uring` set. Every "on" run had one
ring. Queue log `q46-fuse-uring-1.3`.

| Project | `fuse_uring` | Wall | FUSE requests | Time to reply | Agent CPU |
|---|---|---|---:|---|---:|
| Linux `defconfig` | off | 115.3, 115.8, 116.1 s | 9.0M | 30.9–32.2 s | 33% |
| Linux `defconfig` | on | 116.1, 116.3, 116.6 s | 9.0M | 10.2–11.1 s | 32% |
| curl | off | 24.5, 24.8, 24.7 s | 100k | 1.42–1.58 s | 0% |
| curl | on | 24.8, 24.7, 24.6 s | 100k | 0.70–0.80 s | 0% |

OPEN and RELEASE kept in the kernel (fuse-no-open task 1.5): base commit b032c73 (FLUSH off, no
io_uring) against commit b21b601 with the builder's `enable_uring` on and off, one queue, warm,
`make -j32`, over the LAN, 2026-12-15, runs alternating. Every new run sent one OPEN and no
RELEASE. Queue log `q47-fuse-no-open-1.5`.

| Project | Build | Wall | FUSE requests | Time to reply | Agent CPU |
|---|---|---|---:|---|---:|
| Linux `defconfig` | base | 116.1, 116.3, 116.8 s | 9.0M | 31.1–32.0 s | 32–33% |
| Linux `defconfig` | new, io_uring | 109.9, 110.2, 110.1 s | 48k | 5.1–5.3 s | 2% |
| Linux `defconfig` | new, no io_uring | 109.9, 111.0, 110.4 s | 48k | 6.2–7.0 s | 2% |
| curl | base | 24.6, 24.9, 25.0 s | 100k | 1.46–1.51 s | 0% |
| curl | new, io_uring | 24.7, 24.5, 24.6 s | 4.4–4.7k | 0.73–0.86 s | 0% |
| curl | new, no io_uring | 24.6, 24.6, 24.8 s | 4.6k | 0.93–1.04 s | 0% |
| Linux `allmodconfig` | base | 1460.7, 1465.6 s | 114M | 444–448 s | 33% |
| Linux `allmodconfig` | new, io_uring | 1365.0, 1367.3 s | 0.30–0.32M | 57–58 s | 2% |
