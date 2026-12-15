# FUSE requests: what reaches the agent per build

## Native-protocol group 9 at a glance

As of 2026-12-15; the measurements are in the sections below, the reasoning in native-protocol
design.md D10 and D28.

| Name | Subject | Status | Summary |
|---|---|---|---|
| 9.1 | FUSE dispatch on a 2-CPU build host; cloned `/dev/fuse` queues behind a setting | done | curl `make -j2`: 149k requests, ~1.9k/s, the agent under 1 s of CPU; 1 queue 78.9 s, 2 queues 77.2 s, within the spread; `fuse_queues` added, default 1 |
| 9.2 | Passthrough for fetched and staged files, `splice`, FUSE over io_uring | open | io_uring: time to reply 31 → 10 s on `defconfig`, wall unchanged, compiled out until a `fuser` release has it (fuse-uring); passthrough needs `CAP_SYS_ADMIN` and open replies, which fuse-no-open removes; `fuser` 0.19 has no `splice` |
| 9.3 | Lanes: `--lanes 4` over ssh and `tcp` | not started | — |
| 9.4 | QUIC decision (D16) | not started | — |
| 9.5 | overlayfs against staging (D23) | not started | — |
| 9.6 | FUSE requests and handler time per opcode for each corpus project, cold and warm | done | open, flush and release of present files: 97–100% of requests on the C, C++ and kernel builds; led to FLUSH off and fuse-no-open |
| 9.7 | seccomp interception of `openat` and `statx` | done, not prototyped | no lookups or attributes left to save; seccomp would send every `openat` to the agent |
| 9.8 | `LD_PRELOAD` fast path | deferred | gain capped at ~3–5%; fuse-no-open took it without a preload library: `defconfig` −5.4%, `allmodconfig` −6.6% wall, Linux 4–5% over Local |
| 9.9 | Dispatch saturation and NUMA placement on a many-core host | done | one queue does not saturate (115k requests/s, the agent at 43% of a CPU); more queues were slower on the agent's state lock; default 1; one NUMA node, placement not measurable |
| 9.10 | fanotify pre-content events on tmpfs (root) | deferred | with 9.8 |
| 9.11 | acola's own kernel file system (root) | deferred | with 9.8 |

## Requests per build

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
