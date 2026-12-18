# Tasks

Step S20. Needs native-protocol S5 and change freebsd-host (S19). Unit tests on any Unix; kernel and macFUSE behaviour on a macOS build host
with macFUSE installed by its administrator; the smoke suite from a Mac client to a macOS build
host over ssh.

## 1. Host checks

- [ ] 1.1 On a macOS build host with macFUSE 5: the helper protocol outside libfuse (descriptor, status, whether the status waits for INIT), `backend=fskit` through the helper, `daemon_timeout`, and how a mount left by a killed agent behaves and is removed; verify with a probe of the agent's mount code and record each [?] of design.md M1 and M2 with [v]. Waits for a working macFUSE (design.md M7)

## 2. Platform layer

- [x] 2.1 On change freebsd-host's cross-platform pieces (errno on the wire, agent selection by `uname -sm`, the FUSE owner): `Darwin` in the `uname -sm` mapping, macOS's zip release assets, the agent modules built on macOS, the descriptor and `statvfs` helpers portable to macOS; verify with unit tests of the mapping, the agent candidates and the zip, on macOS and on a Linux build host (2026-12-18: `the_agent_follows_the_host_system_and_architecture`, `a_macos_agent_comes_from_the_zip`)
- [ ] 2.2 `platform/macos.rs`: mounting through the helper (M1), the build's script and its process group, signals to the group, kill with descendants, the guard, `end_build`'s unmount and a stale mount removed (M2, M3); verify with unit tests of the helper's environment and arguments, the option string, the process-group and descendant walks against real child processes, and the script's notices with a fake agent. Unit tests done (2026-12-18: `platform::macos` tests); the mount, unmount and guard on a host wait for task 1.1
- [ ] 2.3 The refusals and substitutes of design.md M4: overlay refused to plain, `same_path` off with its reason, the output-directory notice, `kern.bootsessionuuid`, FSKit timeouts; verify with unit tests of each message and the boot id, and on a macOS build host that a local edit during a build is seen there with the kernel backend. Messages, same-path and boot id done (2026-12-18: `the_script_says_plain_and_why_and_runs_the_build`, `the_boot_id_is_the_boot_session`); FSKit timeouts set from the backend that mounted (`Build.invalidates`); the host check waits for task 1.1

## 3. End to end

- [ ] 3.1 The smoke suite from a Mac client to a macOS build host over ssh, with the kernel backend; verify every check passes or is skipped with its reason, and that no mount or process of a session is left after Ctrl-C, a dropped connection and a killed agent
- [ ] 3.2 Docs: native-protocol design.md D23's macOS column from M1–M5 and the [v] facts, its task 11.3's macOS half pointing here; `docs/usage.md` and README on macOS hosts and macFUSE; verify `openspec validate --all --strict`

## 4. Later environments

- [ ] 4.1 An Apple Silicon macOS build host: the smoke suite with the kernel backend (reduced security) and with the FSKit backend; record in design.md M1
- [ ] 4.2 Output directories kept on the host's disk, served by acola's file system (design.md M4): a change of its own; verify that `target` stays on a macOS build host and does not come back
- [ ] 4.3 task 5.9's comparison with the prototype on a macOS build host over a WAN link
