#!/bin/sh
# Build acola through acola on a Linux build host: build.sh HOST [TARGET ...]
# TARGET is linux-x86_64 or linux-aarch64 (static musl, as released; linux = linux-x86_64),
# macos-x86_64, macos-aarch64 or freebsd-x86_64 (the FreeBSD agent), or packages: both Linux
# binaries and the FreeBSD agent, then scripts/package.sh's .tar.gz, .deb and .rpm for each Linux
# architecture in dist/release. All are cross-built with cargo-zigbuild into dist/<target>/acola.
# Cargo's target directory stays on the host, one per local checkout (~/acola/target/<checkout>),
# so only the results come back and worktrees never share build state. The host needs rustup with
# the musl, darwin and FreeBSD targets, zig, cargo-zigbuild, cargo-deb and cargo-generate-rpm, set
# up by ~/.acola/env/profile.
set -eu
[ $# -ge 1 ] || { echo "usage: build.sh HOST [linux-x86_64|linux-aarch64|macos-x86_64|macos-aarch64|freebsd-x86_64|packages ...]" >&2; exit 64; }
host=$1; shift
[ $# -gt 0 ] || set -- linux macos-x86_64
cmds='' built=''
build() {
  case " $built " in *" $1 "*) return ;; esac
  built="$built $1"
  cmds="$cmds cargo zigbuild --release --locked -p acola --target $2 && mkdir -p dist/$1 && cp \$T/$2/release/acola dist/$1/acola &&"
}
for t in "$@"; do
  case $t in
    linux) build linux-x86_64 x86_64-unknown-linux-musl ;;
    linux-x86_64|linux-aarch64) build "$t" "${t#linux-}-unknown-linux-musl" ;;
    macos-x86_64|macos-aarch64) build "$t" "${t#macos-}-apple-darwin" ;;
    freebsd-x86_64) build "$t" x86_64-unknown-freebsd ;;
    packages)
      for a in x86_64 aarch64; do build "linux-$a" "$a-unknown-linux-musl"; done
      # Each archive carries the FreeBSD agent too.
      build freebsd-x86_64 x86_64-unknown-freebsd
      cmds="$cmds scripts/package.sh linux-x86_64 && scripts/package.sh linux-aarch64 &&" ;;
    *) echo "build.sh: unknown target $t" >&2; exit 64 ;;
  esac
done
cd "$(dirname "$0")/.."
name=$(basename "$(pwd -P)")
exec "${ACOLA:-acola}" "$host" -- sh -c '
  [ ! -r "$HOME/.acola/env/profile" ] || . "$HOME/.acola/env/profile"
  PATH=$HOME/.acola/env/bin:$PATH
  T=$HOME/acola/target/$1; export CARGO_TARGET_DIR=$T
  mkdir -p dist &&'"$cmds"' true' build "$name"
