# Benchmark corpus: rules

How the corpus in [corpus.toml](corpus.toml) is built, queued, re-run and recorded in
[BENCHMARKS.md](BENCHMARKS.md); results up to 2026-12-25 on a 32-CPU builder are in
[BENCHMARKS-32cpu.md](BENCHMARKS-32cpu.md). The design is
[native-protocol design.md D27](../../openspec/changes/native-protocol/design.md#d27-benchmark-corpus-and-smoke-suite);
[baseline.sh](baseline.sh) runs the rows.

## A run

- Every timed build is a clean build of a fresh checkout, using every CPU of the builder.
- Download caches are warm: registries, Go modules, Maven's repository, npm and NuGet caches,
  Gradle's downloaded jars and wrapper. `warm` fills them once, untimed, after the row's clean
  step, so a failed earlier run leaves nothing behind for it.
- Build caches are empty: `clean` clears Go's build cache, Gradle's compiled caches (with the
  daemon stopped), and any target or object directory outside `$obj`. Build servers are
  stopped: Gradle's daemon, and .NET's MSBuild nodes and compiler server.
- Bun's cache is emptied too, since its rows measure Bun's install.
- The one exception to clean builds is an incremental build after an edit (native-protocol
  tasks 6.7 and 10.3, persistent-mode task 5.2).
- Outputs go to `$obj` on the build host where the tool allows it. Otherwise the row lists its
  output and package directories in `output_dirs`, written as `!DIR/` entries of `pull_files`
  into the tree's `.acola` before the warm-up. Rows that can do neither sit under "No output
  dirs on the host" in the table.
- The project's own build command is not changed to make a row pass without the maintainer's
  OK. A change that was approved is noted in a footnote.
- Toolchains are pinned to the versions the project asks for, installed in the user's
  `~/.acola/env`; nothing goes into the system without asking.
- A dropped row stays in `corpus.toml`, commented out with the reason, since `baseline.sh`
  runs every row by default.

## Columns

Local, LAN reverse sshfs, WAN reverse sshfs, LAN acola PoC, WAN acola PoC. Local, the tree
on the builder's own disk, is the baseline.

## The queue

- Corpus runs start only when the maintainer confirms them.
- One job at a time on the builder. Nothing else loads the builder or the link during a timed
  job: smoke runs, repros and agent installs go between two jobs.
- Order:
  1. re-runs;
  2. rows in table order, each in LAN reverse sshfs, LAN acola PoC, then WAN acola PoC;
  3. the long rows last: FreeBSD `buildworld`, then Linux `allmodconfig`;
  4. WAN reverse sshfs last of all, in the same row order.
- FreeBSD `kernel-toolchain` and `buildkernel` run back to back in one column, since
  `buildkernel` uses the toolchain in `obj-GENERIC`.
- Each run's logs are copied aside before the next run starts.

## Re-runs

- A cell whose run broke a rule above (a warm build cache, a missing output directory, a stale
  daemon) is re-run at the top of the queue. A difference only in downloads needs no re-run.
- A failure caused by the queue or the harness, not the build, is re-run and not recorded.
- After a fix in the prototype or in acola, failed cells are re-run. Cells that passed are
  re-run only on the maintainer's OK, and the versions table is updated with them.

## Recording

- A measured cell is "N s (+P%)" against Local, using the midpoint for a Local range.
- ❓ marks an acola time slower than reverse sshfs over the same link. A cell is marked once both
  times are in.
- "❌ failed" carries a footnote with the cause; "⚠️ N s" is a pass on a second attempt, also
  with a footnote. "…" is queued and "—" is not run.
- The Build cache column says "warm download", "cold" (Bun) or "—" (no download or build cache).
- Project cells carry the pinned version; the versions table gives sshfs's and acola PoC's.
- A footnote that loses its last reference is removed and the rest renumbered.
- An update names its commit only after the commit exists.
- Like the rest of the repository, no host names, usernames or home paths.
