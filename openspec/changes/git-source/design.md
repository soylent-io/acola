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
  accepted only if acola's registry says it was made for the same repository.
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
  A cache without refs is removed.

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
- Unlike a local tree's results, they stay on the host too: the next build needs them.
- They go through the write path of the client's tree, as pulls do (`replay.rs`). [?] That it works
  without a FUSE mount (task 2.4).

### G6. Protocol

- HELLO feature `GIT`. An agent without it: acola stops and names `acola --install HOST`.
- Before RUN: `GIT` (client → agent: URL, revision); `CRED_NEEDED` (agent → client: server);
  `CRED` (client → agent: user, secret, or none); `COMMIT` (agent → client: hash, the commit's
  `.acola`, or the error). The client plans from that `.acola` and `--pull`, then sends RUN as now.
- The agent refuses `RUN` before `COMMIT`. Fetch progress goes to stderr as messages of the agent.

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
- The agent overwrites its copy when the fetch ends, before the build starts. It never appears in
  `--stats`, `--trace-out` or messages, and `git`'s own stderr is searched for it before it is
  shown. Another process of the same host account could read it while the fetch runs.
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

### G9. `--stats`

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
