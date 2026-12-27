#!/usr/bin/perl
# compare.pl [--no-mtime] [--no-links] [--except FILE] EXPECTED.m ACTUAL.m: entries that differ
# between two manifests (manifest.pl), counted by kind, with the first paths of each kind. File
# mtimes are compared unless --no-mtime, hard links unless --no-links. The paths FILE lists are
# not compared. Exits 1 if any entry differs.
use strict;
use warnings;
my ($mtime, $links, %except) = (1, 1);
while (@ARGV && $ARGV[0] =~ /^--/) {
	my $o = shift;
	if ($o eq '--no-mtime') { $mtime = 0 }
	elsif ($o eq '--no-links') { $links = 0 }
	elsif ($o eq '--except' && @ARGV) {
		open my $f, '<', $ARGV[0] or die "$ARGV[0]: $!\n";
		shift;
		while (<$f>) { $except{$1} = 1 if /^([^#\s]\S*)/ }
	} else { @ARGV = () }
}
@ARGV == 2 or die "usage: compare.pl [--no-mtime] [--no-links] [--except FILE] EXPECTED.m ACTUAL.m\n";
sub load {
	my %m;
	open my $f, '<', $_[0] or die "$_[0]: $!\n";
	while (<$f>) { chomp; my @f = split / /, $_, 9; $m{$f[0]} = \@f unless $except{$f[0]} }
	return \%m;
}
my ($e, $a) = (load($ARGV[0]), load($ARGV[1]));
my %kinds;
my @fields = ([1, 'type'], [2, 'perm'], [4, 'content'], [8, 'target']);
push @fields, [5, 'nlink'], [6, 'links'] if $links;
for my $p (sort keys %$a) {
	my ($x, $y) = ($e->{$p}, $a->{$p});
	if (!$x) { push @{$kinds{'only in actual'}}, $p; next }
	my @d = map { $_->[1] } grep { $x->[$_->[0]] ne $y->[$_->[0]] } @fields;
	push @d, 'mtime' if $mtime && $y->[1] eq 'f' && $x->[7] ne $y->[7];
	push @{$kinds{"$y->[1]: @d"}}, $p if @d;
}
my @gone = grep { !$a->{$_} } sort keys %$e;
$kinds{'only in expected'} = \@gone if @gone;
for my $k (sort keys %kinds) {
	my @p = @{$kinds{$k}};
	printf "  %d %s: %s%s\n", scalar @p, $k, join(' ', @p[0 .. ($#p < 4 ? $#p : 4)]), @p > 5 ? ' ...' : '';
}
exit(%kinds ? 1 : 0);
