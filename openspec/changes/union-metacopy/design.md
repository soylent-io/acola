# Design: metadata-only copy-up

## Context

- [v] `Union::setattr` calls `upper_place`, which copies the file whole before it sets a mode
  or times (`union.rs`, read 2026-12-19).
- [v] An open for writing or with `O_TRUNC` copies the file whole, then truncates it (`open`,
  read 2026-12-19).
- [v] The copy-back takes an upper file with the client's size and mtime as the client's own
  (`same_as_upper` compares kind, size and mtime), so a mode-only change is dropped
  (`overlay.rs`, read 2026-12-19). This holds on Linux and FreeBSD hosts too.
- [?] Linux overlayfs refuses `metacopy=on` with `userxattr`, which the unprivileged mount
  needs (task 2.2 tries the mount on a Linux build host), and FreeBSD's unionfs copies a file
  whole on any setattr but a truncation to 0 (task 3.1 reads `unionfs_setattr`). Then only the
  agent's own union can avoid the copy.

## C1. Metadata copies

- A setattr that changes only mode, atime or mtime of a file the upper layer does not have makes
  a metadata copy: a file in the upper layer at the same path, with the lower file's size as a
  hole (`ftruncate`, no data written), the new mode and times, and `user.overlay.metacopy`.
- The stub's `stat` is the file's: size, mode and times need no lower call.
- [?] APFS keeps a file grown by `ftruncate` sparse, so a stub takes no data blocks (task 1.1
  checks the allocated size on a macOS build host).
- Directories, symlinks and the directories above a file are copied as today: they have no
  content to save.

## C2. Reading and completing a metadata copy

- A node in the upper layer with `user.overlay.metacopy` keeps its lower node, as a merged
  directory does today. A read-only open of it reads the lower file.
- What needs the content in the upper layer completes the copy: an open for writing, a
  truncation to a size other than 0, a rename and a hard link. The content goes into a temporary
  file, which takes the stub's mode and times and replaces the stub; the xattr goes with it.
- A rename and a link complete first because the stub finds its content by its path: after a
  rename the lower file at its new path is another one (overlayfs needs `redirect_dir` for this,
  which the union does not have). A stub therefore always sits at its lower file's path, also
  after an interrupted build.
- An open with `O_TRUNC` and a truncation to 0 of a file only in the lower layer, or of a stub,
  make an empty upper file: no content is read.
- A copy-up claim covers completing a copy as it covers a copy-up.

## C3. Copy-back

- `Meta` says whether an upper file is a metadata copy. The copy-back sends a stub's mode and
  mtime to the client as a SETATTR through `Client::attrs`, never its content.
- `Seen` gains the client file's mode; `same_as_upper` compares it for files. A mode-only change
  then comes back on every host.
- A stub whose client file changed since the build read it is a conflict: the client's file
  stays and the stub goes, since the build changed only its attributes. The conflict is
  reported as other conflicts are.

## Risks

- [The client edits a file after the build changed its mode] → the stub keeps the size it had,
  and a read sees the new content cut or padded to it; the copy-back reports a conflict. A
  file copied whole reads its old content instead; both are edits during a build.
- [A stub read before its content is complete] → no read goes to the stub's own data: a
  read-only handle opened on a stub reads the lower file, also after another request completes
  the copy, and a new handle reads the completed file.
- [Hosts with no sparse files] → a stub's blocks cost disk space but no transfer; C1's check
  says whether macOS needs anything else.
