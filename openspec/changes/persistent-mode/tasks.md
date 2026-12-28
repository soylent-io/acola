# Tasks

Starts after native-protocol's M6 and change reconnect. Steps follow design.md, Migration Plan. Gates run now from an
older Intel Mac client to a Linux build host over a WAN link (`openspec/config.yaml` maps these kinds to what is available); group 6 repeats them in other environments and blocks no step.

## 1. Groundwork

- [ ] 1.1 Over a WAN link, from an older Intel Mac client to a Linux build host (modern machines: task 6.1), measure one-shot costs per build (session open, agent start and mount, first flight) and FUSE requests per build for each corpus project, and the gain of a warm build daemon for a JVM build (tool and project chosen with the user); verify each number is recorded with [v] in design.md, "What persistent mode saves"
- [ ] 1.2 In a persistent session on a Linux build host, edit a source file locally between two builds with a kept tool daemon: Gradle with file-system watching, Bazel with `--watchfs`, `tsc --watch`, and a plain inotify watcher; verify for each whether the second build saw the edit, record the results in design.md D3 [v], and set D4's default for `keep_processes`
- [ ] 1.3 On each Linux build host at hand, without changing anything: logind's `KillUserProcesses` and linger for the user, whether `/run/user/$UID` survives the end of the last ssh session, whether `ssh -L` forwards to a Unix socket under `~/.acola/run/`, and whether `/proc/pressure/memory` exists; verify each is recorded with [v] in design.md D1, D4 and D6

## 2. Local daemon and client

- [ ] 2.1 `acola --daemon`: per-user socket in a 0700 directory, peer uid check, start on demand under a lock, version exchange and replacement of an older daemon; verify with tests that another uid is refused, that two clients starting at once leave one daemon, and that a newer client replaces an older daemon after its running build ends
- [ ] 2.2 Thin client: command, arguments, environment, working directory, output streams, signals, exit codes (128 plus the signal); verify the local-daemon "Thin client" scenarios, and native-protocol's remote-build scenarios run through the daemon
- [ ] 2.3 Command forms (design.md D10) and the one-line fallback to one-shot when the daemon cannot start; verify each local-daemon "Command forms" scenario, and that `--mode persistent` exits with an error when the daemon cannot start
- [ ] 2.4 Watchers: FSEvents with `FSEventStreamFlushSync` at RUN on macOS; inotify on Linux, with a scan when watches run out or the queue overflows; verify that a file saved 1 ms before `acola CMD` is read by the build in 1000 of 1000 runs, on macOS and on Linux
- [ ] 2.5 `acola --status` and `acola --end [--all]`; verify the "Status and end" scenario

## 3. Persistent remote sessions

- [ ] 3.1 The agent's persistent mode: one agent per user, control socket under `~/.acola/run/`, session holders with their namespaces, mount and state; verify the "Second build" scenario with `--stats` (no ssh session, no mount, no content requests for unchanged files)
- [ ] 3.2 RUN, SIGNAL, IO and EXIT with build ids, IO in the demand classes; verify the "Two terminals" scenario, and that a build's output is not delayed by a push running at the same time (demand round trip within the idle RTT plus 20 ms)
- [ ] 3.3 The barrier at RUN (design.md D3), kernel caches included, and validation after a watcher gap; verify task 2.4's test against the build's own `stat` and `cat`, and the "Edits while the daemon was down" scenario
- [ ] 3.4 `keep_processes`: kept processes in the session's PID namespace, killed at session end; with it off, one PID namespace per build; verify both scenarios of "Processes left by a build"
- [ ] 3.5 Content ids: BLAKE3 per file sent, the set of ids the host holds, REF and DROP, one RAM store per agent shared by the user's sessions; verify the "Branch switch and back" and "Second worktree" scenarios with `--stats`
- [ ] 3.6 Limits: RAM limit with LRU, dropping under memory pressure, idle end, `max_sessions`; verify the "Over the limit" scenario, and that 1 minute after the idle limit the agent has exited or holds no content
- [ ] 3.7 Push on save (design.md D5); verify the "Edited files arrive before the build" scenario

## 4. Connections

- [ ] 4.1 Persistent ssh connection through change reconnect's lanes, for running builds and idle sessions, and session tokens in the daemon's state file (design.md D8); verify the "Connection lost in persistent mode", "Drop between builds" and "Daemon restarted" scenarios
- [ ] 4.2 ssh forwarding of the agent socket to a detached agent; verify the "ssh forwarding" scenario and the native smoke suite through it
- [ ] 4.3 The persistent agent as native-protocol's listener (D17), and direct reconnects; verify the "Direct reconnect" scenario through an ssh-forwarded port to a Linux build host (an open port: task 4.6)
- [ ] 4.4 One connection per host for all sessions, sessions taking turns within a class; verify the "Two trees" scenario on a Linux build host
- [ ] 4.5 The waiting time for sessions with and without a running build; verify the "Client away too long" scenario with `reconnect_minutes = 1`
- [ ] 4.6 On a host with an open port: verify the "Direct reconnect" scenario without ssh

## 5. Statistics, metrics and gate

- [ ] 5.1 `--stats` additions and daemon metrics (design.md D12); verify the project-requirements "Build through the daemon" scenario, and project-requirements task 1.3 for the daemon
- [ ] 5.2 Gate, from an older Intel Mac client to a Linux build host over a WAN link, for each corpus project: edit one source file and rebuild, 5 times in persistent mode and 5 times one-shot (counters: wall time and bytes sent); persistent mode must be faster on every project, and `acola true` in a warm session must finish within one round trip plus 100 ms. Verify that project-requirements tasks 1.1 and 1.2 pass with persistent mode, and record the tables and the chosen defaults in design.md

## 6. Later environments (no step waits for these)

- [ ] 6.1 From an Apple Silicon Mac and a modern Intel machine: task 1.1's measurements and task 5.2's gate; record the tables in design.md
- [ ] 6.2 On a FreeBSD and a macOS build host (native-protocol design.md D23): the persistent agent, kept processes found by the reaper or process group, memory pressure from that system's counters; verify the "Second build" scenario and task 2.4's check
