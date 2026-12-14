# Tasks

native-protocol task 7.14. After push-uncapped (7.13). Unit tests on the client and the agent;
the gate from a client to a many-core Linux build host over a WAN link.

## 1. Store

- [x] 1.1 `store_size` in a host's entry (bytes or K, M, G, T with or without `iB`), refused under 64 MiB, sent as LocalHello tag 3; the agent bounds it (design.md S1), `docs/usage.md`; verify with acola-link, acola and acola-remote unit tests: parse and refusal, the tag in the client's HELLO, the bound; and a run against a Linux build host with `store_size = "1G"` (2026-12-12; renamed from `store_mib` 2026-12-14)
- [x] 1.2 Pushes fill the whole store; unread pushed chunks are evicted first and counted (S2, S3); `--stats` gives the store's size and those evictions (S4); verify with acola-remote unit tests: a full store of pushes, a read evicting the oldest unread push before a read chunk, a pushed chunk read once evicted in LRU order; a `--stats` run and the smoke suite against a Linux build host (2026-12-12)

## 2. Gate

- [x] 2.1 FreeBSD buildkernel cold over a WAN link with `push_files = "**/*"`, `store_size = "512M"` (smaller than one run's pushes: each run starts with an empty store) and `--stats`: the build passes, pushed files evicted unread counted; record total and the push line in tests/bench/linux-wan.md against push-all's 145 s (2026-12-14: 153 s, 19,291 evicted; run as `store_mib = 512`, renamed since)
