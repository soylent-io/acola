# Benchmarks

Measured build times. Every row is a clean build from a fresh checkout using every CPU of the builder.
Download caches (registries, modules, ~/.m2, npm, NuGet) are warm, except Bun's, which every
Bun run empties; build caches (Go's build cache, Gradle's compiled caches) always start empty. The
Build cache column says whether the row's download cache was warm or cold, or "—" for a row
with neither cache. The method and the corpus are in
[native-protocol design.md D27](../../openspec/changes/native-protocol/design.md#d27-benchmark-corpus-and-smoke-suite);
the project pins are in [corpus.toml](corpus.toml). "—" is not run. Percentages compare with the Local column, the baseline (for a range, its midpoint).

Results on a builder of 32 vCPUs and 64 GiB, up to 2026-12-25, are in
[BENCHMARKS-32cpu.md](BENCHMARKS-32cpu.md): the corpus over the LAN and the WAN, FUSE requests, delta
copy-back and `--git`.

## Machines

| Machine | CPU | Memory | OS | Disk |
|---|---|---|---|---|
| WAN client (Mac) | Intel Core i5-1038NG7 (4 cores, 8 threads, AES-NI) | 16 GiB | macOS 26.7, OpenSSH 10.5p1 with LibreSSL 3.3.6 | local SSD |
| LAN client (client VM) | 4 vCPUs (2 cores × 2 threads) | 8 GiB | Ubuntu 26.04.1, kernel 7.0, OpenSSH 10.2p1 with OpenSSL 3.5.5 | virtio-blk on NVMe |

The build hosts are described with their results.

## Conclusions

- Over the WAN, Linux's config step (`make defconfig` or `allmodconfig`) took ~400 s against
  7–9 s over the LAN: `conf` reads ~1,800 Kconfig files one after another, each a round trip.
  Pushing every directory listing halved it (209 s), and pushing the Kconfig files named in
  `.acola` as well takes it to 11–12 s.
- More jobs than CPUs do not help: `make -j64` takes as long as `-j32` over the WAN, because the
  compile is bound by the builder's CPUs, not by the link.

The analysis is in [linux-wan.md](linux-wan.md).

## Corpus on the 16-CPU builder, 26.12.8

The whole corpus with release v26.12.8 as client and agent and the corpus of 66d2353, 2026-12-27 and
2026-12-28. Every acola row starts cold after `acola --forget` (`buildkernel` reuses `kernel-toolchain`'s);
one run per cell. Percentages compare with the Local column. Under each Linux time is its split into the config
step and `make`, in seconds.

- **Builder**: 16 vCPUs (8 cores × 2 threads, pinned) of a Xeon (Granite Rapids) host; 32 GiB; Ubuntu
  26.04.1, kernel 7.0, `enable_uring=Y`; 2 TB virtio-blk. Other build VMs share the host, and their load
  varied between the columns.
- **Local, 32 CPUs**: the Local column of [BENCHMARKS-32cpu.md](BENCHMARKS-32cpu.md), copied for comparison
  only. It was measured on a VM of twice the size, before its toolchains were rebuilt; after that the
  same VM built Nushell in about 130 s and pydantic-core in about 71 s over the LAN.
- **Local**: the tree on the builder's own disk.
- **LAN**: the tree on the client VM above (its 4 vCPUs not pinned), over an SR-IOV network between the two
  VMs.
- **WAN**: the tree on the Mac, through ssh over the cluster's API server. Timed in whole seconds. A run
  during which another acola build used the Mac's link was repeated and is not in the table, and so
  was Protocol Buffers' first run (100 s), before which the 20 MB upload took 15 s.

| Link | Round trip | Throughput |
|---|---|---|
| LAN | 0.17 ms (mean of 20 pings) | 0.9–1.2 GB/s (ssh, aes128-gcm, 4 GiB, 3 runs) |
| WAN | 111 ms (110–114, median of the rows' `--stats`) | 3.0–5.4 MB/s up (20 MB over ssh before each row) |

| Project | Build | Local, 32 CPUs | Local | LAN acola 26.12.8 | WAN acola 26.12.8 |
|---|---|---|---|---|---|
| curl (v8.23.0) | configure, make | 23.4 s | 30.4 s | 33.4 s (+10%) | 85 s (+180%) |
| git (v2.56.1) | Meson, ninja | 6.6 s | 9.8 s | 10.7 s (+9%) | 52 s (+431%) |
| git (v2.56.1, release tarball) | Meson, ninja | 6.0 s | 9.1 s | 10.0 s (+10%) | 38 s (+318%) |
| Protocol Buffers (v36.2) | CMake | 56.0 s | 85.4 s | 87.1 s (+2%) | 98 s (+15%) |
| Nushell (v0.117.0) | Cargo | 183.4 s | 171.2 s | 176.0 s (+3%) | 356 s (+108%) |
| Prometheus (v3.16.0) | `go build` | 52.0 s | 79.1 s | 80.6 s (+2%) | 488 s (+517%) |
| pydantic-core (v2.41.5) | maturin wheel | 104.8 s | 72.0 s | 75.4 s (+5%) | 90 s (+25%) |
| TypeScript (v6.0.3) | npm, hereby | 18.5 s | 18.8 s | 19.6 s (+4%) | 26 s (+38%) |
| TypeScript (v6.0.3) | Bun, hereby | 15.4 s | 15.9 s | 17.0 s (+7%) | 21 s (+32%) |
| Containerization (0.60.1), cross-built for macOS x86_64 | SwiftPM, Swift SDK `macosx` | 217.0 s | 267.2 s | 266.6 s (0%) | 286 s (+7%) |
| Apache Maven (v3.10.2) | Maven, `-T 1C` | 23.4 s | 26.4 s | 27.9 s (+6%) | ⚠️ 221 s (+737%)² |
| JUnit 5 (v5.14.5) | Gradle, `--parallel` | 123.3 s | 136.3 s | 138.3 s (+1%) | 165 s (+21%) |
| Jellyfin (v12.4) | .NET SDK 11 | 29.0 s | 39.7 s | 37.2 s (-6%) | 72 s (+81%) |
| Linux (v7.3.7) | `defconfig` | 105.2 s | 179.8 s<br>6 + 174 | 184.1 s (+2%)<br>7 + 177 | 234 s (+30%)<br>18 + 216 |
| Linux (v7.3.7) | `allmodconfig` | 1299.5 s | 2493.3 s¹<br>6 + 2487 | 2527.9 s (+1%)<br>8 + 2520 | 2755 s (+10%)<br>19 + 2736 |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `kernel-toolchain` through `make.py`, objdir `obj-GENERIC` | 354.6 s | 573.3 s | 591.8 s (+3%) | 658 s (+15%) |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `buildkernel` GENERIC through `make.py`, objdir `obj-GENERIC` | 96.6 s | 186.1 s | 195.2 s (+5%) | 329 s (+77%) |
| FreeBSD CURRENT (@ b82b4c2, 2026-12-04) | `buildworld` through `make.py`, objdir `obj-world` | 1419.5 s | 2517.9 s | 2589.6 s (+3%) | 3765 s (+50%) |

1. Taken from the log's timestamps: the connection that started the build was lost, the build was not.
2. The fourth run: the three before it stopped in apache-rat 0.18's check of `maven-settings` or
   `maven-repository-metadata` ("Unexpected count for UNAPPROVED"). The plugin failed now and then over the LAN
   and with older versions too; the cause is not known.

## Build hosts with 16 CPUs

The corpus on three build hosts of 16 vCPUs each, measured from 2026-12-18 to 2026-12-20, with
each row cold after `acola --forget` (`buildkernel` reuses `kernel-toolchain`'s). Percentages
compare with the Linux host's Local column. Under each Linux time is its split into the config step and
`make`, in seconds, taken as in [BENCHMARKS-32cpu.md](BENCHMARKS-32cpu.md).

- **Linux**: 16 vCPUs (16 cores, one thread each) of a Xeon (Granite Rapids) host, one NUMA node;
  AES-NI, VAES, AVX-512; 31 GiB; Ubuntu 26.04.1, kernel 7.0, `enable_uring=Y`; 1 TB virtio-blk. Its
  toolchains are the 32-CPU builder's, except that Java 21 comes through `JAVA_HOME` (the host's
  default is 25) and Maven is 3.9.16 (3.9.12 there). **Local** builds on its own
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

## Large and small reads on one link

Paced large reads and connections of each session's own (change separate-flows) against 26.12.6,
2026-12-25. The bulk is a command that reads one large file from the client's tree, or writes one
result; the small reads are 4 KiB files read one after another by other sessions of the same
client. "Beside" columns count the reads issued while the bulk ran. 1 and 2 lanes: the data
connections of a session, 2 by default. Medians (range where it is wide).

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

## git in a build

Builds that run git in an unchanged clone (change git-index), against 26.12.8, 2026-12-28. Client VM
(4 vCPUs, not pinned, 7 GiB) → builder VM (16 vCPUs, 31 GiB, `enable_uring=Y`), both on kernel 7.0, over
a link shaped to 100 ms and 48 Mbit/s each way. Medians (ranges) of 3 rounds in alternating order, each
build with no ssh connection up before it; reads were the same in every round. Commit d4bf05c, before
its merge with the reads of edited files (9fdd45f). Nushell: `cargo build --release --locked`,
`target/` kept on the host, a4819256a and then a6bc7010c; Prometheus: `go build`, with its build cache
kept. git's index was refreshed on the client before each build.

| Build | Figure | 26.12.8 | git-index |
|---|---|---|---|
| Nushell, no-op | wall | 368.5 s (347.8–379.5) | 86.4 s (86.0–90.4) |
| | serial wait | 305.0 s (284.3–316.6) | 23.9 s (23.2–28.1) |
| | reads | 2,654 | 204 |
| Nushell, one commit later | wall | 319.5 s (282.2–326.6) | 149.4 s (149.2–149.5) |
| | serial wait | 256.7 s (219.5–263.9) | 73.5 s (73.4–73.5) |
| | reads | 2,660 | 1,070 |
| Prometheus, no-op | wall | 238.5 s (231.9–247.2) | 26.7 s (25.0–36.5) |
| | serial wait | 235.9 s (229.4–244.7) | 24.9 s (23.2–34.6) |
| | reads | 1,803 | 484 |

Nushell's no-op compiles `nu-cmd-lang` and `nu` again in both versions. With `git_index = false` the new
build takes 352.6 s, 289.8 s of it serial wait, with 2,654 reads (one run).

The Linux kernel's index (96,105 entries, 10.4 MB), one session each: its first read in a build takes
2.7 s, and 1.3 s with `git_index = false`; the second 5 ms in both. `git status` takes 15.9 s.
