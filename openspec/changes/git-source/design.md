# Design: git source

## Context

- The client serves its tree over the link and plans outputs from the tree's `.acola` before RUN;
  the agent runs the build over that tree and copies results back (native-protocol, pull-list).
- Measured on a Linux build host, git 2.53, 2026-12-22 [v]:

| Step | Time | Size |
|---|---|---|
| `git fetch --depth 1` of one commit by hash, 3,000 files | 0.75 s | 5.0 MB |
| a commit 14 merges later (51 files changed), the first held by a ref | 0.23 s | 1.1 MB |
| the same, the first not held by a ref | 0.75 s | 5.0 MB |
| checkout of the 3,000 files | 0.15 s | |
| is a commit in the cache (`cat-file -e`) | 5 ms | |
| a kernel tree at a tag, 86,680 files: fetch / checkout | 23 s / 2.3 s | 262 MB |

- [v] Same day: a checkout of the later commit rewrote exactly the 51 changed files; the others
  kept their mtimes. GitHub serves full hashes, not short ones (`couldn't find remote ref`).
  Without access, `git` asks for a user name, for a missing repository too.

## Goals / Non-Goals

- Goals: no local clone; nothing of the source crosses the client's link; incremental builds
  across commits; private repositories without credentials left on the host.
- Non-goals: local edits on top of a commit; supplying a local tree's unchanged files from a
  repository; ssh remotes; credentials for the build's own downloads (private dependencies);
  isolation between users of one host account.

## Decisions

### G1. Command

- `--git REPO@REV`, split at the last `@`. `OWNER/REPO` means `https://github.com/OWNER/REPO`;
  other URLs must be `https://` and carry no user or password.
- A full hash is used as it is. A branch or tag is resolved at the server at each build, and acola
  prints the hash it builds. A short hash is refused with that reason.
- The build starts at the checkout's root. `-R` with `--git` is refused.

### G2. Results directory

- `--out DIR`, default `./<repository name>`, made if absent. A directory that is not empty is
  accepted only if acola's registry says it was made for the same repository: `git-dirs` in
  acola's data directory, beside the tree registry, one line per directory (its canonical path in
  hex, then the URL).
