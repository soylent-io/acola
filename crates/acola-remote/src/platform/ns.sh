# acola's namespace script (design.md D23, Linux), run by the agent as
#   unshare --user --map-root-user --mount --propagation private --pid --fork --kill-child
#     --mount-proc sh -c SCRIPT acola-ns AGENT WORK MODE SAME_PATH CWD CMD...
# Inside: PID 1 and uid 0, mapped to the ssh user outside. Only CMD's private mount namespace
# sees the tree. fd 3 hands the FUSE descriptor back to the agent, then says which mode the
# build got, `overlay` or `plain` (change overlay-mode V1), also left in
# `$work/overlay/mounted`; MODE asks for `overlay`, `auto` (the same, taken by default) or
# `plain`, or is `git` for a commit's checkout. SAME_PATH is the agent's request for the client's path (change
# same-path).
set -eu
agent=$1 work=$2 mode=$3 same_path=$4 cwd=$5
shift 5
# platform::SRC_DIR and RUN_DIR.
src=$work/src
run=$work/run
mount -t tmpfs acola-run "$run"
# Tools that read the home dir from passwd (Java's user.home) must get ours, not /root.
awk -F: -v OFS=: -v h="$HOME" '$3 == 0 { $6 = h } 1' /etc/passwd >"$run/passwd"
mount --bind "$run/passwd" /etc/passwd

# A commit's checkout on this host's disk (change git-source G4): no mount, no fd 3.
if [ "$mode" = git ]; then
	base=$("$agent" agent --same-path "$work" "$work/checkout" "$same_path")
	cd "$base/$cwd"
	rc=0
	"$agent" agent --exec "$@" </dev/null || rc=$?
	exit "$rc"
fi

"$agent" agent --mount "$src"

for old in .acola-scratch .acola.toml; do
	[ -f "$src/.acola" ] || [ ! -f "$src/$old" ] ||
		echo "acola: $old is no longer read; pull_files and the settings go in .acola (TOML)" >&2
done

prev=$(cat "$work/overlay/mounted" 2>/dev/null) || prev=
# The overlay over acola's mount, with the upper layer on this host's disk; host outputs stay
# there. Where the kernel refuses it, the build runs as in plain mode; MODE `auto` (the mode
# taken by default) says nothing then.
got=plain
if [ "$mode" = overlay ] || [ "$mode" = auto ]; then
	if err=$(mount -t overlay acola-overlay \
		-o "lowerdir=$src,upperdir=$work/upper,workdir=$work/ovl-work,userxattr" "$src" 2>&1); then
		got=overlay
	elif [ "$mode" = overlay ]; then
		echo "acola: the overlay mode is off on this host: ${err:-mount failed}" >&2
	fi
fi
printf '%s\n' "$got" >"$work/overlay/mounted"
printf '%s\n' "$got" >&3
exec 3>&-

# Plain mode: the tree's output directories (.acola), kept on this host's disk in the same
# upper directory the overlay mode uses (overlay-mode V12).
if [ "$got" = plain ] && [ -f "$src/.acola" ]; then
	"$agent" agent --output-dirs "$src" >"$run/output-dirs"
	while IFS= read -r p; do
		mkdir -p "$work/upper/$p"
		# After the overlay mode, whiteouts in output directories would show as devices (V12).
		[ "$prev" != overlay ] || find "$work/upper/$p" -type c -delete || :
		[ -d "$src/$p" ] || mkdir -p "$src/$p"
		mount --bind "$work/upper/$p" "$src/$p"
	done <"$run/output-dirs"
fi

# The tree at the client's path (change same-path), or at $src.
base=$("$agent" agent --same-path "$work" "$src" "$same_path")
cd "$base/$cwd"
rc=0
"$agent" agent --exec "$@" </dev/null || rc=$?
exit "$rc"
