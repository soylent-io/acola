# Tasks

Step S22, after macos-overlay. Unit tests on any Unix; the smoke suite from a client to a macOS
build host.

## 1. Union

- [x] 1.1 The executor and one-shot futures (design.md A1): first poll on the caller's thread, then on executor threads when woken; verify with unit tests (an answer at once, an answer later from another thread, a wake during a poll)
- [x] 1.2 `Union` and `Lower` async, copy-up claims as futures (A1, A2), the adapter without the worker pool; verify with the union's unit tests and one where many lookups wait on a lower layer that holds its answers while an upper read is answered
- [x] 1.3 The smoke suite from a client to a macOS build host in the overlay mode: 0 failed, no overlay skip; and macos-overlay task 2.3's comparison again (counter: wall time of a clean and a no-op build; design.md Measurement)
- [x] 1.4 Nodes go (A3): forgotten nodes no node below and no open listing holds; verify with a unit test (a tree looked up, listed and forgotten leaves the root, every lower lookup given back)
