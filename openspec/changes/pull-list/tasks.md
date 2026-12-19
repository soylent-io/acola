# Tasks: one pull list

Environment: the client and a Linux build host; FreeBSD and macOS build hosts in group 5.

## 1. Model

- [x] 1.1 `acola-tools`: the list (L1) with `!` entries as kept entries, the table forms (L4), `output_dirs` refused with its replacement and `outputs` dropped (L5), presets' directories ahead of the user's (L6); verify with unit tests of the plan for each form and the warnings
- [x] 1.2 The plan's output directories and file globs derived from the `!` entries by mode (L2, L3), directories inside others not mounted; verify with unit tests

## 2. Client

- [x] 2.1 RUN's `outputs` and `output_globs` from the plan, unchanged on the wire; the plain-mode warnings on stderr once per run; verify with the client's unit tests

## 3. Docs and specs

- [x] 3.1 `docs/usage.md` (Output directories, Overlay mode, Pulled files, Performance hints, the ecosystem table) in the new form; overlay-mode's "Host outputs by pattern" and pull-files' "Pull patterns" and "Pull files from output directories" reworded to point here; verify the examples run as written against a Linux build host
- [x] 3.2 The smoke suite's `.acola` files and printf'd settings in the new form; verify the suite passes against a Linux build host, in the mode and with `overlay = false`

## 4. Checks

- [x] 4.1 Every scenario of the `pull-list` spec against a Linux build host

## 5. Later environments

- [x] 5.1 The smoke suite against FreeBSD and macOS build hosts