- That directory is the session's tree on the client: its tree id names the host state, as for
  any tree. So builds into two directories run side by side, builds into one take turns
  (overlay-mode V8's lock), `--forget` works, and `same_path` shows the checkout at its path.

### G3. Host layout

- `~/.acola/git/<hash of the URL>.git`: a bare cache, mode 0700, one per repository, under a lock
  while fetching. `git fetch --depth 1 URL <hash>:refs/acola/<hash>`: the ref lets the server send
  only the difference (Context). A commit in the cache is not fetched again.
- `~/.acola/work/<tree id>/checkout/`: a repository of its own whose objects come from the cache
  through `alternates`, so the build has a working `.git` at the commit, without history or tags,
  and its writes do not reach the cache.
- Refs unused for 30 days (`MAX_AGE`) go, then `git gc`; a commit a checkout uses keeps its ref.
  A cache without refs is removed. Each use touches `acola-used/<hash>` in the cache; each tree
  names its cache and commit in `git-commit` in its directory, which is how expiry and `--forget`
  see what checkouts use. `acola-url` in the cache names the repository, for people. The agent
  expires every cache at the start of a git session, skipping one another session holds.
- Submodules are fetched into the checkout's own `.git/modules`, not the cache: they are rarer,
  and the cache stays one repository's.

### G4. The build runs in the checkout

- Before each build, under the tree's exclusive lock: tracked files are put at the commit
  (`git checkout --force`), including those an earlier build changed; an untracked file at a path
  the new commit tracks is replaced. Other untracked files, the build's outputs, stay.
- The namespace, environment, umask, signals and output streams are those of any build; the
  build's file system is the host's disk, with no FUSE.
- Rejected: an overlay over the checkout, as in the overlay mode. It keeps the checkout clean, but
  git restores it as well, and an overlay needs a kernel that grants one.
- Rejected: serving files from git objects through FUSE. It saves the checkout's 0.15–2.3 s and
  costs every read.

### G5. Results

- After the build the agent walks the checkout, without `.git` and the output directories (`!`
  entries), and takes files that are untracked or differ from the index, then `pull_files`' rules
  as for any build. Tracked files the build deleted are ignored: the client has none.
- `checkout.sent` in the tree's directory records path, size, mtime and mode of what came back. A
  file unchanged since is not sent again; a file sent earlier and now gone is deleted on the
  client. Both are checked against the client's version first; one changed there is kept and
  the build's set aside, as today.
- Until the client has confirmed a build's results (BYE), it may have the version before or the
  new one: `checkout.sent.log` beside the manifest holds both from before the sending, and the
  next build takes either for acola's. A file not sent, after a signal or a failure, keeps its
  entry.
- Unlike a local tree's results, they stay on the host too: the next build needs them.
- They go through the write path of the client's tree, as pulls do (`replay.rs`). [v] It works
  without a FUSE mount: the agent's file system serves the walk's stats and writes over the link
  as for pulls (smoke suite, Linux build host, 2026-12-25). The pull's manifest code is shared:
  a scope says where host files are and what a file no longer found means (`pull::Scope`).
- A file of the client's that is not the copy that came back (changed there, or there before)
  stays; the build's version goes to `NAME.acola-build`, once per build output, with a line on
  stderr.

### G6. Protocol

- HELLO feature `GIT`. An agent without it: acola stops and names `acola --install HOST`.
- Before RUN: `GIT` (client → agent: URL, revision); `CRED_NEEDED` (agent → client: server);
  `CRED` (client → agent: user, secret, or none); `COMMIT` (agent → client: hash, the commit's
  `.acola`, or the error). The client plans from that `.acola` and `--pull`, then sends RUN as now.
- The agent refuses `RUN` before `COMMIT`. Fetch progress goes to stderr as messages of the agent.
- Codes: `GIT` 0x50 and `CRED` 0x51 (client → agent), `CRED_NEEDED` 0x50 and `COMMIT` 0x51
  (agent → client), all optional; the feature bit is `1 << 7` (bit 6 is shared-link-pacing's,
  bit 8 delta-copy-back's). CRED's secret is `SecretBytes`, whose `Debug` prints only its length.
- The agent takes the tree's exclusive lock at GIT, then fetches, checks out the commit with its
  submodules and drops the credential before COMMIT: every failure of git, a refused submodule or
  LFS included, stops the session before RUN, as `End::Refused` (exit 255). COMMIT also carries
  the fetch's bytes and times and the files the checkout wrote, for `--stats`.
- Linux build hosts only for now (`unshare` without the mount, `ns.sh` mode `git`): other agents
  do not offer `GIT` (tasks 4.1).

### G7. Credentials

- The first fetch is anonymous. Only when the server refuses it does the agent ask the client, once,
  naming the server; the client answers only for the server of the URL it asked for, so a public
  repository never costs a token.
- The client gets the credential from `credential_command` in `config.toml`, else from
  `git credential fill`, without a terminal prompt:

      [git."github.com"]
      credential_command = "gh auth token"

  The command prints a token. No option takes a token, as arguments show in process lists.
- The agent hands it to `git` through `GIT_ASKPASS`, a subcommand of the agent that reads an
  inherited pipe: not in arguments, environment, git's configuration or a file. The pipe is a
  socket pair, so each prompt is a request: the helper writes git's prompt and reads one line
  back, and the agent answers only a prompt that names the server it expects (`git` runs with
  `LC_ALL=C`, so prompts are not translated). A second fetch, a submodule's, asks again on the
  same socket; `submodule.fetchJobs=1` keeps the requests in turn.
- [v] 2026-12-25, Linux build host, git 2.53: the helper reached the inherited socket through
  `git fetch` → `git-remote-https` and through `git submodule update`, against a local HTTPS
  server with basic authentication that searched every `/proc/*/cmdline` and `environ` while it
  served each authenticated request: no hit; the token was in no file of the cache or checkout.
  git asks `Username for 'https://HOST:PORT':` then `Password for 'https://USER@HOST:PORT':`
  (task 1.1).
- The helper is the agent's own binary: it acts as one when `ACOLA_ASKPASS_FD` names the
  descriptor, a number, not a secret, and git gives it one argument. The descriptor is
  close-on-exec in the agent and kept only in git's child.
- The client sends `x-access-token` as the user with a `credential_command` token, which GitHub
  takes for any token; `user` in the server's entry sets another.
- The agent overwrites its copy when the fetch ends, before the build starts. It never appears in
  `--stats`, `--trace-out` or messages, and `git`'s own stderr is searched for it before it is
  shown. Another process of the same host account could read it while the fetch runs.
- Its own buffers on both sides are overwritten when dropped (`zeroize`); the link's frame
  buffers, which carry it encoded, are reused, not overwritten.
- [v] 2026-12-25, Linux build host: with the agent's binary as the helper against a local HTTPS
  server with basic authentication, a private repository and its private submodule on the same
  server were fetched with a marker token, the client asked once; no `/proc/*/cmdline` or
  `environ` held the marker while the server served each authenticated request, and no file of
  the cache, checkout or test home did (`crates/acola/tests/git.rs`, task 2.6).
- A rejected credential ends the session with the server's name and how to set one.
- A cached private commit builds without asking the server again: whoever has the host account can
  read the cache anyway. [?] Server mode, with clients of one account apart, needs a cache per
  client (security-baseline "Nothing shared across clients"); `--git` is refused there until then.

### G8. A repository is untrusted input

- `git` runs with `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_TERMINAL_PROMPT=0`,
  no templates or hooks, and only the `https` protocol, so the host account's own settings and
  credentials are not used either.
- Submodules are fetched the same way at depth 1; the credential goes to a submodule only on the
  same server. LFS: a commit whose attributes name `filter=lfs` needs `git-lfs` on the host, else
  acola stops and says so rather than build with pointer files.
- Also set: the account's `GIT_*` variables removed, `core.hooksPath`, `core.attributesFile` and
  `core.excludesFile` at `/dev/null`, `credential.helper` empty, `protocol.allow=never` with
  `protocol.https.allow=always`, `LC_ALL=C`. `.gitmodules` URLs are checked before the checkout,
  relative ones resolved against the repository's URL; nested submodules rest on the protocol
  setting. The checkout's `remote.origin.url` is the repository's URL.
- git runs with `HOME=/dev/null`, so no file of the account's home is read, `.netrc` included
  (git's curl reads it for any server).
- A lost link or a signal kills git's process group during the fetch and checkout, which hold the
  tree's lock; the `*.lock` files a killed git leaves are removed under the cache's and the
  tree's lock before the next run. A checkout whose `remote.origin.url` is another repository's
  (a results directory emptied and taken again) starts over, and its `checkout.sent` goes.
- [v] 2026-12-25: a host account whose `.gitconfig`, XDG config and `.netrc` redirect the URL,
  set a hooks path and hold a login changed nothing; a submodule on another server that takes
  the same login got no credential (`crates/acola/tests/git.rs`); a submodule over ssh was refused naming it; LFS without `git-lfs`
  was refused (`git::tests`). [?] With `git-lfs` installed: `git lfs pull` after the checkout,
  not tested (no `git-lfs` on the build host; tasks 2.7).

### G9. `--stats`

- The bytes fetched are those of the packs a fetch added (`fetch.unpackLimit=1`): a thin pack is
  stored completed with its bases, so the number can exceed what crossed the link.

- `git: <hash>, cached | fetched N bytes in T s, checkout T s, N files rewritten`; results as now.

## Risks / Trade-offs

- [Source at rest on the host] → mode 0700, removed by `--forget` and after 30 days unused; the
  documentation says it, and R2 names it.
- [A wide token reaches the host] → documentation recommends a fine-grained, read-only one.
- [`git describe` fails without tags and history] → documented; `--depth` is later work.
- [Outputs of commit A left when building B] → as in any local clone after a switch;
  `--drop-outputs` removes untracked files.
- [A moved branch between two builds] → the hash is printed; a hash gives a fixed build.

## Verification

- Unit tests: revision and URL parsing, directory rules, the results list, credential flow and
  redaction, over a fake `git` runner. Tests with real `git` use a local HTTPS server, no network.

## Results (2026-12-25)

- Tasks 1.1 and 2.1–2.10 done on the development host, a Linux build host (git 2.53, no
  git-lfs): gate green (fmt, clippy, workspace tests); the smoke suite 0 failed, 0 skipped, with
  the git checks against a small public repository's commit and its child (build, a rebuild
  that fetches and builds nothing, the next commit with one file rewritten and its result back,
  an abbreviated hash refused, a branch named, `--forget` removing checkout and cache).
- The smoke suite's commits change their repository's one large source file, so a later
  commit's fetch is not smaller there; that a later commit fetches only what it adds is checked
  against a local server with 100 files (`git::tests`).
- 2.4's session test is the client's, against a fake agent; the agent's side of the results is
  checked by the smoke suite.
- 3.1, public repository part, 26.12.7 (v26.12.7's code), client VM to builder VM at 100 ms and
  48 Mbit/s, medians of 3 (table in `tests/bench/BENCHMARKS-32cpu.md`): first build 294.4 → 131.5 s, no-op
  356.2 → 54.5 s, one-commit step 299.3 → 86.3 s, local clone → `--git`; `--git` sent and received
  under 35 kB per build by `--stats`, the clone 28–30 MB. `--git` was faster in every round: the bound
  is met. All 18 builds exited 0, every `--git` first build fetched, and each step's `nu` reported the
  right commit. FUSE io_uring was enabled on the builder.
- [v] 3.1, private repository part, 2026-12-27, 26.12.8, a Mac client to a Linux build host: a small
  private GitHub repository with `credential_command = "gh auth token"`. The first build fetched 35 kB
  in 0.7 s, the rebuild fetched nothing and rewrote no file, the next commit fetched 21 kB and rewrote 7
  files; each result matched its commit. A wrong credential was refused naming the server and the setting. No
  token in any process's arguments or environment, sampled during the three builds, nor in the
  cache or the checkout; `--forget` removed both.
- Not run: 4.1, 4.2; `git lfs pull` with git-lfs installed (none on the build host).
