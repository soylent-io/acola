#!/bin/sh
# Usage: publish-crate.sh OWNER (-a | CRATE...)
# First publish of crates to crates.io (docs/releasing.md), from a clean checkout of the release tag
# after `cargo login` with a token that may publish and change crate settings. -a takes every
# publishable workspace crate not yet on crates.io, in dependency order. For each crate: publishes it unless this version is
# already up, adds OWNER (a GitHub user or github:soylent-io:<team>), and enables trusted publishing
# from release.yml. Each step is skipped when already done, so a rerun resumes.
set -eu
cd "$(dirname "$0")/.."
[ $# -ge 1 ] || { sed -n 2p "$0" | sed 's/^# //' >&2; exit 2; }
owner=$1; shift
[ $# -gt 0 ] || { sed -n 2p "$0" | sed 's/^# //' >&2; exit 2; }
version=$(scripts/version.sh)
tag=v$version
api=https://crates.io/api/v1
ua="acola publish-crate.sh"

if [ "$1" = -a ]; then
  # Publishable workspace crates, each after the workspace crates it depends on.
  all=$(cargo metadata --no-deps --format-version 1 | jq -r '
    [.packages[] | select(.publish != []) | {name, deps: [.dependencies[] | select(.path and .kind != "dev") | .name]}]
    | . as $p | [$p[].name] as $ws
    | def order($done): ($p | map(select(.name | IN($done[]) | not))) as $left
        | if $left == [] then $done
          else ($left | map(select(all(.deps[]; (IN($ws[]) | not) or IN($done[]))))) as $ready
            | if $ready == [] then error("dependency cycle") else order($done + [$ready[].name]) end
          end;
      order([])[]')
  set --
  for c in $all; do
    curl -fsS -A "$ua" -o /dev/null "$api/crates/$c" 2>/dev/null || set -- "$@" "$c"
  done
  [ $# -gt 0 ] || { echo "every workspace crate is on crates.io"; exit 0; }
  echo "not yet on crates.io: $*"
fi

[ -z "$(git status --porcelain --untracked-files=no)" ] || { echo "publish-crate.sh: the tree is not clean" >&2; exit 1; }
[ "$(git rev-parse HEAD)" = "$(git rev-parse "$tag^{commit}" 2>/dev/null)" ] ||
  { echo "publish-crate.sh: HEAD is not $tag" >&2; exit 1; }
# A client from crates.io fetches its agent from this release; a draft serves no files.
[ "$(gh release view "$tag" --json isDraft --jq .isDraft)" = false ] ||
  { echo "publish-crate.sh: GitHub release $tag is missing or a draft" >&2; exit 1; }
token=$(sed -n '/^\[registry\]/,/^\[/s/^token = "\(.*\)"$/\1/p' "${CARGO_HOME:-$HOME/.cargo}/credentials.toml")
[ -n "$token" ] || { echo "publish-crate.sh: no token; run cargo login" >&2; exit 1; }

get() { curl -fsS -A "$ua" -H "Authorization: $token" "$api/$1"; }

for crate in "$@"; do
  echo "== $crate"
  if curl -fsS -A "$ua" -o /dev/null "$api/crates/$crate/$version" 2>/dev/null; then
    echo "$version already published"
  else
    cargo publish -p "$crate" --dry-run
    printf 'publish %s %s? [y/N] ' "$crate" "$version"
    read -r answer
    [ "$answer" = y ] || exit 1
    cargo publish -p "$crate"
  fi

  login=${owner#github:}; login=${login#*:}
  if get "crates/$crate/owners" | jq -e --arg l "$owner" --arg t "$login" \
    '.users | any(.login == $l or .login == ("github:" + $l) or .name == $t)' >/dev/null; then
    echo "owner $owner already set"
  else
    cargo owner --add "$owner" "$crate"
  fi

  if get "trusted_publishing/github_configs?crate=$crate" | jq -e \
    '.github_configs | any(.repository_owner == "soylent-io" and .repository_name == "acola" and .workflow_filename == "release.yml")' >/dev/null; then
    echo "trusted publishing already set"
  else
    jq -n --arg c "$crate" '{github_config: {crate: $c, repository_owner: "soylent-io",
      repository_name: "acola", workflow_filename: "release.yml", environment: null}}' |
      curl -fsS -A "$ua" -H "Authorization: $token" -H "Content-Type: application/json" \
        --data-binary @- "$api/trusted_publishing/github_configs" >/dev/null
    echo "trusted publishing enabled"
  fi
done

cat <<EOS

Next, by hand:
  1. cargo logout, and delete the token on crates.io.
  2. gh variable set CRATES_IO_PUBLISH --body true
EOS
