# Tasks

Step S25. Unit tests on any Unix with `git`; the smoke suite on a Linux build host.

## 1. Checks

- [x] 1.1 The credential pipe (design.md G7): `GIT_ASKPASS` reads an inherited pipe under `git fetch`, for a first fetch and a submodule; verify with a test against a local HTTPS server with basic authentication that also searches `/proc/*/cmdline` and `environ` for the token during the fetch; record in design.md

## 2. Implementation

- [x] 2.1 Protocol (G6): the `GIT` feature, `GIT`, `CRED_NEEDED`, `CRED` and `COMMIT`; verify with wire property tests, compatibility tests both ways, and a test that a `CRED` never reaches the trace
- [x] 2.2 Cache (G3, G8): fetch by hash, branch and tag, refs, lock, expiry and `gc`, isolated `git`; verify with tests against a local HTTPS server (a cached hash makes no request, a second commit fetches fewer bytes, two fetches at once, the account's git settings ignored)
- [x] 2.3 Checkout and build (G4): alternates, tracked files restored, outputs kept, the build in the namespace at the results directory's path; verify with tests (a changed tracked file restored, unchanged files keep mtimes, an untracked file where the new commit has one)
- [x] 2.4 Results (G5): the walk, `pull_files`, `checkout.sent`, deletions, conflicts; verify with unit tests over the fake client and an in-process session test
- [x] 2.5 Client (G1, G2): `--git`, `--out`, `--pull`, the results directory rules in the registry; verify with unit tests of the parsing and of every refusal in the spec
- [x] 2.6 Credentials (G7): `[git."HOST"]` in `config.toml`, `git credential fill`, the anonymous first try, dropping and redaction; verify with unit tests over a fake launcher and the spec's marker scenario against a local HTTPS server
- [x] 2.7 Submodules and LFS (G8); verify with tests (a submodule on the same server and on another, a non-HTTPS one refused, LFS without `git-lfs` refused)
- [x] 2.8 `--forget`, `--drop-outputs` and `--stats` (G3, G9); verify with unit tests
- [x] 2.9 The smoke suite on a Linux build host with a public repository's commit: build, rebuild without a fetch, next commit rebuilt incrementally, results compared: 0 failed
- [x] 2.10 README: the command, private repositories with a read-only token, what stays on the host; verify by running each example

## 3. Gate

- [ ] 3.1 Over a WAN link, the corpus's Rust workspace at a commit: first build, no-op rebuild and a one-commit step with `--git` against the same from a local clone, wall time and bytes over the client's link from `--stats`; `--git` is never slower; a private repository once, with a credential the user provides; waits for the user's confirmation; record in design.md

## 4. Later environments

- [ ] 4.1 A FreeBSD and a macOS build host: the smoke suite's git checks (2.9); blocks nothing
- [ ] 4.2 Server mode: a cache per client (G7), with server-mode's isolation tests; blocks nothing
