# acola's build script on FreeBSD (change freebsd-host), run by the agent as
#   sh -c SCRIPT acola-build AGENT WORK MODE SAME_PATH CWD CMD...
# The agent has mounted the tree on WORK/src. fd 3 says which MODE the build got: always
# `plain` (design.md H6), also left in `$work/overlay/mounted`. SAME_PATH is the agent's request
# for the client's path, which is off here (H7).
set -eu
agent=$1 work=$2 mode=$3 same_path=$4 cwd=$5
shift 5
# platform::SRC_DIR and RUN_DIR.
src=$work/src
run=$work/run

for old in .acola-scratch .acola.toml; do
	[ -f "$src/.acola" ] || [ ! -f "$src/$old" ] ||
		echo "acola: $old is no longer read; output_dirs and the settings go in .acola (TOML)" >&2
done

[ "$mode" != overlay ] ||
	echo "acola: the overlay mode is off on this host: FreeBSD hosts have no overlay file system acola can use" >&2
printf 'plain\n' >"$work/overlay/mounted"
printf 'plain\n' >&3
exec 3>&-

# The tree's output directories (.acola), kept on this host's disk in the upper directory, as
# on Linux (overlay-mode V12), by nullfs (H8). The agent unmounts them when the build ends; one
# that a symlink leads out of the tree stays the client's, as a mount there would outlive it.
if [ -f "$src/.acola" ]; then
	"$agent" agent --output-dirs "$src" >"$run/output-dirs"
	real_src=$(realpath "$src")
	while IFS= read -r p; do
		mkdir -p "$work/upper/$p"
		[ -d "$src/$p" ] || mkdir -p "$src/$p"
		case $(realpath "$src/$p") in
		"$real_src"/*) mount -t nullfs "$work/upper/$p" "$src/$p" ;;
		*) echo "acola: output directory $p leads out of the tree; it is not kept on this host" >&2 ;;
		esac
	done <"$run/output-dirs"
fi

base=$("$agent" agent --same-path "$work" "$src" "$same_path")
cd "$base/$cwd"
rc=0
"$agent" agent --exec "$@" </dev/null || rc=$?
exit "$rc"
