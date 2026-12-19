#!/usr/bin/env bash
# baseline.sh [-n] [-r CMD] [-c CACHE] CORPUS DIR [NAME...]: the corpus's cold builds. Clones each
# project into DIR at its pinned commit, warms its dependency caches once, then cleans the tree
# and times the build. Prints "name seconds exit" per project; logs go to DIR/logs.
# Without -r, on a build host from a copy on its disk (design.md D27's lower bound). With -r,
# warm, clean and build run through CMD, e.g. "acola HOST --", which runs a command in the
# current directory's tree on a build host. Dependency caches live in CACHE on the build host
# (default DIR/cache). With -n, only fetches and checks the sources.
# Optional fields: `output_dirs` lists directories kept on the host, written as `!DIR/` entries of
# `pull_files` in `.acola`; `output_rules` adds entries written there as they are
# (`{ pattern = '!bin/', marker = '*.csproj' }`); `push_files` lists
# patterns for `push_files` in `.acola` (`**/Kconfig*`); `src` names a checkout
# shared by several rows (default: the row's name),
# `shallow = "true"` fetches only the pinned commit. `tarball` and `sha256` take a release
# tarball instead of git; each run moves the previous tree to DIR/old and extracts it afresh.
# `$obj` is obj/<checkout> next to CACHE, on the build host, for build outputs outside the tree,
# empty at the start of each build;
# `$jobs` is the build host's CPU count.
# A field `KEY_OS` (OS: the build host's `uname -s` in lower case, e.g. `build_freebsd`) replaces
# KEY there; `skip` (or `skip_OS`) names why a row cannot build on that host, and skips it.
# `patch` names a patch file (relative to CORPUS's directory) applied to the tree for the
# clean step and the build, and reverted after them.
set -u
via=() c='' fetch=''
while getopts nr:c: o; do
	case $o in
	n) fetch=1 ;;
	r) read -ra via <<<"$OPTARG" ;;
	c) c=$OPTARG ;;
	*) exit 2 ;;
	esac
