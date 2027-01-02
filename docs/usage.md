# Using acola

Runs a build on a remote Linux, FreeBSD or macOS host against the source tree on this machine, without copying the
tree there. The build reads the tree on demand over one ssh connection; its outputs land back in
the local tree, and its standard output and standard error come back separately.

```sh
cd my-project
acola buildhost -- make          # or: cargo build, mvn package, ./build.sh …
```

This is the successor of the prototype in [sshfs/](../sshfs/README.md). The protocol is in
[protocol.md](protocol.md); the design in
[native-protocol design.md](../openspec/changes/native-protocol/design.md). Paths and commands
below are relative to the repository root.

## Install

Releases are on [GitHub](https://github.com/soylent-io/acola/releases): static Linux binaries
for x86_64 and arm64 (aarch64) as .deb (Ubuntu 22.04+, Debian 12+), .rpm (Fedora 40+) and
.tar.gz, the FreeBSD x86_64 agent as .tar.gz, and .zip files for macOS and, experimental,
[Windows](#windows-experimental). The .tar.gz and .zip
archives carry the other agents as `acola-linux-x86_64`, `acola-linux-aarch64` and
`acola-freebsd-x86_64` beside `acola`, so `acola --install buildhost` works as it is for any kind
of host.

From crates.io, with a C compiler on this machine (for aws-lc-rs; on macOS the Xcode command line
tools):

```sh
cargo install cargo-acola
cargo acola --install --host buildhost   # the agent from the GitHub release of the same version
cargo acola build --release              # = acola HOST -- cargo build --release
```

`cargo install acola` adds the `acola` binary, for builds other than Cargo's.

A client with no Linux agent beside it downloads and checks the agent of its own version from the
GitHub release (with curl and tar), and keeps it in `~/.acola/agents/<version>/`. `cargo acola`
takes the host from `--host HOST` before the cargo arguments, else `host = "…"` in the tree's
`.acola`; it runs acola's client itself, without the `acola` binary.

To build from source:

acola builds itself: with an `acola` client on PATH and a Linux build host with rustup and the
musl and darwin targets, zig and cargo-zigbuild in `~/.acola/env/bin` (sourced from
`~/.acola/env/profile`), the binaries are cross-built on that host, the Linux ones static musl as
released:

```sh
scripts/build.sh buildhost       # dist/linux-x86_64/acola, dist/macos-x86_64/acola
scripts/build.sh buildhost linux-aarch64 macos-aarch64
scripts/build.sh buildhost freebsd-x86_64   # the FreeBSD agent; the host needs rustup's x86_64-unknown-freebsd target
scripts/build.sh buildhost packages   # dist/release: .tar.gz, .deb, .rpm for x86_64 and aarch64
```

`packages` also needs cargo-deb and cargo-generate-rpm on the host.

Without a client yet, bootstrap with a local `cargo build --release` and the agent built in a
container (Docker or a compatible engine), a static musl binary:

```sh
cargo build --release
scripts/build-linux.sh           # dist/linux-x86_64/acola
```

Copy the agent to the build host's `~/.acola/bin/acola-agent`. Without a file named, the client
asks the host for `uname -sm` and copies the agent for its system and architecture (Linux
`x86_64` or `aarch64`, FreeBSD `x86_64`, macOS `x86_64` or `aarch64`): itself on a client of that
system and architecture, else `acola-<system>-<arch>` beside it or `dist/<system>-<arch>/acola`:

```sh
target/release/acola --install buildhost
```

The copy replaces the installed agent only after it has run `agent --version` on the host,
which fails for a binary of the wrong system or a broken crypto build.

### Windows (experimental)

`acola_<version>_windows_x86_64.zip` and `acola_<version>_windows_aarch64.zip` hold `acola.exe`
and the agents, and need nothing else installed but Windows' OpenSSH client (an optional feature
of Windows). `acola.exe` is not signed: SmartScreen may warn when it first runs (More info → Run
anyway); compare the download with `SHA256SUMS` first (`Get-FileHash` in PowerShell).

Where Windows differs:

- `config.toml` is in `%APPDATA%\acola`, not `~/.config/acola`.
- Files have no executable bit there: one is executable on the build host when git's index says so,
  or when `exec = ["tools/*.sh"]` in `.acola` names it (patterns like `push_files`').
- The build runs at a path of the build host: `same_path` needs a client path that host can have.
- Every run opens new ssh connections: acola shares none there.
- Creating symlinks needs Developer Mode; names Windows cannot hold (`aux.txt`, `a:b`) are reported
  and acola exits 70.

The client's tests pass on Windows 11 and Windows Server 2025, on NTFS, ReFS and FAT32. Not
checked yet on a real Windows machine: whole builds to a Linux build host, Ctrl-C and closing the
console, UTF-8 output in a console, running as a standard user, and speed.

### The build host

The build host needs:

- Linux with `/dev/fuse` usable by your user and unprivileged user namespaces (kernel 4.18 or
  later mounts FUSE in a user namespace). Ubuntu 23.10 and later block them through AppArmor
  (`kernel.apparmor_restrict_unprivileged_userns=1`): an administrator adds a profile or relaxes it.
- util-linux `unshare`, and `sh`.

A FreeBSD build host (amd64, FreeBSD 15 or later) needs instead, set once by its administrator:

- `fusefs` and `nullfs` loaded (`fusefs_load="YES"` and `nullfs_load="YES"` in
  `/boot/loader.conf`), and `vfs.usermount=1` (`/etc/sysctl.conf`), so your user mounts the tree
  and the output directories without privileges. `/dev/fuse` is usable by every user by default.
- For the overlay mode: `unionfs` loaded (`unionfs_load="YES"`), the home directory on UFS, and
  a `unionfs` with the [fix for a panic on `rmdir`](https://github.com/freebsd/freebsd-src/pull/2697) (no FreeBSD release has it yet): on a stock
  kernel a build that removes an empty directory can crash the host. `overlay = true` in the
  host's entry of `~/.config/acola/config.toml` says the host has it, and `overlay = true` in
  `.acola` asks for the mode (it is not the default on FreeBSD). Unless both are set the mode
  is off; with `overlay = true` in `.acola` alone the build says why. A `unionfs` with the
  rename fix as well moves a renamed directory with its entries (see Overlay mode).
- What FreeBSD hosts lack: the tree's mounts are visible to your user's other processes during a
  build; builds of one tree on one host run one at a time; the client's path is off (the build
  runs at `~/.acola/work/<tree id>/src`, with the reason in `--stats`, and on stderr when the
  setting is explicit); no FUSE fast paths.

A macOS build host (macOS 12 or later; Intel or Apple silicon) needs instead:

- macFUSE 5, installed by an administrator, with its kernel extension allowed (System Settings,
  Privacy & Security, then a restart; on Apple silicon also reduced security). Its FSKit backend
  is not supported yet.
- Remote Login for ssh, or a connect command.
- What macOS hosts lack: as on FreeBSD, the tree's mount is visible to your user's other
  processes, builds of one tree run one at a time, and the client's path is off; a build process that leaves the build's process group and outlives its parent escapes the
  end of the build. Output directories stay on the host's disk as on Linux; the agent's file
  system serves them, so their files cost a FUSE request each instead of a mount's speed. The
  agent's file system also serves the overlay mode's union (below).

Nothing is installed on the host but the agent; it keeps its state in `~/.acola/`.

## Use

```
acola [--stats] [--trace-out FILE] [-R] [--keep-setid] [--ssh CMD | --connect CMD] [--agent PATH] HOST [--] CMD [ARG...]
```

- CMD runs in the same directory below the tree root as acola, with standard input from
  `/dev/null`. The tree root is the nearest directory up with a regular file
  `.acola` (a directory of that name, such as `~/.acola`, does not count) or with `.git`, else
  the current directory. An `.acola` above the git work tree does not count, so a git worktree
  or submodule inside another tree is a tree of its own.
- acola's exit status is the build's, 128 + N when signal N ended it or stopped the copy-back
  or the pull after it (255 for N of 127 or more), 70 when a result could not be sent back (the
  build host's disk is full, say) or written locally, or the build's output could
  not be written locally (what failed goes to standard error; a closed pipe, as in
  `acola … | head`, is not a failure), and 255 when the
  connection was lost, the agent sent an exit code outside 0–255, or acola failed here before
  the build ran (for example, it could not start its threads). A lost connection takes
  precedence; then 70, which replaces the build's status even when the build failed. A command
  that does not exist on the host gives 127.
- Ctrl-C, SIGTERM and SIGHUP go to the build's processes; whatever runs on 1 s later is killed.
  The same signal, during the build or after it, also stops the overlay mode's copy-back and
  the pull of `pull_files`, between two files: what is left waits for the next build. A second
  one ends acola at once (255): files still waiting for content are listed; queued results are
  dropped.
- `-R` serves the tree read-only: writes fail with EROFS, and nothing changes locally; acola
  refuses any result the agent sends and exits 255.
- Outputs arrive without setuid and setgid: the build host must not make a program here that
  runs as you or as your group. A file here that has them keeps them while its content stays as
  it was (a `chmod +x`, or a rewrite with the same content); a file the build rewrites loses
  them. Setgid on a directory stays. `--keep-setid` applies the bits as the
  build sets them.
- The build sees the tree at its path here (`/Users/you/work/proj`), so absolute paths the
  build writes into outputs (debug information, SwiftPM's resource bundle paths,
  `compile_commands.json`) are valid here. Only the build's mount namespace sees that path; the
  host's `/` gets nothing. Where the host has no such directory and you cannot write its parent
  (`/Users` on Linux), the build's `/` is a read-only copy of the host's, with your home, `/tmp`
  and the rest bound in as they are; under your home on the host, acola makes the missing
  directories, empty, and removes them with the tree's host state.
- `same_path = false` in `.acola`, or in a host's entry of `~/.config/acola/config.toml`
  (`.acola` wins), shows the build the tree at `~/.acola/work/<tree id>/src` instead, the same
  path on every run of the tree wherever the tree is here. A tree built before acola had the
  setting switches to your path at its next build; if that build fails on caches from the old
  path, remove them (such as `.build`).
- A path that would hide the host's home, `~/.acola` or a system directory (`/`, `/home`,
  `/usr`) is refused, and so is any path on a host without private mounts (FreeBSD, macOS): the
  build then runs at `~/.acola/work/<tree id>/src`. `--stats` says what the build got
  (`same_path: binds`, `direct`, or `off: REASON`); with `same_path = true` set, stderr says why
  it is off. When the path changes between runs (the setting changed, or the tree moved here),
  stderr names both paths: tools that cache absolute paths in output directories may rebuild or
  fail, and `acola --forget HOST` drops the tree's state on the host.
- Outside the overlay mode (the default on a Linux build host, see Overlay mode), files the
  build writes are kept on the host's disk and sent 100 ms after their last close; a
  file removed or replaced before then is never sent, and an output of 1 MiB or more that is
  unchanged locally is not sent again. acola exits after the last of them, unless a result
  cannot be applied (70) or the connection is lost (255).
- A file you change here while the build runs is kept. If the build then rewrites, truncates,
  touches, removes or renames over it, acola leaves your file as it is, lists it and exits 70.
  Content the build wrote for it goes beside it as `NAME.acola-build-ID`, also after a refused
  removal; after a refused truncation or touch, the build's later changes to it, content included,
  are skipped; a file it renamed over yours stays at its old name. A file saved as a new file
  renamed over the old one, as some editors do, counts as changed.

### Reaching the host

ssh is used as `ssh HOST`, with your ssh configuration. A different ssh command, or a command
that gives a shell on the host, comes from `--ssh CMD` / `--connect CMD`, else from the host's
entry in `~/.config/acola/config.toml`:

```toml
[hosts.buildhost]
ssh_command = "ssh -F ~/.ssh/build_config"

[hosts.vm1]
connect = ["virtctl", "ssh", "-n", "builds", "vmi/vm1", "--local-ssh=false", "--command"]
```

Over ssh each build has up to 3 connections of its own. acola keeps the first 6 to a host open for
10 minutes after their last session, so the next run starts without a new handshake, and those that
more builds at once opened for 1 minute. A macOS build host takes 42 ssh connections at a time and
closes any beyond that at once: about 14 builds.

### Toolchains on the host

The build gets the agent's environment (your login on the host), plus the variables your ssh
configuration sends (`SendEnv`; `LANG` and `LC_*` for a connect command). If the agent can read
`~/.acola/env/profile` on the host, the build's shell sources it before the command. The profile
puts the toolchains in `PATH`.

### Output directories

`pull_files` in `.acola` (TOML) in the tree root says what stays on the build host's disk
(`~/.acola/work/<tree id>/upper/`) and what of it comes back. Everything the build writes comes
back, except what a `!` entry keeps on the host; an entry without `!` after it takes some of that
back. Heavy intermediate output never crosses the wire, and stays for the next build.

```toml
pull_files = [
  "!target/",                                 # an output directory: stays on the host
  { pattern = "target/*/*", kind = "executable" },
  # Cargo's own directories: a pattern that names a directory names what is below it
  "!target/*/{deps,build,incremental,.fingerprint,examples}",
]
```

- A `!` entry ending in `/` or `/**` is an output directory; locally it is an empty directory.
  Its last component may be a glob (`"!cmake-build-*/"`, directories that exist before the
  build). `{ pattern = "!target/", marker = "pom.xml" }` is `target/` beside each `pom.xml`, at
  any depth (a walk of the whole tree through the mount before each build);
  `{ pattern = "!obj/", var = "KBUILD_OUTPUT" }` is `obj/` under the tree's output root, outside
  the tree, named to the build by the variable. Inside an output directory only what an entry
  without `!` names comes back; a `!` directory inside another one excludes there too.
  An agent of an earlier release reads `!` entries as exclusions only and keeps nothing on the
  host; the client warns of it.
- Any other `!` entry (`"!**/*.o"`, `"!config.log"`) keeps files on the host in the overlay mode
  only (Overlay mode); in plain mode it applies inside output directories, and acola warns of
  one that names files outside them, whose files then come back.
- `output_dirs` is refused, with the `pull_files` entries that replace it in the error.

The agent reads the list through the mount (`acola agent --output-dirs SRC`); on a macOS host
it takes the same list from the client and serves the directories itself. Presets are not wired
in yet. An invalid `.acola` fails the build with its error.

| Ecosystem | Kept on the host | Back again |
|---|---|---|
| Rust | `!target/` | as above |
| C/C++ | `!obj/`, `!bin/` | `bin` |
| Maven/Gradle | `!target/` / `!build/`, `!.gradle/` | `target/*.jar` / `build/libs` |
| SwiftPM | `!.build/` | `.build/*/debug/*.xctest` |
| npm/TS | `!node_modules/`, `!.next/cache/` | none: `dist/` is not kept |

What comes back from the host is applied at its own path, as if the build had run locally:

- Patterns are globs from the tree root, as in `push_files`: `**` crosses directories, `*`, `?`,
  `[...]` and `{a,b}` stay within one name. A pattern that names a directory names every file
  below it, so a bundle such as `Tests.xctest` comes back whole.
- `kind` takes a pattern's files of one kind only: `executable` (an execute bit or `.exe`, not a
  library), `library` (`.so`, `.so.N`, `.dylib`, `.dll`, `.a`, `.lib`, `.rlib`) or `artifact`
  (either). Without it, any file.
- An entry starting with `!` keeps, as `.gitignore` ignores: the last entry that names a file,
  or a directory above it, decides. In `push_files` a `!` entry excludes from what is pushed.
- An entry without `!` that names nothing kept on the host is warned of. Symlinks come back as
  symlinks.
- A file comes back about 100 ms after the build closed it or moved it into place, and again when
  the build writes it again (on FreeBSD one written within a moment of its directory's making waits
  for the build's exit; for the overlay mode there see below).
  On macOS one moved while it is open for writing waits for its close, and one with hard links for
  the build's exit unless this build made them all, at most 8 with plain ASCII names, and moved or
  removed none since. What is
  missing then, and every removal, follows the build's exit (a signal stops this between files;
  the next build pulls the rest and does the removals). Files are applied as any other result: a local file changed during the build is kept and the build's goes beside it (exit 70). A file
  the client already has with the same size, mtime and permissions is not sent again.
- A pulled file the build removed is removed locally while the local copy is still the one that
  came back; one the user changed stays, with a line on stderr.
- Files are copied as they are: absolute paths the build wrote into them (rpaths, debug info,
  SwiftPM's resource bundle paths) hold on the client only when the build ran at the tree's own
  path (`same_path`, above).
- Copying elsewhere, packaging or installing is the local side's job, after acola: kernel and
  FreeBSD installs go into an in-tree directory (`INSTALL_PATH`, `DESTDIR`) that `pull_files`
  names.

### Overlay mode

On a Linux build host the build runs on an overlay over the tree by default; on a FreeBSD or
macOS build host, `overlay = true` in `.acola` asks for it. `overlay = false` in `.acola` turns
it off. The build's writes go to the host's disk. A file comes back about 100 ms
after the build closed it or moved it into place, while the build runs; the rest comes back when
the build ends: deletions, symlinks, hard links, changes of mode only, and files of the tree that
the build also read. On FreeBSD a new file the build writes in place within a moment, without
moving it, also waits for the end: `unionfs` does not report its close.
So do files written or moved into a directory within a moment of the build's first write to it. What stays on the host can be file globs as well as directories:

```toml
pull_files = ["!target/", "!**/*.o"]
```

File globs apply only in this mode; without it their files come back. `overlay = false` in a
host's entry of `~/.config/acola/config.toml` turns the mode off for that host; on FreeBSD it is
off unless the entry has `overlay = true` (above). Where the host refuses the overlay, the build
runs without it, and says why when `.acola` asked for it. A Linux host whose kernel refused the
mode is not asked again by default for a day, or until its kernel changes; one build with
`overlay = true` asks at once. On Linux and macOS a directory of the tree that the build renames
fails with `EXDEV`, and `mv` copies it instead; so it does on FreeBSD with the
[`unionfs` rename fix](https://github.com/freebsd/freebsd-src/pull/2696) ([bug 126552](https://bugs.freebsd.org/bugzilla/show_bug.cgi?id=126552); no release has it
yet). Without that
fix the rename succeeds, but the build sees the directory empty under its new name; the local
directory stays, with a line on stderr, unless the build listed it first: then it is removed
here, as after `rm -r`. What the build put in the place of a directory that stays, or of a file in
one, goes beside it as `<name>.acola-build-<hex>`. A build that cannot live with this, or that
needs every result, deletions too, before it ends, takes `overlay = false`. A temporary file that
the build keeps for longer than 100 ms can show up here; it goes at the build's end. Builds of one tree in the mode run one at a
time on a host.

Hard links that were in the tree before the build split in this mode: when the build changes a
file through one name, or changes its mode or times, its other names keep the old file. Hard links
the build makes may come back as separate files with the same content. A build that changes such
files in place and reads them by another name takes `overlay = false`, where all names stay one
file.

The results of a build that was interrupted (Ctrl-C, a lost connection), as far as they had not
come back, are copied back at the next build's start. A file you changed meanwhile stays; the build's version goes beside it as
`<name>.acola-build-<hex>`. A directory the build removed stays whole if you changed anything in
it. If the build host restarted after such a build (acola cannot tell a power loss from a clean
restart), that build's results still on the host are dropped and listed, never sent. If the next build then fails,
acola prints how to drop the tree's host outputs, which may be torn (with any results an interrupted build left unsent):

```sh
acola --drop-outputs buildhost
```

In this mode acola syncs every result to disk before it confirms it, so a power loss of this
machine leaves no torn file; temporary files a killed run left are removed at the next run.
`--stats` adds an `overlay:` line. The mode and the plain one share the host's state, so a tree
can switch between them from one build to the next.

### Host state

A tree's state on the host (`~/.acola/work/<tree id>/`: output directories, staged results) is
removed after 30 days without a build, never while a build of the tree runs there. Where a tree's
folder is deleted here, such as a git worktree's, its state goes sooner: a build of any other tree
on that host removes it, in the background after the build, once the deleted tree is a day without
a build, or 7 days where an interrupted build left results that never came back. A folder that is
only unavailable (an unmounted disk, no permission) does not count as deleted. The tree
id is kept on this machine, not derived from the path: a moved or renamed tree keeps it. To
forget the tree here and its state on a host (it fails while a build of the tree runs there):

```sh
acola --forget buildhost
```

## Statistics and traces

`--stats` prints after the build's output: transport and cipher, the session's connections (the
ssh connection slot of lane 0 and of the bulk lanes: each session has its own, and a slot left
idle is taken again by the next session while it is open), round-trip time and rate, the
build host's clock offset, the
time the build waited on the network (metadata and data), requests and misses, content-store
hits, listings and files pushed ahead of the build (and how many pushed files the build read), results sent and skipped, files of
`pull_files` sent, unchanged, removed, left and failed (a line only when the tree has some), entries of git's index matched with the build's file
system (a line only when the build read one), deleted trees whose state the host now
removes (a line only when there are some), the FUSE options the build host's kernel did not grant (a line
only when there are some), the FUSE requests that reached the agent per opcode with the time to
their replies, largest first (summed over requests, so parallel requests can exceed the wall time
printed beside it), and messages and bytes per priority class each way.

Its last two lines are push hints. `chained reads` counts the waits on the link the build made
while mostly alone on it, so that it ran them one after another, for file contents and for
directory listings, with how much of each was serial, and how much of the build's time it spent
waiting on the link. `push_files hints` names up to three patterns for `.acola`'s `push_files`
that would remove most of that wait, with the seconds saved and the MB the push would send,
counting every file of the tree each pattern names that `push_files` and the hints before it do
not push already. When serial listing waits weigh at least as much as data waits and pass 1 s and 1% of
the build's time, it says instead to turn the breadth walk on, or, with it on, that the walk came
too late. With the walk off it adds that `push_files` needs it on and that files not listed
during the build are not counted. The shape of the lines:

```
chained reads: data N of N waits (S s, S s serial), listings N of N (S s, S s serial; N directory requests); serial wait S s, P% of S s
push_files hints: "**/Kconfig*" saves ~S s for M MB
```

The first line ends with `; N waits not logged` when the build host's log of waits was full. It
reads `chained reads: - (no waits from the agent)` with an agent from before this report, and
`chained reads: - (the connection ended before EXIT)` when the session was lost.

The estimate assumes each pushed file arrives before the build reads it and that the build host
keeps it: pushes that do not fit in the agent's store are dropped (`--stats`' `dropped`, with
its reasons).

