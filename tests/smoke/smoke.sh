#!/bin/sh
# smoke.sh ACOLA HOST: acola's smoke suite (native-protocol design D27).
# Runs the smoke workspace and the prototype's 14 checks through ACOLA
# (sshfs/acola or native acola) against HOST. Works on copies in a temp dir.
# Needs timeout(1) and perl locally. HOST needs cargo; a C compiler and GNU make (as gmake where make
# is another make, as on FreeBSD) for the prototype's checks; go and mvn optional.
# Native acola gets a home directory of its own with the user's config.toml: the suite's trees
# never enter the user's tree registry, and no check reports the user's deleted trees to HOST.
set -u
[ $# -eq 2 ] || {
	echo "usage: smoke.sh ACOLA HOST" >&2
	exit 2
}
case $1 in
*/*) rb=$(cd "$(dirname "$1")" && pwd)/$(basename "$1") ;;
*) rb=$(command -v "$1") || exit 2 ;;
esac
host=$2
for c in timeout perl; do
	command -v "$c" >/dev/null || {
		echo "smoke.sh: needs $c" >&2
		exit 2
	}
done
here=$(cd "$(dirname "$0")" && pwd)
top=$(cd "$here/../.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/acola-smoke.XXXXXX") || exit 1
tmp=$(cd "$tmp" && pwd -P)
t0=$(date +%s)
tag=$$ # makes remote command lines unique, for runs side by side

# The prototype is a shell script; native acola is not.
proto=false
if [ "$(head -c 2 "$rb")" = '#!' ] && grep -q sftp-server "$rb"; then proto=true; fi

# client_home DIR: a home directory for acola with the user's settings and an empty registry.
client_home() {
	mkdir -p "$1/.config/acola"
	[ ! -f "$user_home/.config/acola/config.toml" ] ||
		cp "$user_home/.config/acola/config.toml" "$1/.config/acola/"
}
user_home=$HOME
# A short path: ssh's sockets are below it.
homes=$(mktemp -d /tmp/acola-home.XXXXXX) || exit 1
if ! $proto; then
	client_home "$homes/0"
	# ssh keeps the user's, which a ProxyCommand may need.
	mkdir "$tmp/bin"
	printf '#!/bin/sh\nHOME="%s" exec "%s" "$@"\n' "$HOME" "$(command -v ssh)" >"$tmp/bin/ssh"
	chmod +x "$tmp/bin/ssh"
	PATH=$tmp/bin:$PATH
	HOME=$homes/0
	export HOME PATH
	unset XDG_DATA_HOME
fi

ok() { echo "ok   $1"; }
fail() { echo "FAIL $1${2:+ ($2)}"; }
log= # the build log a failed check of this group prints the end of
check() { # check NAME CONDITION...
	name=$1
	shift
	if "$@"; then ok "$name"; else
		fail "$name"
		[ ! -s "$log" ] || tail -20 "$log" | sed 's/^/     /'
	fi
}
skip() { echo "skip $1 ($2)"; } # skip NAME REASON
# timeout's KILL option: -s KILL (GNU, uutils) or -9 (some BSD builds). Split on purpose.
# shellcheck disable=SC2086
{ tkill='-s KILL' && timeout $tkill 1 true; } 2>/dev/null || tkill=-9
# shellcheck disable=SC2086
run() { (cd "$tmp/$1" && shift && timeout $tkill 120 "$rb" "$@"); }
# remote CMD: runs it on HOST. The groups log in at once, and sshd drops some logins beyond its
# MaxStartups: ssh's 255 is tried again.
remote() {
	for wait in 1 2 0; do
		ssh -o BatchMode=yes "$host" "$@"
		rc=$?
		[ $rc -eq 255 ] && [ $wait -gt 0 ] || return $rc
		sleep $wait
	done
}
# exe FILE: a 64-bit executable of the host's system.
exe() {
	case $hostos in
	Darwin) file "$1" 2>/dev/null | grep -q 'Mach-O 64-bit' ;;
	*) file "$1" 2>/dev/null | grep -q 'ELF 64-bit' ;;
	esac
}
proto_id() { ! $proto || (cd "$tmp/$1" && "$rb" --id); }
# Remote shell code that waits up to 30 s for a process with this command line.
waitfor() { printf 'i=0; until pgrep -fx "%s" >/dev/null; do i=$((i + 1)); [ $i -lt 300 ] || exit 1; sleep 0.1; done; ' "$1"; }
# left PATTERN DIR: how many of the build's processes are still on the host
# after up to 2 s (for the prototype, also its agent).
left() {
	pat=$1$(id=$(proto_id "$2") && [ -n "$id" ] && echo "|[r]build-agent $id")
	remote "i=0; while pgrep -f '$pat' >/dev/null && [ \$i -lt 20 ]; do i=\$((i + 1)); sleep 0.1; done
		pgrep -f '$pat' | wc -l" | tr -d ' '
}

# The prototype's Makefiles are GNU make's.
mk=$(remote 'command -v gmake >/dev/null && echo gmake || echo make')
hostos=$(remote 'uname -s')

descendants() { for c in $(pgrep -P "$1"); do echo "$c" && descendants "$c"; done; }

trees="smoke hello-c hello-go hello-rust hello-java output-c overlay-c"
cleanup() {
	trap - EXIT INT TERM
	# timeout(1) runs in its own process group: kill by tree, not by group.
	pids=$(descendants $$)
	[ -z "$pids" ] || kill $pids 2>/dev/null
	# Remote output dirs: the prototype keeps them in ~/.acola/work/<id>.
	if $proto; then
		ids=
		for d in $trees; do ids="$ids $(proto_id "$d")"; done
		remote "cd ~/.acola/work && rm -rf$ids" 2>/dev/null
	fi
	# The ssh masters of the suite's own home directories.
	for s in "$homes"/*/.config/acola/ssh/*; do
		[ ! -S "$s" ] || ssh -o "ControlPath=$s" -O exit "$host" 2>/dev/null
	done
	rm -rf "$tmp" "$homes"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

"$rb" --install "$host" || exit 1
cp -R "$here/workspace" "$tmp/smoke"
for d in $trees; do
	src=$d
	[ "$d" != overlay-c ] || src=output-c
	[ -e "$tmp/$d" ] || cp -R "$top/sshfs/examples/$src" "$tmp/$d"
	# The prototype's examples name `output_dirs`, which it alone reads; native acola takes
	# `!DIR/` in `pull_files`. The workspace starts in the native form.
	f=$tmp/$d/.acola
	[ -f "$f" ] || continue
	if $proto; then
		sed 's|^pull_files = \["!\([^"/]*\)/".*|output_dirs = ["\1"]|' "$f" >"$f.new"
	else
		sed 's|^output_dirs = \["\([^"]*\)"\]|pull_files = ["!\1/"]|' "$f" >"$f.new"
	fi
	mv "$f.new" "$f"
done
ws=$tmp/smoke
want='hello from build.rs from derive(Smoke)'
# Build and run; pull_files brings target/debug/smoke back to the tree.
build='cargo build && ./target/debug/smoke'

# --- Smoke workspace -------------------------------------------------------

workspace_checks() {
s=$(date +%s)
run smoke "$host" sh -c "$build" >"$tmp/cold.log" 2>&1
rc=$?
s=$(($(date +%s) - s))
if [ "$rc" -eq 0 ] && [ "$s" -lt 60 ]; then ok "cold build (${s}s)"; else
	fail "cold build" "exit $rc, ${s}s"
	sed 's/^/     /' "$tmp/cold.log" | tail -20
fi

out=$(tail -1 "$tmp/cold.log")
check "the build runs (output: $out)" test "$out" = "$want"
if $proto; then
	skip "pull_files" "prototype: no pull_files"
else
	check "pull_files: the executable in the local tree" exe "$ws/target/debug/smoke"
	check "pull_files: nothing else of target/ is local" \
		test "$(cd "$ws/target" && find . ! -type d)" = ./debug/smoke
fi

sleep 1 # mtimes: the edit must be newer than the last build
sed 's/"{} {}"/"{} {}!"/' "$ws/app/src/main.rs" >"$tmp/main.rs"
cmp -s "$tmp/main.rs" "$ws/app/src/main.rs" && fail "incremental build: the edit did not apply"
cp "$tmp/main.rs" "$ws/app/src/main.rs"
run smoke "$host" sh -c "$build" >"$tmp/incr.log" 2>&1
compiled=$(sed -n 's/^ *Compiling \([^ ]*\) .*/\1/p' "$tmp/incr.log" | tr '\n' ' ')
out=$(tail -1 "$tmp/incr.log")
if [ "$compiled" = "smoke-app " ] && [ "$out" = "$want!" ]; then
	ok "incremental build rebuilds only the edited crate"