done
shift $((OPTIND - 1))
corpus=$(realpath "$1") dir=$2
shift 2
mkdir -p "$dir/logs"
dir=$(realpath "$dir")
c=${c:-$dir/cache}
[ ${#via[@]} -gt 0 ] || [ -n "$fetch" ] || mkdir -p "$c"
# shellcheck disable=SC2016 # expanded on the build host
env='export CARGO_HOME=$c/cargo GOPATH=$c/go GOCACHE=$c/go-build GOTOOLCHAIN=auto
export MAVEN_ARGS="-B -Dmaven.repo.local=$c/m2" GRADLE_USER_HOME=$c/gradle
export npm_config_cache=$c/npm BUN_INSTALL_CACHE_DIR=$c/bun
export NUGET_PACKAGES=$c/nuget DOTNET_CLI_HOME=$c/dotnet
export DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 obj jobs=$(getconf _NPROCESSORS_ONLN)'

# Runs corpus command $1 in the tree $src, on the build host.
run() {
	(cd "$src" && "${via[@]}" bash -c "c=$(printf %q "$c") obj=$(printf %q "$obj"); $env; eval \"\$1\"" bash "$1")
}

# The value of `key` in section `name` of the corpus: `key_$os` if the section has one.
field() {
	awk -v s="[$1]" -v k="$2" -v ko="$2_$os" '
		/^\[/ { in_s = ($0 == s); next }
		in_s && ($1 == k || $1 == ko) { f = $1; sub(/^[^=]*= *"/, ""); sub(/" *$/, ""); v[f] = $0 }
		END { if (ko in v) print v[ko]; else if (k in v) print v[k] }
	' "$corpus"
}

# config LIST RULES PUSH: writes the tree's .acola, which keeps LIST (paths, space-separated) and
# RULES (TOML inline tables) on the build host and pushes the contents of files matching PUSH
# (patterns, space-separated) ahead of the build. With all empty it removes a .acola an earlier
# row left, which a tarball's re-extract keeps.
config() {
	[ -n "$1$2$3" ] || {
		rm -f "$src/.acola"
		return 0
	}
	set -f # split, never glob
	# shellcheck disable=SC2086 # plain relative paths and patterns without spaces
	{
		[ -z "$1$2" ] || printf 'pull_files = [%s%s]\n' "${1:+$(printf "'!%s/', " $1)}" "$2"
		[ -z "$3" ] || printf 'push_files = [%s]\n' "$(printf "'%s', " $3)"
	} >"$src/.acola"
	set +f
}

names=("$@")
[ ${#names[@]} -gt 0 ] || mapfile -t names < <(sed -n 's/^\[\(.*\)\]$/\1/p' "$corpus")

src=$dir obj=$dir os=$(uname -s)
if [ -z "$fetch" ]; then
	# Memory: hw.memsize on macOS, hw.physmem on FreeBSD, /proc/meminfo on Linux.
	# shellcheck disable=SC2016
	host=$(run 'echo "host: $(uname -s) $(getconf _NPROCESSORS_ONLN) CPUs, $(($({ sysctl -n hw.memsize || sysctl -n hw.physmem || awk "/^MemTotal/ {print \$2 * 1024}" /proc/meminfo; } 2>/dev/null | head -1) >> 30)) GiB"' 2>&1 | sed -n 's/^host: //p')
	os=${host%% *} host=${host#* }
	echo "# $(date -u +%FT%TZ) $host"
fi
os=$(printf %s "$os" | tr '[:upper:]' '[:lower:]')
for n in "${names[@]}"; do
	tree=$(field "$n" src)
	tree=${tree:-$n}
	src=$dir/src/$tree log=$dir/logs/$n
	skip=$(field "$n" skip)
	if [ -n "$skip" ]; then
		echo "$n - skip: $skip"
		continue
	fi
	obj=${c%/*}/obj/$tree
	[ ${#via[@]} -gt 0 ] || [ -n "$fetch" ] || mkdir -p "$obj"
	commit=$(field "$n" commit) url=$(field "$n" tarball)
	if [ -n "$url" ]; then
		# A release tarball: fetched once and checked, re-extracted as the clean step.
		tar=$dir/dl/${url##*/}
		[ -e "$tar" ] || { mkdir -p "$dir/dl" && curl -sSfL -o "$tar.part" "$url" && mv "$tar.part" "$tar"; }
		[ "$(sha256sum <"$tar" | cut -d' ' -f1)" = "$(field "$n" sha256)" ] || {
			echo "$n - checksum"
			continue
		}
		if [ -n "$fetch" ] && [ -e "$src" ]; then
			echo "$n $(field "$n" sha256)"
			continue
		fi
		if [ -e "$src" ]; then mkdir -p "$dir/old" && mv "$src" "$dir/old/$tree.$(date +%s)"; fi
		mkdir -p "$src" && tar -C "$src" --strip-components=1 -xf "$tar" || {
			echo "$n - extract"
			continue
		}
	elif [ ! -d "$src/.git" ]; then
		if [ "$(field "$n" shallow)" = true ]; then
			git init -q "$src" && git -C "$src" fetch -q --depth 1 "$(field "$n" repo)" "$commit" \
				>"$log.clone" 2>&1 && git -C "$src" checkout -q FETCH_HEAD
		else
			git clone -q --recurse-submodules "$(field "$n" repo)" "$src" >"$log.clone" 2>&1 &&
				git -C "$src" checkout -q "$commit" &&
				git -C "$src" submodule update -q --init --recursive
		fi || {
			echo "$n - clone"
			continue
		}
	fi
	if [ -z "$url" ] && [ "$(git -C "$src" rev-parse HEAD)" != "$commit" ]; then
		echo "$n - not at $commit"
		continue
	fi
	if [ -n "$fetch" ]; then
		echo "$n ${commit:-$(field "$n" sha256)}"
		continue
	fi
	# A patch for this host, applied unless it already is.
	patch=$(field "$n" patch)
	patch=${patch:+${corpus%/*}/$patch}
	if [ -n "$patch" ] && ! git -C "$src" apply --reverse --check "$patch" 2>/dev/null &&
		! git -C "$src" apply "$patch" 2>"$log.patch"; then
		echo "$n - patch"
		continue
	fi
	# The clean step, with a fresh $obj: the previous one is moved aside, to $obj.old.<time>.
	clean=$(field "$n" clean)
	clean="${clean:-true}"' && { [ ! -e "$obj" ] || mv "$obj" "$obj.old.$(date +%s)"; }'
	# .acola: a remote build keeps these paths on the build host's disk. Written before each clean,
	# so a stale one the agent rejects cannot fail it, and again after, as the clean may remove it.
	output_dirs=$(field "$n" output_dirs) output_rules=$(field "$n" output_rules)
	push_files=$(field "$n" push_files)
	warm=$(field "$n" warm)
	if [ -n "$warm" ] && [ ! -e "$src.warm" ]; then
		# Cleaned first too, so a failed earlier run leaves nothing behind for the warm-up.
		config "$output_dirs" "$output_rules" "$push_files"
		run "$clean" >"$log.clean" 2>&1 || {
			echo "$n - clean"
			continue
		}
		config "$output_dirs" "$output_rules" "$push_files"
		run "$warm" >"$log.warm" 2>&1 || {
			echo "$n - warm"
			continue
		}
		touch "$src.warm"
	fi
	config "$output_dirs" "$output_rules" "$push_files"
	run "$clean" >"$log.clean" 2>&1 || {
		echo "$n - clean"
		continue
	}
	config "$output_dirs" "$output_rules" "$push_files"
	start=$EPOCHREALTIME
	run "$(field "$n" build)" >"$log.build" 2>&1
	rc=$?
	end=$EPOCHREALTIME
	[ -z "$patch" ] || git -C "$src" apply --reverse "$patch"
	awk -v n="$n" -v s="$start" -v e="$end" -v rc="$rc" 'BEGIN { printf "%s %.1f %d\n", n, e - s, rc }'
done
