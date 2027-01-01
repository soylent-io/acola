#!/bin/sh
# Package built binaries as release assets: package.sh TARGET [OUT]
# TARGET is linux-x86_64, linux-aarch64, macos-x86_64, macos-aarch64, freebsd-x86_64,
# windows-x86_64 or windows-aarch64. Every archive carries the agents for the other systems and architectures as acola-<os>-<arch> beside
# acola, so `acola --install` finds the one a host needs; they come from dist/<os>-<arch>/acola
# (scripts/build.sh). linux-*: .tar.gz, .deb and .rpm (cargo-deb, cargo-generate-rpm; any Linux
# machine). freebsd-*: .tar.gz. macos-*: .zip. windows-*: .zip, of acola.exe. Writes OUT/acola_<version>_<os>_<arch>.<ext>
# (default OUT: dist/release).
set -eu
cd "$(dirname "$0")/.."
target=${1:?usage: package.sh linux-x86_64|linux-aarch64|macos-x86_64|macos-aarch64|freebsd-x86_64|windows-x86_64|windows-aarch64 [OUT]}
out=${2:-dist/release}
case $target in
  linux-x86_64|linux-aarch64|macos-x86_64|macos-aarch64|freebsd-x86_64|windows-x86_64|windows-aarch64) ;;
  *) echo "package.sh: unknown target $target" >&2; exit 64 ;;
esac
version=$(scripts/version.sh)
# dpkg and rpm sort X.Y.Z~rcN before X.Y.Z; they reject or misorder "-".
pkg_version=$(printf '%s' "$version" | sed 's/-/~/')
os=${target%-*} arch=${target#*-}
name=acola_${version}_${os}_${arch}
stage=dist/stage/$name
bin=acola
[ "$os" != windows ] || bin=acola.exe
mkdir -p "$out"
out=$(cd "$out" && pwd)
rm -rf "$stage" && mkdir -p "$stage"
cp "dist/$target/$bin" README.md LICENSE "$stage/"
for agent in linux-x86_64 linux-aarch64 freebsd-x86_64; do
  [ "$target" = "$agent" ] || cp "dist/$agent/acola" "$stage/acola-$agent"
done
chmod 755 "$stage"/acola*
case $os in
  linux)
    tar -C dist/stage -czf "$out/$name.tar.gz" "$name"
    # The packages hold dist/pkg/acola (Cargo.toml's metadata); --target names their architecture.
    mkdir -p dist/pkg && cp "dist/$target/acola" dist/pkg/acola
    cargo deb -p acola --no-build --no-strip --target "$arch-unknown-linux-musl" --deb-version "$pkg_version" -o "$out/$name.deb"
    cargo generate-rpm -p crates/acola --target "$arch-unknown-linux-musl" -s "version = \"$pkg_version\"" -o "$out/$name.rpm"
    ;;
  freebsd) tar -C dist/stage -czf "$out/$name.tar.gz" "$name" ;;
  macos|windows) (cd dist/stage && rm -f "$out/$name.zip" && zip -qr "$out/$name.zip" "$name") ;;
esac
ls -l "$out"
