# Tasks

Step S20. Needs native-protocol S5 and change freebsd-host (S19). Unit tests on any Unix; kernel and macFUSE behaviour on a macOS build host
with macFUSE installed by its administrator; the smoke suite from a Mac client to a macOS build
host over ssh.

## 1. Host checks

- [x] 1.1 On a macOS build host with macFUSE 5: the helper protocol outside libfuse (descriptor, status, whether the status waits for INIT), `backend=fskit` through the helper, `daemon_timeout`, and how a mount left by a killed agent behaves and is removed; verify with a probe of the agent's mount code and record each [?] of design.md M1 and M2 with [v] (2026-12-18, kernel backend: design.md M7; the helper ignores `backend=fskit`, so FSKit moves to task 4.1)

## 2. Platform layer

- [x] 2.1 On change freebsd-host's cross-platform pieces (errno on the wire, agent selection by `uname -sm`, the FUSE owner): `Darwin` in the `uname -sm` mapping, macOS's zip release assets, the agent modules built on macOS, the descriptor and `statvfs` helpers portable to macOS; verify with unit tests of the mapping, the agent candidates and the zip, on macOS and on a Linux build host (2026-12-18: `the_agent_follows_the_host_system_and_architecture`, `a_macos_agent_comes_from_the_zip`)
- [x] 2.2 `platform/macos.rs`: mounting through the helper (M1), the build's script and its process group, signals to the group, kill with descendants, the guard, `end_build`'s unmount and a stale mount removed (M2, M3); verify with unit tests of the helper's environment and arguments, the option string, the process-group and descendant walks against real child processes, and the script's notices with a fake agent. (2026-12-18: `platform::macos` tests; on the host, the mount, `end_build`'s unmount, the guard after `kill -9` of the agent and a stale mount removed, design.md M7)
- [x] 2.3 The refusals and substitutes of design.md M4: overlay refused to plain, `same_path` off with its reason, the output-directory notice, `kern.bootsessionuuid`; verify with unit tests of each message and the boot id, and on a macOS build host that a client edit reaches the next build (acola serves each run's tree as it was at the start, on every host). Messages, same-path and boot id done (2026-12-18: `the_script_says_plain_and_why_and_runs_the_build`, `the_boot_id_is_the_boot_session`); host check 2026-12-18 (design.md M7)

## 3. End to end

- [x] 3.1 The smoke suite from a Mac client to a macOS build host over ssh, with the kernel backend; verify every check passes or is skipped with its reason, and that no mount or process of a session is left after Ctrl-C, a dropped connection and a killed agent (2026-12-18: 0 failed, 8 skipped with reasons; 2026-12-19 also on a macOS 26 VM; design.md M7)
- [x] 3.2 Docs: native-protocol design.md D23's macOS column from M1–M5 and the [v] facts, its task 11.3's macOS half pointing here; `docs/usage.md` and README on macOS hosts and macFUSE; verify `openspec validate --all --strict`

## 4. Later environments

- [ ] 4.1 macFUSE's FSKit backend: the agent mounts through `MFMount.framework` when the kernel extension is not loaded, with timeouts 0 (no invalidations); an Apple Silicon macOS build host: the smoke suite with the kernel backend (reduced security) and with FSKit, and FUSE invalidations with the kernel backend; record in design.md M1
- [x] 4.2 Output directories kept on the host's disk, served by acola's file system (design.md M4): a change of its own; verify that `target` stays on a macOS build host and does not come back (change fuse-outputs, task 2.1)
- [ ] 4.3 task 5.9's comparison with the prototype on a macOS build host over a WAN link
