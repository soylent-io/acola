# Tasks

Step S18. Needs native-protocol S5; takes over tool-integration task 2.3's `same_path` part.
Independent of change overlay-mode; whichever lands second orders the namespace script as
design.md P5 says. Unit tests on the client and the agent; kernel behaviour on a Linux build
host; the end-to-end Swift check from a Mac client.

## 1. Host checks

- [x] 1.1 On a Linux build host with kernel 7.0, inside the agent's namespaces: the bind view, `pivot_root` into it and the old root detached, `getcwd` at `/Users/<user>/work/x`, a FUSE mount rbind-mounted there and served, the home and `/tmp` writable and `/` read-only; record each [?] of design.md Context and P4 with [v]. Done (design.md P11, 2026-12-15); kernel 5.14 skipped by the maintainer
- [x] 1.2 On a Linux build host whose `/home` is a symlink (`var/home`), or one made so in a mount namespace: the view of `/` with `home` shown and the host home writable through it; verify that a file written under the home is on the host's disk afterwards, and record in P4 (2026-12-15: P11, one made so in a mount namespace)
- [x] 1.3 On an older Intel Mac client: the canonical tree root path on case-insensitive APFS (typed in another case, under `/tmp`, through a symlinked parent) against `getcwd` in a shell there; record in P2 (2026-12-15)

## 2. Rules and plan

- [x] 2.1 `same_path` in `.acola` and in a host's `config.toml` entry, `.acola` first, on by default, existing trees kept at the host path unless the setting is explicit (P1); verify with unit tests of the precedence, the default, an existing tree's state without `mount-path`, and rejected values (2026-12-15: `acola-link` settings test, `samepath` tests in `acola-remote`)
- [x] 2.2 The refused paths (P3) and the mount planner (P4) as pure functions behind a host trait with a fake (`acola-remote` `samepath`, P11); verify with unit tests: a macOS path on a host without `/Users` (view of `/`), another user's `/home/<user>/x` (view of `/home`), a path under the host home with missing parents (created directories), `/home -> var/home` (its target bound), a symlink in a writable directory and each P3 case refused
- [ ] 2.3 The client's canonical path (P2) and RUN's fields 8 and 9 (P8); verify with unit tests on a case-insensitive and a case-sensitive volume, a Windows path refused, and proto tests (round trip, an older decoder skips the fields, the client's notice for an older agent). RUN's fields, their proto and session tests done (2026-12-15); the canonical path done (2026-12-15: `client_path`, its test passing on case-insensitive and case-sensitive APFS and on Linux); Windows with change windows-client

## 3. Namespace

- [x] 3.1 The namespace script runs the plan after the mounts under `src` (P5, P11); the agent writes `mount-path` and warns on a change, and lists and removes created directories with the tree's state (P6); verify with unit tests of the record and the removal, and the smoke suite against a Linux build host (2026-12-15: 23 ok, 0 failed, from an older Intel Mac client)
- [x] 3.2 Fallback and reporting (P8): `same_path: off: REASON` in `--stats` for each refusal and failure, one stderr line only when the setting is explicit, `same_path: direct` or `binds` when on; `docs/usage.md`; verify on a Linux build host for each kind (P11)

## 4. End to end

- [ ] 4.1 Smoke suite with the default on a Linux build host: `pwd` at the client's path, output directories at it, a second build up to date, no `/Users` on the host, Ctrl-C cleanup; with `overlay = true` too once change overlay-mode is in; verify every check passes, that the remote-build "Tree identity" scenarios pass with `same_path = false`, and that with the default a moved tree rebuilds no more than a local move would. Done without overlay (2026-12-15: P11); `overlay = true` waits for change overlay-mode
- [x] 4.2 SwiftPM with resources (the same-path-build "SwiftPM resource bundles" scenario): from a Mac client, a package with a resource bundle cross-built for macOS on a Linux build host with the macOS Swift SDK, `.build` returned, then `swift test --skip-build` on the Mac; verify it passes by default and fails with `same_path = false`; record in design.md (2026-12-15: P11)
- [x] 4.3 Two clients at one path (P7): two client registries (another `HOME`) building different trees at the same path on one Linux build host at the same time; verify the same-path-build "Two clients at once" scenario (2026-12-15: P11)

## 5. Later environments

- [ ] 5.1 FreeBSD and macOS build hosts (P9, native-protocol task 11.3): verify the notice and the fallback, and record whether a root-made top directory is worth a mode there
- [ ] 5.2 Windows client (change windows-client): verify the notice for a Windows path; record whether a mapping is wanted
- [ ] 5.3 From an Apple Silicon Mac client: repeat tasks 1.3 and 4.2
