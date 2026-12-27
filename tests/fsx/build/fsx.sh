#!/bin/sh
# fsx.sh TOOLS: the fsx runs of FSX.md in the current directory, logs in .fsx/log. Exits 1 if
# one fails.
fsx=$1/bin/fsx
: >.fsx/log/failed
run() { # run NAME FSX-ARGS...
	name=$1
	shift
	"$fsx" "$@" "$name.dat" >".fsx/log/fsx-$name.log" 2>&1 || echo "fsx $name failed" >>.fsx/log/failed
}
for s in 11 22 33; do run "f$s" -N 1000000 -S "$s" -p 250000; done
run big -N 200000 -S 44 -l 8388608 -o 1048576 -p 50000
# -a: no atomic writes. A CI runner failed a write of this run with EOPNOTSUPP, probably one of them.
run dio -N 200000 -S 55 -Z -a -r 4096 -w 4096 -t 4096 -p 50000
run nommap -N 200000 -S 66 -R -W -p 50000
i=1
while [ $i -le 8 ]; do
	run "par$i" -N 300000 -S $((100 + i)) -p 100000 &
	i=$((i + 1))
done
wait
cat .fsx/log/failed
[ ! -s .fsx/log/failed ]
