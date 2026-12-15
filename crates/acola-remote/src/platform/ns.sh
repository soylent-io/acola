# acola's namespace script (design.md D23, Linux), run by the agent as
#   unshare --user --map-root-user --mount --propagation private --pid --fork --kill-child
#     --mount-proc sh -c SCRIPT acola-ns AGENT WORK CWD CMD...
# Inside: PID 1 and uid 0, mapped to the ssh user outside. Only CMD's private mount namespace
# sees the tree. fd 3 hands the FUSE descriptor back to the agent.
set -eu
agent=$1 work=$2 cwd=$3
shift 3
src=$work/src
run=$work/run
mount -t tmpfs acola-run "$run"
# Tools that read the home dir from passwd (Java's user.home) must get ours, not /root.
awk -F: -v OFS=: -v h="$HOME" '$3 == 0 { $6 = h } 1' /etc/passwd >"$run/passwd"
mount --bind "$run/passwd" /etc/passwd

"$agent" agent --mount "$src"
exec 3>&-

# The tree's output directories (.acola), kept on this host's disk.
for old in .acola-scratch .acola.toml; do
	[ -f "$src/.acola" ] || [ ! -f "$src/$old" ] ||
		echo "acola: $old is no longer read; output_dirs and the settings go in .acola (TOML)" >&2
done
if [ -f "$src/.acola" ]; then
	"$agent" agent --output-dirs "$src" >"$run/output-dirs"
	while IFS= read -r p; do
		mkdir -p "$work/output/$p"
		[ -d "$src/$p" ] || mkdir -p "$src/$p"
		mount --bind "$work/output/$p" "$src/$p"
	done <"$run/output-dirs"
fi

# The tree at the client's path (change same-path), or at $src.
base=$("$agent" agent --same-path "$work" "$src")
cd "$base/$cwd"
rc=0
"$agent" agent --exec "$@" </dev/null || rc=$?
exit "$rc"
