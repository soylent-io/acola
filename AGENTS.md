# Agent rules

acola runs a build on a remote Unix host with FUSE against the source tree on the local machine, without copying the tree there. Project context, host rules and the rules for specs and tasks are in `openspec/config.yaml`; the crate layout is native-protocol design.md D14 and `Cargo.toml`. Plan new work as an OpenSpec change.

## Workflow per change

1. Implement.
2. `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` must pass; `openspec validate --all --strict` must pass; the smoke suite runs as `openspec/config.yaml` says.
3. Simplify the change's code (reuse, clarity, efficiency); re-run the tests.
4. Review the diff for bugs, without a limit on the number of findings, fix every real finding, re-run the tests. Repeat until a review finds no new real findings, for at most 5 rounds; if real findings remain after round 5, ask the maintainer whether to run more rounds. A finding already examined and rejected as not real, with the reason recorded in the session report, does not count again.

## Writing style

- Keep commit messages, PR descriptions and code comments short and precise.

## Build hosts

- Builds and tests run on the development host (`openspec/config.yaml` says which hosts are which).
- The builder VM is for benchmarks and performance gates only: never run other builds or tests there.

## Public repository

- The repository is public. Never commit private names: host names, usernames, home paths, keys, company or customer names.
- Hosts and machines are never named in the repo. Specs, designs and tasks say the client, the build host and the agent, and name the kind of environment a task needs; only `openspec/config.yaml`'s context maps those kinds to the environments available now.
- Push only at milestones, after checking the commits for private names.

## Git

- Never push or force-push without the maintainer's explicit approval for that push.
- A commit made with an AI tool ends with an `Assisted-by:` trailer naming it, e.g. `Assisted-by: Claude Opus 5.5`. `Co-Authored-By` is only for a human co-author.

## Testing

- Unit tests wherever possible: keep logic in pure functions or behind traits with fakes (clock, filesystem, transport, process launcher).
- Checks on a real host only for kernel or OS behaviour that can't be simulated, and always alongside a unit test where one is possible.