else
	fail "incremental build rebuilds only the edited crate" "compiled: $compiled; output: $out"
	sed 's/^/     /' "$tmp/incr.log" | tail -20
fi

if ! $proto; then
	run smoke --stats "$host" sh -c "$build" >"$tmp/again.log" 2>&1
	pulled=$(sed -n 's/^ *\(pulled:.*\)/\1/p' "$tmp/again.log")
	check "pull_files: an unchanged build pulls nothing ($pulled)" \
		sh -c 'case $1 in "pulled: 0 sent (0.0 MB), 1 unchanged"*) ;; *) exit 1 ;; esac' - "$pulled"
	run smoke "$host" rm target/debug/smoke
	check "pull_files: removed on the host, removed locally" test ! -e "$ws/target/debug/smoke"
fi

if $proto; then
	skip "separate stdout and stderr" "prototype: the build's stdout goes to stderr, stdout carries SFTP"
else
	run smoke "$host" sh -c 'echo OUT; echo ERR >&2' >"$tmp/o" 2>"$tmp/e"
	# acola's own notices (a host that refuses the overlay mode) are not the build's output.
	check "separate stdout and stderr" test "$(cat "$tmp/o")/$(grep -v '^acola: ' "$tmp/e")" = OUT/ERR
fi

# The file is there in one run (else exit 3), and gone in the next.
echo gone >"$ws/victim.txt"
run smoke "$host" sh -c 'test -f victim.txt || exit 3; cargo build --bin no-such-bin' >"$tmp/fail.log" 2>&1
rc=$?
rm "$ws/victim.txt"
check "a failing build's exit code (cargo: 101, got $rc)" \
	sh -c '[ "$1" -eq 101 ] && grep -q "no bin target named" "$2"' - "$rc" "$tmp/fail.log"