`--trace-out FILE` writes a line per message: time, direction, type, name and body length. At
the end it adds a block after a `# push hints` line: a line per wait
(`T W data|listing WAIT_MS SERIAL_MS PATH`, T the wait's start in seconds on the build host) and
one per hint (`0 H SAVED_S BYTES FILES WAITS FILES_READ PATTERN`).

## Performance hints

acola suggests `push_files` patterns; `pull_files` you choose yourself.

- `push_files`: run the build once with `--stats` over the link you build on. Its last line,
  `push_files hints`, names up to three patterns for `.acola` with the seconds each would save
  and the MB it would push; acola suggests a pattern only when the time saved exceeds the time
  its push takes. It finds them from the reads the build made one after another on the link
  (name stems such as `**/Kconfig*`, extensions such as `**/*.mk`, subtrees such as
  `sys/conf/**`). When listing waits dominate it advises the breadth walk instead. Add the
  patterns, run again and compare `chained reads`; `--trace-out` lists every wait and every
  candidate (Statistics and traces).
- `pull_files`: no suggestions. The build host does not know which outputs you use on this
  machine. Start from the ecosystem table in Output directories; `--stats` reports what the
  pull sent (with its MB), found unchanged, removed, left (changed locally) and failed.
- Overlay mode: on by default on a Linux build host (Overlay mode); `--stats` has an
  `overlay: on` line when the build ran in it. For an in-tree build, `!` file globs in
  `pull_files` (`!**/*.o`) keep objects on the host, which output directories cannot: on a Linux kernel build
  that sent 59 % fewer bytes back. `overlay = false` when deletions and links must arrive before
  the build ends, or the build renames directories of the tree.

## Limits

- Build hosts run Linux on x86_64 or arm64 (aarch64), FreeBSD on x86_64, or macOS with macFUSE;
  the client runs on macOS, Linux and, experimental, Windows.
- ssh or a connect command only; direct sockets come later.
- Sources carry the client's mtimes and outputs the build host's: make, cargo and other tools that
  compare them need both clocks in step. With the build host's clock more than a second ahead of
  the client's, an edit right after a build can look older than its outputs and is not rebuilt.
  acola warns on stderr when the clocks are more than a second apart; sync both with NTP.
- Every run lists the directories it uses again: there is no metadata cache across runs yet.
  From the start of the build, acola pushes every directory listing of the tree to the host in
  the background (the working directory's first, output directories skipped), so the build
  rarely waits for one. `breadth = false` turns this off: in `.acola` for a tree, in a host's
  entry of `~/.config/acola/config.toml` for that host. `breadth_threads = N` in a host's entry
  walks with N threads (0 to 4, default 1; 0 turns it off). A listing is the tree as of when it was sent.
  `push_files = ["**/Kconfig*"]` in `.acola` also pushes the contents of the files these patterns
  name, after their listing and below the build's own reads: files a build reads one after another, such as Kconfig files or
  Makefiles. `**` crosses directories, `*` and `?` match within one name, and a pattern that names
  a directory names every file below it. Files over 256 KiB are skipped. The agent keeps pushed
  contents while they fit in its store without evicting anything and drops the rest, counted as
  `dropped` in `--stats`; a build reads a dropped file on demand. The push line gives the reasons for drops: `read first`
  (the build read the file on demand before its push arrived), `changed` (the file changed
  since its listing), `written by the build`, `no room` (the store is full), `not a file`
  and `not listed`. Turning the walk off
  turns this off too. Content read in a run is cached in the agent's RAM for that run, in its
  content store: min(25% of RAM, 4 GiB) by default; `store_size` in a host's entry of
  `~/.config/acola/config.toml` sets it for that host: a number of bytes or a string with a
  binary multiplier, K, M, G or T, with or without `iB` (`store_size = "8G"`); at least 64 MiB,
  at most half the host's RAM. When the store is full, a read evicts pushed files nobody has
  read yet first, oldest first, then the least recently used content; `--stats` gives the store's size and,
  after `never read`, how many pushed files were evicted unread.
- On a Linux build host, git in a build reads the tree's `.git/index` with the inode numbers and
  owner the build sees, for each file that is as the index records it, so `git status` does not
  read every tracked file again over the link. The client's own index does not change. Files
  edited after the build started are found when git first reads the index; an edit after that may
  show only once the build reads the file. An index the build itself writes, as with `git add`,
  comes back with the client's numbers, so the next `git status` on the client reads only the
  files the build changed. After an interrupted overlay build it comes back with the host's, and
  that `git status` reads every file once. A split index, a sparse index and one over 64 MiB, or
  over half the content store, are served as they are; `--stats` says so. `git_index = false` in
  `.acola` turns this off.
- The agent reads FUSE requests on one thread. `fuse_queues = N` in a host's entry of
  `~/.config/acola/config.toml` reads them on N threads, each with its own cloned `/dev/fuse`
  descriptor (0 to 256; 0 means one per CPU of the host; at most one per CPU). One was fastest
  on the corpus; more queues made a Linux build slower.
- The agent serves FUSE requests over `/dev/fuse`. FUSE over io_uring is compiled out until a
  `fuser` release has it (see the workspace `Cargo.toml`); an agent built with it uses one ring
  per reader wherever the host's kernel offers them (Linux 6.14 or later, with the `fuse`
  module's `enable_uring` set by root), and `--stats` gives the rings.
- Each session has its own connections: lane 0 for control and small reads, and bulk lanes for
  large reads, pushed contents and results, each over an ssh connection of its own brought up
  beside lane 0's. Those never ask for a password or a touch on the terminal: a host that needs
  one runs on lane 0 alone. `lanes = N` in a host's entry of `~/.config/acola/config.toml`, or
  `--lanes N`, sets the number of bulk lanes (2 by default).
- Standard input is `/dev/null`.

## Tests

`cargo test --workspace` runs the unit tests. `tests/smoke/smoke.sh ACOLA HOST` runs the smoke suite
through an acola against a host with cargo, make, a C compiler and go (`tests/smoke/workspace/` and the
prototype's examples).
