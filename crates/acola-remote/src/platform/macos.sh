# acola's build script on macOS (change macos-host M3, M6), run by the agent in a process group
# of its own as
#   sh -c SCRIPT acola-build AGENT WORK MODE SAME_PATH CWD CMD...
# WORK/src is the tree's macFUSE mount. On fd 3 the agent says `mounted` once the mount is up, or
# why it failed; the script answers with the mode the build got, always `plain` here
# (overlay-mode V1), also left in `$work/overlay/mounted`. fd 4 is the guard's pipe.
set -eu
agent=$1 work=$2 mode=$3 same_path=$4 cwd=$5
shift 5
# platform::SRC_DIR.
src=$work/src
IFS= read -r up <&3 || up=
if [ "$up" != mounted ]; then
	echo "acola: mounting the tree: ${up:-the agent ended}" >&2
	exit 125
fi

# No PR_SET_PDEATHSIG here: a guard outside the build's signals ends the build when the agent
# dies. fd 4 is a pipe whose write end only the agent holds: it reads end of file then.
(
	trap '' HUP INT QUIT TERM
	read -r _ <&4 || :
	umount -f "$src" || :
	kill -KILL 0
) </dev/null >/dev/null 2>&1 3>&- &
guard=$!
exec 4<&-

for old in .acola-scratch .acola.toml; do
	[ -f "$src/.acola" ] || [ ! -f "$src/$old" ] ||
		echo "acola: $old is no longer read; output_dirs and the settings go in .acola (TOML)" >&2
done

[ "$mode" != overlay ] ||
	echo "acola: the overlay mode is off on this host: macOS has no overlayfs" >&2
printf 'plain\n' >"$work/overlay/mounted"
printf 'plain\n' >&3
exec 3>&-

# No bind mounts: output directories come back like every other write. They exist, as on Linux.
if [ -f "$src/.acola" ]; then
	"$agent" agent --output-dirs "$src" >"$work/run/output-dirs"
	while IFS= read -r p; do
		[ -d "$src/$p" ] || mkdir -p "$src/$p"
	done <"$work/run/output-dirs"
	[ ! -s "$work/run/output-dirs" ] ||
		echo "acola: output directories come back to the client: a macOS host cannot keep them" >&2
fi

base=$("$agent" agent --same-path "$work" "$src" "$same_path")
cd "$base/$cwd"
rc=0
"$agent" agent --exec "$@" </dev/null || rc=$?
kill -KILL "$guard" 2>/dev/null || :
exit "$rc"