run smoke "$host" test ! -e victim.txt
check "a file deleted locally is gone on the host" test "$rc$?" = 1010

# The build gets SIGINT at its default: a shell that sends itself SIGINT dies of it.
run smoke "$host" sh -c 'kill -INT $$; exit 0' >/dev/null 2>&1
rc=$?
check "SIGINT is not ignored in the build (exit 130, got $rc)" test "$rc" -eq 130

# Ctrl-C: SIGINT to the client's process group. A watcher on the host waits
# for the build, then times from our "go" line until the build has gone.
mkfifo "$tmp/go"
remote "$(waitfor "sleep 47.$tag")"'echo ready; read x; t=$(date +%s%N)
	while pgrep -fx "sleep 47.'"$tag"'" >/dev/null; do sleep 0.02; done
	echo $((($(date +%s%N) - t) / 1000000))' <"$tmp/go" >"$tmp/ms" &
watcher=$!
exec 4>"$tmp/go"
set -m
# SIGINT may be ignored on entry (a background run), and children inherit
# that; sh cannot reset it, perl can. perl also gives the client a process
# group of its own, which set -m does only with a terminal (not in CI).
(cd "$ws" && exec perl -e 'setpgrp(0, 0); $SIG{INT} = "DEFAULT"; exec @ARGV or die' "$rb" "$host" sleep 47.$tag) >/dev/null 2>&1 &
pid=$!
set +m
i=0
until grep -q ready "$tmp/ms" || [ $i -ge 300 ]; do
	sleep 0.1
	i=$((i + 1))
done
kill -INT -"$pid" 2>/dev/null
trap '' PIPE # the watcher may have given up
echo go >&4
exec 4>&-
trap - PIPE
wait "$pid"
wait "$watcher"
ms=$(tail -1 "$tmp/ms")
case $ms in '' | *[!0-9]*) ms=99999 ;; esac
check "Ctrl-C ends the remote build within 2 s (${ms} ms)" test "$ms" -le 2000
# One of the prototype's 14: nothing of the build is left 2 s after Ctrl-C.
check "Ctrl-C stops the remote build" test "$(left "[s]leep 47.$tag" smoke)" -eq 0
}

# --- The prototype's 14 checks (sshfs/tests/smoke.sh) on copies ------------

# Each group uses its own tree.
hello_c_checks() {
	run hello-c "$host" "$mk" >/dev/null 2>&1
	check "C build writes back to the local tree" test -x "$tmp/hello-c/hello"

	out=$(run hello-c "$host" sh -c 'seq 200000; echo END; exit 7' 2>&1)
	rc=$?
	check "exit code propagates" test "$rc" -eq 7
	last=$(echo "$out" | tail -1)
	if [ "$last" = END ]; then ok "build stdout does not corrupt SFTP"; else
		fail "build stdout does not corrupt SFTP" "last line: $last"
	fi

	run hello-c -R "$host" sh -c 'test -f Makefile && ! touch x' 2>/dev/null
	check "-R makes the tree read-only" test "$?" -eq 0 -a ! -e "$tmp/hello-c/x"

	# While a build runs: no mount or directory outside it shows the tree.
	# Then the connection drops: only the local ssh dies.
	marker=acola-smoke-marker-$$
	: >"$tmp/hello-c/$marker"
	set -m
	(cd "$tmp/hello-c" && exec "$rb" "$host" sleep 31.$tag) 2>/dev/null &
	pid=$!
	set +m
	if [ "$hostos" = FreeBSD ] || [ "$hostos" = Darwin ]; then
		remote "$(waitfor "sleep 31.$tag")"
		skip "mount invisible outside the namespace" "$hostos hosts have no private mount namespace"
	else
		seen=$(remote "$(waitfor "sleep 31.$tag")"'
			{ awk "/ - fuse/ { print \$5 }" /proc/self/mountinfo |
				while read -r m; do [ ! -e "$m/'"$marker"'" ] || echo "$m"; done
			  find ~/.acola -maxdepth 5 -name '"$marker"' 2>/dev/null; } | wc -l')
		check "mount invisible outside the namespace" test "$(echo "$seen" | tr -d " ")" = 0
	fi
	kill -KILL $(pgrep -P "$pid" ssh) 2>/dev/null
	wait "$pid"
	check "a dropped connection stops the remote build" test "$(left "[s]leep 31.$tag" hello-c)" -eq 0
}

output_checks() {
	$proto || printf '%s\n' \
		'pull_files = ["!obj/", "!bin/", { pattern = "bin/app", kind = "executable" }]' \
		>"$tmp/output-c/.acola"
	log=$tmp/output.log
	run output-c "$host" sh -c "$mk && $mk" >"$log" 2>&1
	check "output dirs: build and incremental rebuild" grep -q "is up to date" "$log"
	check "output dir objects stay remote" test -z "$(ls -A "$tmp/output-c/obj")"
	if $proto; then skip "pull_files: bin/app" "prototype: no pull_files"; else
		check "pull_files: bin/app is local" exe "$tmp/output-c/bin/app"
	fi
}

# The overlay mode (changes overlay-mode, freebsd-overlay) on a copy of output-c.
overlay_checks() {
	if $proto; then
		skip "overlay mode" "prototype: no overlay mode"
		return
	fi
	o=$tmp/overlay-c
	printf '%s\n' 'overlay = true' 'pull_files = ["!obj/"]' >"$o/.acola"
	mkdir -p "$o/gone/sub" "$o/ren" "$o/empty"
	echo g >"$o/gone/sub/g"
	echo r >"$o/ren/r"
	echo j >"$o/junk.txt"
	echo 'echo hi' >"$o/run.sh"
	chmod 644 "$o/run.sh"
	# rmdir of a directory not listed first panics a unionfs without the fix (freebsd-overlay G7).
	run overlay-c --stats "$host" sh -c "$mk && rm junk.txt && rm -r gone && rmdir empty &&
		mv ren ren2 && mkdir -p obj/t && : >obj/t/x && rm obj/t/x && chmod +x run.sh" \
		>"$tmp/overlay.log" 2>&1
	if grep -q 'unionfs can panic on rmdir' "$tmp/overlay.log"; then
		skip "overlay mode" "$host: overlay = true is not in its config.toml entry"
		return
	fi
	if grep -q 'the overlay mode is off on this host' "$tmp/overlay.log"; then
		skip "overlay mode" "$hostos hosts have no overlay mode"
		return
	fi
	log=$tmp/overlay.log
	check "overlay: the build runs in the mode" grep -q 'overlay: on' "$tmp/overlay.log"
	check "overlay: results come back" exe "$o/bin/app"
	check "overlay: host outputs stay remote" test -z "$(ls -A "$o/obj" 2>/dev/null)"
	check "overlay: a mode change comes back" test -x "$o/run.sh"
	check "overlay: removals come back" test ! -e "$o/junk.txt" -a ! -e "$o/gone" -a ! -e "$o/empty"
	if grep -q "ren: the build renamed" "$tmp/overlay.log"; then
		# A unionfs without the rename fix moves a directory without its entries: the local
		# one stays.
		check "overlay: a renamed directory stays (unionfs without the rename fix)" \
			test "$hostos" = FreeBSD -a -f "$o/ren/r"
	else
		check "overlay: a renamed directory comes back" test -f "$o/ren2/r" -a ! -e "$o/ren"
	fi
	log=$tmp/overlay2.log
	run overlay-c "$host" "$mk" >"$log" 2>&1
	check "overlay: incremental rebuild" grep -q "is up to date" "$log"
	# unionfs's whiteouts in obj/t would keep a plain build from removing it.
	printf '%s\n' 'overlay = false' 'pull_files = ["!obj/"]' >"$o/.acola"
	log=$tmp/overlay3.log
	run overlay-c "$host" rmdir obj/t 2>"$log"
	check "overlay: a plain build removes a directory the mode emptied" test "$?" -eq 0
}

# Delta copy-back (change delta-copy-back): a 2 MiB file rewritten on the host with its first
# byte changed comes back as a delta, unless the link is faster than the agent's DELTA_MAX_RATE.
delta_checks() {
	if $proto; then
		skip "delta copy-back" "prototype: whole files"
		return
	fi
	d=$tmp/delta
	mkdir -p "$d"
	{ printf A && head -c 2097151 /dev/urandom; } >"$d/big.bin"
	cp "$d/big.bin" "$tmp/delta.old"
	run delta --stats "$host" sh -c 'printf X | dd of=big.bin bs=1 count=1 conv=notrunc 2>/dev/null' \
		>"$tmp/delta.log" 2>&1
	log=$tmp/delta.log
	name="delta: a 2 MiB output, first byte changed, comes back with under 64 KiB of literals"
	if grep -q '^ *delta: 0 files.* [1-9][0-9]* not tried on a fast link' "$log"; then
		skip "$name" "the link to $host is too fast for deltas"
	else
		lit=$(sed -n 's/^ *delta: [1-9][0-9]* files, \([0-9]*\) literal bytes.*/\1/p' "$log")
		check "$name (${lit:-none})" test "${lit:-65536}" -lt 65536
	fi
	check "delta: the file is the build's" \
		sh -c '[ "$(head -c 1 "$1")" = X ] && cmp -s -i 1 "$1" "$2"' - "$d/big.bin" "$tmp/delta.old"
}

# Builds of a commit without a local clone (change git-source), from a small public
# repository: a commit and its child, which changes its one source file.
git_repo=antirez/kilo
git_a=69c3ce609d1e8df3956cba6db3d296a7cf3af3de
git_b=323d93b29bd89a2cb446de90c4ed4fea1764176e
git_checks() {
	if $proto; then
		skip "git source" "prototype: no --git"
		return
	fi
	if [ "$hostos" != Linux ]; then
		skip "git source" "$hostos hosts have no --git"
		return
	fi
	g=$tmp/git-out
	# gitrun REV OUT CMD: a build of the commit into OUT, with --stats.
	# shellcheck disable=SC2086
	gitrun() { (cd "$tmp" && timeout $tkill 300 "$rb" --stats --git "$git_repo@$1" --out "$2" "$host" sh -c "$3"); }
	sum() { (sha256sum "$1" 2>/dev/null || shasum -a 256 "$1") | cut -d' ' -f1; }
	build="$mk && sha256sum kilo"
	gitrun $git_a "$g" "$build" >"$tmp/git1.log" 2>&1
	rc=$?
	check "git: a commit builds without a clone (exit $rc)" test "$rc" -eq 0
	check "git: its result comes back" exe "$g/kilo"
	check "git: the first build fetches" grep -q "git: $git_a, fetched" "$tmp/git1.log"
	check "git: the result is the host's" grep -q "^$(sum "$g/kilo")  kilo" "$tmp/git1.log"
	check "git: no source file comes back" test ! -e "$g/kilo.c" -a ! -e "$g/Makefile"
	gitrun $git_a "$g" "$build" >"$tmp/git2.log" 2>&1
	check "git: a rebuild fetches nothing" grep -q "git: $git_a, cached" "$tmp/git2.log"
	check "git: a rebuild builds nothing" grep -q "Nothing to be done\|is up to date" "$tmp/git2.log"
	gitrun $git_b "$g" "$build" >"$tmp/git3.log" 2>&1
	check "git: the next commit rewrites its one changed file" grep -q "git: $git_b, fetched .*, 1 files rewritten" "$tmp/git3.log"
	check "git: the next commit is rebuilt and comes back" grep -q "^$(sum "$g/kilo")  kilo" "$tmp/git3.log"
	short=$(echo $git_a | cut -c1-10)
	gitrun "$short" "$tmp/git-short" true >"$tmp/git4.log" 2>&1
	check "git: an abbreviated hash is refused" grep -q "give the full commit hash" "$tmp/git4.log"
	gitrun master "$tmp/git-branch" true >"$tmp/git5.log" 2>&1
	check "git: a branch's commit is named" grep -q "acola: master is [0-9a-f]\{40\}" "$tmp/git5.log"
	for d in git-short git-branch git-out; do (cd "$tmp/$d" && "$rb" --forget "$host") >/dev/null 2>&1; done
	left=$(remote "grep -lx 'https://github.com/$git_repo' ~/.acola/git/*/acola-url 2>/dev/null | wc -l" | tr -d ' ')
	check "git: --forget removes the checkout and the cache" test "$left" = 0
}

# git in a build (change git-index): it finds unchanged files without reading them, still sees an
# edit that hides its size and time, and what it stages comes back with this side's inodes.
git_index_checks() {
	if $proto; then
		skip "git index" "prototype: its mount keeps no index"
		return
	fi
	if [ "$hostos" != Linux ]; then
		skip "git index" "$hostos hosts serve it as it is"
		return
	fi
	if ! command -v git >/dev/null || ! remote 'command -v git >/dev/null'; then
		skip "git index" "no git here or on $host"
		return
	fi
	g=$tmp/git-index
	mkdir -p "$g/d"
	for i in $(seq 100); do echo "file $i" >"$g/d/f$i"; done
	(cd "$g" && git init -q && git add d && git -c user.name=t -c user.email=t@example.invalid \
		-c commit.gpgsign=false commit -qm files) || {
		fail "git index" "no repository made"
		return
	}
	sleep 1 # git reads files as new as its index
	(cd "$g" && git update-index -q --really-refresh)
	log=$tmp/git-index1.log
	run git-index --stats "$host" git status --porcelain >"$tmp/git-index.out" 2>"$log"
	check "git index: a clean tree is clean in a build" test "$?" -eq 0 -a ! -s "$tmp/git-index.out"
	reads=$(sed -n 's/^ *requests:.* reads \([0-9]*\),.*/\1/p' "$log")
	check "git index: without reading its 100 files (${reads:-no} reads)" test "${reads:-100}" -lt 50
	check "git index: every entry matches" grep -q 'git index: 100 entries matched, 0 left' "$log"
	touch -r "$g/d/f7" "$tmp/f7.time"
	echo "FILE 7" >"$g/d/f7"
	touch -r "$tmp/f7.time" "$g/d/f7"
	log=$tmp/git-index2.log
	run git-index --stats "$host" sh -c 'git status --porcelain && echo built >d/f8 && git add d/f8' \
		>"$tmp/git-index.out" 2>"$log"
	check "git index: an edit that keeps size and time is seen" \
		test "$(cat "$tmp/git-index.out")" = " M d/f7"
	check "git index: a file the build stages is staged here" \
		test "$(cd "$g" && git diff --cached --name-only)" = d/f8
	# git writes the inode modulo 2^32.
	(cd "$g" && git ls-files --debug d/f1 | sed -n 's/.*ino: \([0-9]*\).*/\1/p') >"$tmp/f1.ino"
	check "git index: it comes back with this side's inodes" test "$(cat "$tmp/f1.ino")" = \
		"$(($(ls -i "$g/d/f1" | sed 's/^ *\([0-9]*\).*/\1/') % 4294967296))"
}

# State of deleted trees (change deleted-trees): of two deleted trees, the one unused for two
# days goes after another tree's session. A client of its own, so no other group reports them.
deleted_checks() {
	if $proto; then
		skip "deleted trees" "prototype: no cleanup"
		return
	fi
	client_home "$homes/1"
	HOME=$homes/1
	case $(uname -s) in
	Darwin) reg="$HOME/Library/Application Support/acola/trees" ;;
	*) reg=$HOME/.local/share/acola/trees ;;
	esac
	for d in del-old del-new del-other; do
		mkdir "$tmp/$d"
		run "$d" "$host" true >"$tmp/$d.log" 2>&1 || fail "deleted trees: a build of $d"
	done
	id() { awk -F '\t' -v p="$tmp/$1" '$6 == p { print $1 }' "$reg"; }
	old=$(id del-old) new=$(id del-new) other=$(id del-other)
	if [ ${#old} -ne 32 ] || [ ${#new} -ne 32 ] || [ ${#other} -ne 32 ]; then
		fail "deleted trees: three trees in the registry"
		return
	fi
	rm -r "$tmp/del-old" "$tmp/del-new"
	remote "t=\$(date -d '2 days ago' +%Y%m%d%H%M 2>/dev/null || date -v-2d +%Y%m%d%H%M) &&
		touch -t \$t ~/.acola/work/$old/used"
	log=$tmp/deleted.log
	run del-other --stats "$host" sleep 1 >"$log" 2>&1
	check "deleted trees: --stats counts the one that goes" grep -q '^ *deleted trees: 1, ' "$log"
	remote "cd ~/.acola/work && i=0
		while ls | grep -q $old && [ \$i -lt 300 ]; do i=\$((i + 1)); sleep 0.1; done
		! ls | grep -q $old"
	check "deleted trees: its state is gone within 30 s" test "$?" -eq 0
	remote "cd ~/.acola/work && test -d $new && test -d $other"
	check "deleted trees: one used today stays, as does the session's own" test "$?" -eq 0
	remote ".acola/bin/acola-agent forget $new"
	(cd "$tmp/del-other" && "$rb" --forget "$host") >/dev/null
}

go_checks() {
	run hello-go "$host" sh -c 'command -v go >/dev/null || exit 99; go build -o bin/hello .' >"$tmp/go.log" 2>&1
	if [ $? -eq 99 ]; then skip "Go build" "no go on $host"; else
		log=$tmp/go.log
		check "Go build" exe "$tmp/hello-go/bin/hello"
	fi
}

lang_checks() { # lang_checks NAME TOOL
	run "hello-$1" "$host" sh -c "command -v $2 >/dev/null || exit 99; ./build.sh" >"$tmp/$1.log" 2>&1
	if [ $? -eq 99 ]; then
		skip "$1 build" "no $2 on $host"
		skip "$1 target/" "no $2 on $host"
		return
	fi
	log=$tmp/$1.log
	check "$1 build, output in dist/" test -n "$(ls -A "$tmp/hello-$1/dist" 2>/dev/null)"
	check "$1 target/ stays remote" test -z "$(ls -A "$tmp/hello-$1/target" 2>/dev/null)"
}

# Groups run side by side as jobs of their own: a Ctrl-C reaches only this
# shell, whose cleanup stops them. A group that ends early leaves no .end file.
set -m
( workspace_checks; : >"$tmp/group0.end" ) | tee "$tmp/group0.out" &
n=0
for g in hello_c_checks output_checks overlay_checks delta_checks git_checks git_index_checks deleted_checks go_checks "lang_checks rust cargo" "lang_checks java mvn"; do
	n=$((n + 1))
	( $g; : >"$tmp/group$n.end" ) >"$tmp/group$n.out" 2>&1 &
done
set +m
wait
for i in $(seq 0 "$n"); do
	[ "$i" -eq 0 ] || cat "$tmp/group$i.out"
	[ -e "$tmp/group$i.end" ] || fail "check group $i ended early" | tee -a "$tmp/group$i.out"
done

if ! $proto; then # the suite's registry goes with it: no later session would report its trees
	for d in $trees delta git-index; do
		[ ! -d "$tmp/$d" ] || (cd "$tmp/$d" && "$rb" --forget "$host") >/dev/null &
	done
	wait
fi

fails=$(cat "$tmp"/group*.out | grep -c '^FAIL')
skips=$(cat "$tmp"/group*.out | grep -c '^skip')
echo "$fails failed, $skips skipped, $(($(date +%s) - t0))s"
[ "$fails" -eq 0 ]
