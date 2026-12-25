#!/usr/bin/env perl
# Moves top-level modules of crates/betterlite-server into crates/betterlite-server-<name>.
# usage, from the repository root: perl .development/flow/server-move.pl <name> <module>...
# env: SERVER_MOVE_CARGO is the command that runs cargo for `cargo update --workspace --offline` and `cargo clippy --fix` on the new crate (default: cargo)
use strict;
use warnings;
use File::Basename qw(dirname basename);
use File::Path qw(make_path);

my ($name, @mods) = @ARGV;
die "usage: perl .development/flow/server-move.pl <name> <module>...\n" unless defined $name && @mods;
die "run it from the repository root\n" unless -f "crates/betterlite-server/Cargo.toml" && -d ".development/tasks";
die "bad crate name $name\n" unless $name =~ /^[a-z][a-z0-9]*$/;
@mods = sort keys %{{ map { $_ => 1 } @mods }};

my $S = "crates/betterlite-server";
my $C = "crates/betterlite-server-$name";
my $PKG = "betterlite-server-$name";
my $LIB = "betterlite_server_$name";
my $FUZZPKG = "$PKG-fuzz";
my $WT = $ENV{BETTERLITE_WORKTREES} // "/home/user/Desktop/betterlite-worktrees";
my $cargo = $ENV{SERVER_MOVE_CARGO} // "cargo";

sub slurp { my $f = shift; open my $h, "<:raw", $f or die "read $f: $!\n"; local $/; my $t = <$h>; close $h; return $t }
sub spit { my ($f, $t) = @_; make_path(dirname($f)); open my $h, ">:raw", $f or die "write $f: $!\n"; print $h $t; close $h }
sub git { system("git", @_) == 0 or die "git @_ failed\n" }
sub tracked { open my $p, "-|", "git", "ls-files", "--", @_ or die "git ls-files: $!\n"; my @l = map { chomp; $_ } <$p>; close $p; return @l }
sub norm { my $k = shift; $k =~ tr/-/_/; return $k }

# code with comments and string literals blanked, newlines kept; $keep leaves the strings
# a serde attribute's path string (with = "serde_with::rust::double_option") stays as bare code, since it names a crate
sub strip {
    my ($t, $keep) = @_;
    $t =~ s{(\b(?:serialize_with|deserialize_with|with|default|skip_serializing_if|from|try_from|into)\s*=\s*)"([^"\\]*)"|(r(\#*)".*?"\4|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)'|//[^\n]*|/\*.*?\*/)}{
        my $x = $3;
        defined $1 ? ($keep ? "$1\"$2\"" : "$1$2") : $x =~ m{^/} ? join("", $x =~ /\n/g) : $keep ? $x : join("", $x =~ /\n/g)
    }gse;
    return $t;
}

# splits the inline #[cfg(test)] mod blocks out of stripped code
sub split_tests {
    my $c = shift;
    my $test = "";
    while ($c =~ /#\[cfg\(test\)\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*\{/g) {
        my ($s, $i, $d) = ($-[0], $+[0], 1);
        while ($d && $i < length $c) {
            my $ch = substr($c, $i++, 1);
            $d++ if $ch eq '{';
            $d-- if $ch eq '}';
        }
        $test .= substr($c, $s, $i - $s) . "\n";
        substr($c, $s, $i - $s) = "";
        pos($c) = $s;
    }
    return ($c, $test);
}

# module files of one tree with their test flag: #[cfg(test)] mods, #[path] and include! are followed
sub walk {
    my ($file, $test, $out) = @_;
    return if exists $out->{$file};
    $out->{$file} = $test;
    my $raw = strip(slurp($file), 1);
    my $dir = dirname($file);
    my $cdir = $file =~ m{/mod\.rs$} ? $dir : $file =~ s/\.rs$//r;
    while ($raw =~ /((?:\s*#\[[^\]]*\])*)\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;/g) {
        my ($at, $n) = ($1, $2);
        my $p = $at =~ /#\[path\s*=\s*"([^"]+)"\]/ ? "$dir/$1" : -f "$cdir/$n.rs" ? "$cdir/$n.rs" : "$cdir/$n/mod.rs";
        walk($p, ($test || $at =~ /#\[cfg\(test\)\]/ ? 1 : 0), $out) if -f $p;
    }
    while ($raw =~ /include!\(\s*"([^"]+)"\s*\)/g) {
        my $p = "$dir/$1";
        walk($p, $test, $out) if -f $p;
    }
}

sub lib_mods {
    my %m;
    my @attrs;
    for my $l (split /\n/, slurp(shift)) {
        if ($l =~ /^\s*#\[/) { push @attrs, $l; next }
        $m{$1} = [@attrs] if $l =~ /^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;/;
        @attrs = ();
    }
    return \%m;
}

# the lines of a Cargo.toml section as ($before, \@lines, $after); undef when the section is absent
sub section {
    my ($t, $sec) = @_;
    return unless $t =~ /^\[\Q$sec\E\]\n/m;
    my ($pre, $rest) = split /^\[\Q$sec\E\]\n/m, $t, 2;
    my ($body, $post) = $rest =~ /\A(.*?)(?=^\[|\z)(.*)\z/ms;
    return ($pre . "[$sec]\n", [split /\n/, $body], $post);
}
sub dep_key { return $_[0] =~ /^([A-Za-z0-9_-]+)(?:\.workspace)?\s*=/ ? $1 : undef }
sub dep_lines { my ($t, $sec) = @_; my (undef, $l) = section($t, $sec); return {} unless $l; return { map { dep_key($_) => $_ } grep { defined dep_key($_) } @$l } }
sub set_section {
    my ($t, $sec, $lines) = @_;
    my ($pre, undef, $post) = section($t, $sec);
    return $t unless defined $pre;
    return $pre . join("", map { "$_\n" } @$lines) . ($post =~ /^\[/ ? "\n" : "") . $post;
}
# adds a dependency line to a section, in key order, creating the section before [lints] when it is absent
sub add_dep {
    my ($t, $sec, $line) = @_;
    my $key = dep_key($line);
    my (undef, $l) = section($t, $sec);
    unless ($l) {
        my $new = "[$sec]\n$line\n\n";
        return $t =~ /^\[lints\]/m ? $t =~ s/^(\[lints\])/$new$1/mr : $t . "\n$new";
    }
    return $t if grep { defined dep_key($_) && dep_key($_) eq $key } @$l;
    my @out = grep { length } @$l;
    my $at = @out;
    for my $i (0 .. $#out) { my $k = dep_key($out[$i]); if (defined $k && lc($k) gt lc($key)) { $at = $i; last } }
    splice @out, $at, 0, $line;
    return set_section($t, $sec, \@out);
}
sub del_dep {
    my ($t, $sec, $key) = @_;
    my (undef, $l) = section($t, $sec);
    return $t unless $l;
    return set_section($t, $sec, [grep { length && !(defined dep_key($_) && dep_key($_) eq $key) } @$l]);
}

# the crate names a text uses through paths or derive attributes
sub scan {
    my ($c, $h) = @_;
    $h->{$1}++ while $c =~ /(?<![\w:.])([a-z][a-z0-9_]*)\s*::/g;
    $h->{serde}++ if $c =~ /#\[serde\(|derive\([^)]*\b(?:Serialize|Deserialize)\b/;
    $h->{rstest}++ if $c =~ /#\[(?:rstest|fixture)\b/;
}

# `crate::` paths of a stripped text as lists of segments, use groups expanded
sub use_paths {
    my ($c, $mod) = @_;
    my @out;
    while ($c =~ /\buse\s+crate::([^;]*);/g) {
        my @tok = $1 =~ /(\{|\}|,|::|\*|\w+)/g;
        push @out, expand(\@tok, []);
    }
    while ($c =~ /\bcrate::(\w+(?:::\w+)*)/g) { push @out, [split /::/, $1] }
    return @out;
}
sub expand {
    my ($tok, $prefix) = @_;
    my @out;
    my @cur = @$prefix;
    while (@$tok) {
        my $t = shift @$tok;
        if ($t eq '{') {
            my $depth = 1;
            my @inner;
            while (@$tok && $depth) {
                my $x = shift @$tok;
                $depth++ if $x eq '{';
                $depth-- if $x eq '}';
                push @inner, $x if $depth;
            }
            my @item;
            my @items;
            my $d = 0;
            for my $x (@inner) {
                $d++ if $x eq '{';
                $d-- if $x eq '}';
                if ($x eq ',' && !$d) { push @items, [@item]; @item = (); next }
                push @item, $x;
            }
            push @items, [@item] if @item;
            push @out, expand([@$_], [@cur]) for @items;
            return @out;
        }
        if ($t eq '::') { next }
        if ($t eq ',' || $t eq '}') { last }
        if ($t eq 'as') { shift @$tok; next }
        push @cur, $t;
    }
    push @out, [@cur] if @cur > @$prefix;
    return @out;
}

# ---- what is being moved ----
my $srv_lib = lib_mods("$S/src/lib.rs");
my %other;
for my $l (glob "crates/betterlite-server-*/src/lib.rs") {
    my ($cn) = $l =~ m{crates/betterlite-server-([^/]+)/src/lib\.rs};
    $other{$_} = $cn for keys %{ lib_mods($l) };
}
my @todo = grep { !(($other{$_} // "") eq $name) } @mods;
if (!@todo) { print "nothing to do: @mods already sit in $C\n"; exit 0 }
die "refusing a partial rerun: " . join(" ", grep { ($other{$_} // "") eq $name } @mods) . " already moved, the rest not\n" if @todo != @mods;
for my $m (@mods) {
    die "$m is not a top-level module of betterlite-server\n" unless $srv_lib->{$m};
    die "$m carries attributes in lib.rs (@{$srv_lib->{$m}}); move it by hand\n" if @{ $srv_lib->{$m} };
    die "$m has neither $S/src/$m.rs nor $S/src/$m/\n" unless -f "$S/src/$m.rs" || -d "$S/src/$m";
}
my %moved = map { $_ => 1 } @mods;
my $crate_exists = -f "$C/Cargo.toml";
my %held = $crate_exists ? %{ lib_mods("$C/src/lib.rs") } : ();

my @files;
for my $m (@mods) { push @files, tracked("$S/src/$m.rs", "$S/src/$m") }
my (%testflag, @rs);
for my $m (@mods) {
    my $root = -f "$S/src/$m.rs" ? "$S/src/$m.rs" : "$S/src/$m/mod.rs";
    walk($root, 0, \%testflag) if -f $root;
}
sub is_test { my $f = shift; return $testflag{$f} || $f =~ m{(^|/)tests?(/|\.rs$)} ? 1 : 0 }
@rs = grep { /\.rs$/ } @files;
# a [[test]], [[bench]] or [[example]] whose root sits in a moved module goes to the new crate's manifest, and its files are test code
my $target_re = qr/^\[\[(?:test|bench|example)\]\]\n(?:[^\[\n][^\n]*\n)*/m;
my $mods_re = join "|", map { quotemeta } @mods;
my @moved_targets = grep { /^path = "src\/(?:$mods_re)[\/.]/m } slurp("$S/Cargo.toml") =~ /($target_re)/g;
my %target_files;
walk("$S/" . (/^path = "([^"]+)"/m)[0], 1, \%target_files) for @moved_targets;
for my $f (sort keys %target_files) {
    $testflag{$f} = 1;
    my $c = strip(slurp($f));
    while ($c =~ /\bbetterlite_server::(\w+)/g) {
        die "$f, a file of a moved [[test]], names betterlite_server::$1, which stays\n" unless $moved{$1};
    }
}

# ---- re-exports ----
# a path through a module's top-level `pub(crate) use` names the use's target once that target sits in another module or crate (a target inside the same module may be private there)
sub file_mod {
    my $p = shift =~ s{^\Q$S\E/src/}{}r;
    return () if $p !~ m{/} && $p =~ /^(?:lib|main)\.rs$/;
    $p =~ s{(?:/mod)?\.rs$}{};
    return split m{/}, $p;
}
my %reexport;
for my $f (grep { /\.rs$/ && -f $_ } tracked("$S/src")) {
    my @here = file_mod($f);
    next unless @here;
    my $c = strip(slurp($f));
    while ($c =~ /^pub(?:\(crate\))? use\s+([^;]*);/mg) {
        my @tok = $1 =~ /(\{|\}|,|::|\*|\w+)/g;
        next if grep { $_ eq '*' || $_ eq 'as' } @tok;
        for my $leaf (expand(\@tok, [])) {
            my @t = @$leaf;
            next if grep { $_ eq 'self' } @t[1 .. $#t];
            if ($t[0] eq 'self') { @t = ('crate', @here, @t[1 .. $#t]) }
            elsif ($t[0] eq 'super') {
                my @up = @here;
                while (@t && $t[0] eq 'super') { pop @up; shift @t }
                @t = ('crate', @up, @t);
            }
            $reexport{ join "::", 'crate', @here, $leaf->[-1] } = [@t];
        }
    }
}
# $into_moved limits it to paths into the moved modules, as kept files need
sub resolve {
    my ($into_moved, @p) = @_;
    return @p if $into_moved && !$moved{ $p[1] // "" };
    my @r = @p;
    for (1 .. 8) {
        my $hit = 0;
        for my $n (reverse 3 .. @r) {
            my $t = $reexport{ join "::", @r[0 .. $n - 1] } or next;
            @r = (@$t, @r[$n .. $#r]);
            $hit = 1;
            last;
        }
        last if !$hit || $r[0] ne 'crate';
    }
    return $r[0] eq 'crate' && $r[1] eq $p[1] ? @p : @r;
}
sub resolve_text {
    my ($t, $into_moved) = @_;
    $t =~ s{^([ \t]*)((?:pub(?:\([^)]*\))?\s+)?use\s+)crate::([^;]*);}{
        my ($indent, $kw, $tree) = ($1, $2, $3);
        my @tok = $tree =~ /(\{|\}|,|::|\*|\w+)/g;
        my @leaves = (grep { $_ eq '*' || $_ eq 'as' || $_ eq 'self' } @tok) ? () : expand(\@tok, ['crate']);
        my @new = map { [resolve($into_moved, @$_)] } @leaves;
        my $changed = grep { join("::", @{ $leaves[$_] }) ne join("::", @{ $new[$_] }) } 0 .. $#leaves;
        $changed ? join("\n", map { $indent . $kw . join("::", @$_) . ";" } @new) : "$indent${kw}crate::$tree;"
    }mge;
    $t =~ s{\bcrate((?:::\w+)+)}{join "::", resolve($into_moved, 'crate', split /::/, substr($1, 2))}ge;
    return $t;
}
my %resolved = map { $_ => resolve_text(slurp($_), 0) } @rs;

# ---- checks before anything changes ----
my @stop;
for my $f (@rs) {
    my $c = strip($resolved{$f});
    my $n = 0;
    for my $l (split /\n/, $c) {
        $n++;
        while ($l =~ /\bcrate::(\w+)/g) {
            my $x = $1;
            next if $moved{$x} || $held{$x} || $other{$x} || !$srv_lib->{$x};
            push @stop, "$f:$n crate::$x stays in betterlite-server";
        }
    }
}
die "the module list is wrong:\n  " . join("\n  ", @stop) . "\n" if @stop;
for my $f (@rs) {
    my $raw = slurp($f);
    die "$f uses a feature other than testing\n" if $raw =~ /feature\s*=\s*"(?!testing")/;
}
my $resolved_files = 0;
for my $f (@rs) {
    next if $resolved{$f} eq slurp($f);
    spit($f, $resolved{$f});
    $resolved_files++;
}
my %in_rs = map { $_ => 1 } @rs;
for my $f (grep { /\.rs$/ && -f $_ && !$in_rs{$_} && !m{^\Q$S\E/fuzz/} } tracked("$S/src", "$S/tests", "$S/benches", "$S/examples")) {
    my $raw = slurp($f);
    my $t = resolve_text($raw, 1);
    next if $t eq $raw;
    spit($f, $t);
    $resolved_files++;
}

# ---- dependencies of the moved files ----
my $srv_toml = slurp("$S/Cargo.toml");
my $srv_dep = dep_lines($srv_toml, "dependencies");
my $srv_dev = dep_lines($srv_toml, "dev-dependencies");
my (%prod, %test);
my $needs_testing = 0;
for my $f (@rs) {
    my $raw = slurp($f);
    $needs_testing = 1 if $raw =~ /feature\s*=\s*"testing"/;
    my ($p, $t) = split_tests(strip($raw));
    if (is_test($f)) { scan("$p\n$t", \%test) } else { scan($p, \%prod); scan($t, \%test) }
}
my (%keyof, %used);
$keyof{ norm($_) } = $_ for keys %$srv_dep, keys %$srv_dev;
my (%new_dep, %new_dev);
for my $n (sort keys %keyof) {
    my $k = $keyof{$n};
    next if $k eq "betterlite-server" || $k eq $PKG;
    my ($p, $t) = ($prod{$n}, $test{$n});
    next unless $p || $t;
    if ($p) {
        $new_dep{$k} = $srv_dep->{$k} // $srv_dev->{$k};
        $new_dev{$k} = $srv_dev->{$k} if $t && $srv_dev->{$k} && $srv_dep->{$k} && $srv_dev->{$k} ne $srv_dep->{$k};
    } else {
        $new_dev{$k} = $srv_dev->{$k} // $srv_dep->{$k};
    }
}
my (%need_other, %need_other_testing);
for my $f (@rs) {
    my $c = strip(slurp($f));
    while ($c =~ /\bcrate::(\w+)/g) { $need_other{ $other{$1} }++ if $other{$1} && !$moved{$1} && $other{$1} ne $name }
    # a test that reaches another crate's testing module needs that crate's testing feature
    while ($c =~ /\bcrate::(\w+)(?:::\w+)*::testing\b/g) { $need_other_testing{ $other{$1} }++ if $other{$1} && !$moved{$1} && $other{$1} ne $name }
}

# ---- move ----
my $lines_moved = 0;
for my $f (@rs) { my $t = slurp($f); $lines_moved += ($t =~ tr/\n//) }
for my $m (@mods) {
    make_path("$C/src");
    git("mv", "$S/src/$m.rs", "$C/src/$m.rs") if -f "$S/src/$m.rs";
    git("mv", "$S/src/$m", "$C/src/$m") if -d "$S/src/$m";
}
my @moved_files = map { s{^\Q$S\E/}{$C/}r } @files;
for my $f (map { s{^\Q$S\E/}{$C/}r } keys %target_files) {
    my $t = slurp($f);
    spit($f, $t) if $t =~ s/\bbetterlite_server::(?=(?:$mods_re)\b)/${LIB}::/g;
}

# files outside src that only moved modules include (data and asset JSON) move along; both crates sit in crates/, so the relative paths stay valid
sub canon {
    my @out;
    for my $seg (split m{/}, shift) {
        next if $seg eq '.' || $seg eq '';
        if ($seg eq '..' && @out && $out[-1] ne '..') { pop @out } else { push @out, $seg }
    }
    return join "/", @out;
}
my %kept_include;
for my $f (grep { /\.rs$/ && -f $_ } tracked("$S/src", "$S/tests", "$S/benches", "$S/examples")) {
    my $t = slurp($f);
    $kept_include{ canon(dirname($f) . "/$1") } = 1 while $t =~ /include_(?:str|bytes)!\(\s*"([^"]+)"/g;
}
my $included_moved = 0;
for my $f (grep { /\.rs$/ } @moved_files) {
    my $old_dir = dirname($f =~ s{^\Q$C\E/}{$S/}r);
    my $t = slurp($f);
    while ($t =~ /include_(?:str|bytes)!\(\s*"([^"]+)"/g) {
        my $src = canon("$old_dir/$1");
        next if $src !~ m{^\Q$S\E/} || $src =~ m{^\Q$S\E/fuzz/} || !-f $src;
        die "$f includes $src, which stays in betterlite-server's src\n" if $src =~ m{^\Q$S\E/src/};
        die "$src is included by $f and by kept code; move it by hand\n" if $kept_include{$src};
        my $dst = $src =~ s{^\Q$S\E/}{$C/}r;
        make_path(dirname($dst));
        git("mv", $src, $dst);
        $included_moved++;
    }
}

# the references the moved files keep: other crates that took modules earlier
my $refs = 0;
for my $f (grep { /\.rs$/ } @moved_files) {
    my $t = slurp($f);
    my $before = $t;
    for my $x (keys %other) {
        next if $moved{$x} || $other{$x} eq $name;
        $refs += () = $t =~ /\bcrate::\Q$x\E\b/g;
        $t =~ s/\bcrate::\Q$x\E\b/betterlite_server_$other{$x}::$x/g;
    }
    spit($f, $t) if $t ne $before;
}

# ---- the new crate ----
my %all = (%held, %moved);
my @pkg_lines = grep { /^(version|edition|license|publish|rust-version|description|repository|authors)\b/ } split /\n/, ($srv_toml =~ /\A\[package\]\n(.*?)^\[/ms)[0];
my $old = $crate_exists ? slurp("$C/Cargo.toml") : "";
my $have_dep = dep_lines($old, "dependencies");
my $have_dev = dep_lines($old, "dev-dependencies");
my %dep = (%$have_dep, %new_dep);
my %dev = (%$have_dev, %new_dev);
for my $o (keys %need_other) { $dep{"betterlite-server-$o"} //= "betterlite-server-$o = { path = \"../betterlite-server-$o\" }" }
for my $o (keys %need_other_testing) { $dev{"betterlite-server-$o"} //= "betterlite-server-$o = { path = \"../betterlite-server-$o\", features = [\"testing\"] }" }
my $has_testing = $needs_testing || $old =~ /^testing\s*=/m;
my $toml = "[package]\nname = \"$PKG\"\n" . join("", map { "$_\n" } @pkg_lines) . "\n";
$toml .= "[features]\ntesting = []\n\n" if $has_testing;
$toml .= "[dependencies]\n" . join("", map { "$dep{$_}\n" } sort { lc $a cmp lc $b } keys %dep) . "\n" if %dep;
$toml .= "[dev-dependencies]\n" . join("", map { "$dev{$_}\n" } sort { lc $a cmp lc $b } keys %dev) . "\n" if %dev;
$toml .= join "", map { "$_\n" } ($old =~ /($target_re)/g), @moved_targets;
$toml .= "[lints]\nworkspace = true\n";
spit("$C/Cargo.toml", $toml);
my @attrs = slurp("$S/src/lib.rs") =~ /^(#!\[.*)$/mg;
spit("$C/src/lib.rs", join("", map { "$_\n" } @attrs) . join("", map { "pub mod $_;\n" } sort keys %all));
git("add", "--", "$C/Cargo.toml", "$C/src/lib.rs");

# ---- betterlite-server ----
my $lib = slurp("$S/src/lib.rs");
$lib =~ s/^(?:pub(?:\(crate\))? )?mod \Q$_\E;\n//mg for @mods;
my %refd;
my @kept = grep { !/^\Q$S\E\/fuzz\// } tracked("$S/src", "$S/tests", "$S/benches", "$S/examples");
my @kept_rs = grep { /\.rs$/ && -f $_ } @kept;
my @kept_paths;
for my $f (@kept_rs) {
    my $c = strip(slurp($f));
    for my $p (use_paths($c)) { push @kept_paths, $p if $moved{ $p->[0] } }
    for my $m (@mods) { while ($c =~ /(?<![\w:])\Q$m\E((?:::\w+)+)/g) { push @kept_paths, [$m, split /::/, substr($1, 2)] } }
}
$refd{ $_->[0] }++ for @kept_paths;
my ($alias_re) = $lib =~ /^(pub\(crate\) use \Q$LIB\E::.*;)\n/m;
my %alias = map { $_ => 1 } (defined $alias_re ? ($alias_re =~ /::\{?([^;}]*)\}?;/)[0] =~ /(\w+)/g : ());
$alias{$_} = 1 for keys %refd;
my @alias = sort keys %alias;
my $alias_line = @alias ? "pub(crate) use ${LIB}::" . (@alias == 1 ? $alias[0] : "{" . join(", ", @alias) . "}") . ";\n" : "";
if (defined $alias_re) { $lib =~ s/^\Q$alias_re\E\n/$alias_line/m }
elsif ($alias_line) { $lib =~ s/^((?:#\[.*\n)*(?:pub )?mod )/$alias_line$1/m or $lib = $alias_line . $lib }
spit("$S/src/lib.rs", $lib);
# a rewrite of the dependency tables
my $st = slurp("$S/Cargo.toml");
$st =~ s/\Q$_\E\n?// for @moved_targets;
$st = add_dep($st, "dependencies", "$PKG = { path = \"../$PKG\" }");
if ($has_testing) {
    $st =~ s/^testing = \[(.*?)\]$/my @i = ($1 =~ m{"([^"]+)"}g, "$PKG\/testing"); my %u = map { $_ => 1 } @i; "testing = [" . join(", ", map { "\"$_\"" } sort keys %u) . "]"/me;
}
# dependencies only the moved files used leave the server
my %kept_use;
scan(strip(slurp($_)), \%kept_use) for @kept_rs;
for my $k (sort keys %new_dep, keys %new_dev) {
    next if $kept_use{ norm($k) } || $k =~ /^betterlite-server-/;
    for my $sec ("dependencies", "dev-dependencies") {
        my $l = dep_lines($st, $sec)->{$k};
        next if !$l || $l =~ /optional/ || $st =~ /"(?:dep:)?\Q$k\E[\/"]/;
        $st = del_dep($st, $sec, $k);
        print "dropped unused dependency $k from $S/Cargo.toml [$sec]\n";
    }
}
spit("$S/Cargo.toml", $st);

# ---- items of the moved modules the kept code names must be pub ----
my @made_pub;
sub child_file {
    my ($file, $n) = @_;
    my $dir = dirname($file);
    my $cdir = $file =~ m{/mod\.rs$} ? $dir : $file =~ s/\.rs$//r;
    return -f "$cdir/$n.rs" ? "$cdir/$n.rs" : -f "$cdir/$n/mod.rs" ? "$cdir/$n/mod.rs" : undef;
}
sub publicize {
    my ($file, $re, $what) = @_;
    my $t = slurp($file);
    my $n = ($t =~ s/$re/$1pub $2/mg);
    return 0 unless $n;
    push @made_pub, "$what in $file";
    spit($file, $t);
    return $n;
}
my %seen_path;
for my $p (@kept_paths) {
    my $key = join "::", @$p;
    next if $seen_path{$key}++;
    my $m = $p->[0];
    my $file = -f "$C/src/$m.rs" ? "$C/src/$m.rs" : "$C/src/$m/mod.rs";
    for my $i (1 .. $#$p) {
        my $seg = $p->[$i];
        next if $seg eq 'self' || $seg eq '*';
        my $child = child_file($file, $seg);
        if ($child) {
            publicize($file, qr/^(\s*)pub\((?:crate|super|in [^)]*)\)\s+(mod\s+\Q$seg\E\s*;)/m, "mod $seg");
            $file = $child;
            next;
        }
        my $t = slurp($file);
        my $found = $t =~ /^\s*pub(?:\([^)]*\))?\s+(?:async\s+)?(?:unsafe\s+)?(?:fn|struct|enum|type|const|static|trait|union)\s+\Q$seg\E\b/m;
        if (!$found) { push @made_pub, "UNRESOLVED $key (a re-export, macro or inline module; check by hand)"; last }
        publicize($file, qr/^(\s*)pub\((?:crate|super|in [^)]*)\)\s+((?:async\s+)?(?:unsafe\s+)?(?:fn|struct|enum|type|const|static|trait|union)\s+\Q$seg\E\b)/m, "item $seg");
        # fields of a struct and methods of its impl blocks
        $t = slurp($file);
        my $n = 0;
        if ($t =~ /^\s*(?:pub(?:\([^)]*\))?\s+)?struct\s+\Q$seg\E\b[^;{]*\{/m) {
            my $s = $+[0];
            my ($d, $i2) = (1, $s);
            while ($d && $i2 < length $t) { my $ch = substr($t, $i2++, 1); $d++ if $ch eq '{'; $d-- if $ch eq '}' }
            my $body = substr($t, $s, $i2 - $s);
            $n += ($body =~ s/^(\s*)pub\((?:crate|super)\)\s+(\w+\s*:)/$1pub $2/mg);
            substr($t, $s, $i2 - $s) = $body;
        }
        while ($t =~ /^impl(?:<[^>]*>)?\s+\Q$seg\E(?:<[^>]*>)?\s*(?:where[^{]*)?\{/mg) {
            my $s = $+[0];
            my ($d, $i2) = (1, $s);
            while ($d && $i2 < length $t) { my $ch = substr($t, $i2++, 1); $d++ if $ch eq '{'; $d-- if $ch eq '}' }
            my $body = substr($t, $s, $i2 - $s);
            $n += ($body =~ s/^(\s*)pub\((?:crate|super)\)\s+((?:const\s+)?(?:async\s+)?fn\s)/$1pub $2/mg);
            substr($t, $s, $i2 - $s) = $body;
            pos($t) = $s;
        }
        if ($n) { spit($file, $t); push @made_pub, "$n members of $seg in $file" }
        last;
    }
}

# ---- fuzz targets of the moved modules ----
my $mod_re = join "|", map { quotemeta } @mods;
my $sfuzz = slurp("$S/fuzz/Cargo.toml");
my @fuzz;
for my $t (tracked("$S/fuzz/fuzz_targets")) {
    my $c = slurp($t);
    next unless $c =~ /\bbetterlite_server::(?:$mod_re)\b/;
    my @other_use = grep { !/^(?:$mod_re)$/ } $c =~ /\bbetterlite_server::(\w+)/g;
    die "$t uses moved and unmoved modules (@other_use); split the target first\n" if @other_use;
    push @fuzz, basename($t, ".rs");
}
my %fuzzdeps;
if (@fuzz) {
    my $fdir = "$C/fuzz";
    make_path("$fdir/fuzz_targets");
    my %tt;
    for my $t (@fuzz) {
        git("mv", "$S/fuzz/fuzz_targets/$t.rs", "$fdir/fuzz_targets/$t.rs");
        if (-d "$S/fuzz/corpus/$t") { make_path("$fdir/corpus"); git("mv", "$S/fuzz/corpus/$t", "$fdir/corpus/$t") }
        my $x = slurp("$fdir/fuzz_targets/$t.rs");
        $x =~ s/\bbetterlite_server::/${LIB}::/g;
        spit("$fdir/fuzz_targets/$t.rs", $x);
        scan(strip($x), \%tt);
    }
    my $fdeps = dep_lines($sfuzz, "dependencies");
    my %fk = map { norm($_) => $_ } keys %$fdeps;
    my $ftoml = -f "$fdir/Cargo.toml" ? slurp("$fdir/Cargo.toml") : "";
    my %fd = %{ dep_lines($ftoml, "dependencies") };
    for my $n (sort keys %tt) { next unless $fk{$n}; my $k = $fk{$n}; next if $k eq "betterlite-server"; $fd{$k} //= $fdeps->{$k} }
    $fd{$PKG} = "$PKG = { path = \"..\"" . ($has_testing ? ", features = [\"testing\"]" : "") . " }";
    $fd{"libfuzzer-sys"} //= $fdeps->{"libfuzzer-sys"};
    my @bins = $ftoml =~ /^\[\[bin\]\]\nname = "([^"]+)"/mg;
    my %bin = map { $_ => 1 } (@bins, @fuzz);
    my $head = $sfuzz =~ /\A(.*?)^\[dependencies\]/ms ? $1 : die "fuzz Cargo.toml has no [dependencies]\n";
    $head =~ s/name = "betterlite-server-fuzz"/name = "$FUZZPKG"/;
    my $out = $head . "[dependencies]\n" . join("", map { "$fd{$_}\n" } sort { lc $a cmp lc $b } keys %fd) . "\n";
    $out .= "[[bin]]\nname = \"$_\"\npath = \"fuzz_targets/$_.rs\"\ntest = false\ndoc = false\nbench = false\n\n" for sort keys %bin;
    $out =~ s/\n+\z/\n/;
    spit("$fdir/Cargo.toml", $out);
    git("add", "--", "$fdir/Cargo.toml");
    # dependencies only the moved targets used leave the server's fuzz package
    my %left;
    scan(strip(slurp($_)), \%left) for tracked("$S/fuzz/fuzz_targets");
    for my $n (sort keys %tt) {
        next unless $fk{$n};
        my $k = $fk{$n};
        next if $left{$n} || $k eq "betterlite-server" || $k eq "libfuzzer-sys";
        $sfuzz = del_dep($sfuzz, "dependencies", $k);
        print "dropped unused dependency $k from $S/fuzz/Cargo.toml [dependencies]\n";
    }
    for my $t (@fuzz) { $sfuzz =~ s/\[\[bin\]\]\nname = "\Q$t\E"\npath = "[^"]*"\ntest = false\ndoc = false\nbench = false\n\n?//; }
    # removing the last [[bin]] block leaves the blank line before it
    $sfuzz =~ s/\n+\z/\n/;
    spit("$S/fuzz/Cargo.toml", $sfuzz);
}
for my $f (grep { /\.rs$/ } @moved_files) {
    my $t = slurp($f);
    while ($t =~ m{fuzz/corpus/(\w+)}g) { warn "MISSING corpus $C/fuzz/corpus/$1 read by $f\n" unless -d "$C/fuzz/corpus/$1" }
}

# ---- users outside ----
my %pkgs;
my $outside = 0;
my @users = grep { /\.rs$/ && !m{^\Q$C\E/} && !m{^\Q$S\E/} && -f $_ } tracked("*.rs");
for my $f (@users) {
    my $t = slurp($f);
    die "$f: betterlite_server::{...} group; rewrite by hand\n" if $t =~ /\bbetterlite_server::\{[^}]*\b(?:$mod_re)\b/;
    # a comment that names a moved path is rewritten too, but only code needs the dependency
    my $in_code = () = strip($t) =~ /\bbetterlite_server::(?:$mod_re)\b/g;
    my $n = ($t =~ s/\bbetterlite_server::(?=(?:$mod_re)\b)/${LIB}::/g);
    next unless $n;
    spit($f, $t);
    $outside += $n;
    next unless $in_code;
    my $d = dirname($f);
    $d = dirname($d) while $d ne "." && !-f "$d/Cargo.toml";
    $pkgs{$d}++;
}
my %changed_pkg;
for my $d (sort keys %pkgs) {
    my $toml_f = "$d/Cargo.toml";
    my $t = slurp($toml_f);
    my ($sec, $line);
    for my $s ("dependencies", "dev-dependencies") { my $dl = dep_lines($t, $s); if ($dl->{"betterlite-server"}) { ($sec, $line) = ($s, $dl->{"betterlite-server"}); last } }
    die "$toml_f has no betterlite-server dependency line\n" unless $line;
    die "$toml_f names betterlite-server as a workspace dependency; edit it by hand\n" if $line =~ /workspace/;
    my $new = $line =~ s/^betterlite-server\b/$PKG/r =~ s{([/"])betterlite-server"}{$1$PKG"}r;
    $new =~ s/,\s*features = \["testing"\]// unless $has_testing;
    $t = add_dep($t, $sec, $new);
    my $still = 0;
    for my $f (tracked("$d/*.rs")) { next unless -f $f; $still = 1 if strip(slurp($f)) =~ /\bbetterlite_server\b(?!_)/ }
    $t = del_dep($t, $sec, "betterlite-server") unless $still;
    spit($toml_f, $t);
    $changed_pkg{$d} = 1;
}
# the server's own integration tests, benches and examples, also a [[test]] whose path sits under src
my %target_rs = map { $_ => 0 } grep { /\.rs$/ && -f $_ } tracked("$S/tests", "$S/benches", "$S/examples");
my @target_roots = slurp("$S/Cargo.toml") =~ /^\[\[(?:test|bench|example)\]\]\n(?:[^\[\n][^\n]*\n)*?path = "([^"]+)"/mg;
walk("$S/$_", 0, \%target_rs) for grep { -f "$S/$_" } @target_roots;
for my $f (sort keys %target_rs) {
    my $t = slurp($f);
    my $n = ($t =~ s/\bbetterlite_server::(?=(?:$mod_re)\b)/${LIB}::/g);
    if ($n) { spit($f, $t); $outside += $n }
}

# ---- deny.toml ----
my %users_of;
for my $f (tracked("*Cargo.toml")) {
    my $t = slurp($f);
    next unless $t =~ /^\Q$PKG\E\s*=|^\Q$PKG\E\.workspace/m;
    my ($pn) = $t =~ /^name = "([^"]+)"/m;
    $users_of{$pn} = 1 if $pn;
}
my $deny = slurp("deny.toml");
if (@fuzz && $deny !~ /"\Q$FUZZPKG\E"/) {
    $deny =~ s{^(exclude = \[)([^\]]*)\]}{
        my ($pre, $body) = ($1, $2);
        my @e = sort(($body =~ /"([^"]+)"/g), $FUZZPKG);
        $pre . join(", ", map { "\"$_\"" } @e) . "]"
    }me or die "deny.toml has no [graph] exclude\n";
}
my $entry = "  { crate = \"$PKG\", wrappers = [" . join(", ", map { "\"$_\"" } sort keys %users_of) . "] },\n";
if ($deny =~ /^  \{ crate = "\Q$PKG\E", wrappers = \[.*\] \},\n/m) { $deny =~ s/^  \{ crate = "\Q$PKG\E", wrappers = \[.*\] \},\n/$entry/m }
else {
    my @l = split /^/, $deny;
    my $last;
    for my $i (0 .. $#l) { $last = $i if $l[$i] =~ /^  \{ crate = "betterlite-server[-"]/ }
    die "deny.toml has no betterlite-server wrapper entry\n" unless defined $last;
    splice @l, $last + 1, 0, $entry;
    $deny = join "", @l;
}
# a dependency that lists the crates allowed to use it (betterlite-router) gets the new crate on that list
for my $d (sort keys %{{ %dep, %dev }}) {
    $deny =~ s{^(  \{ crate = "\Q$d\E", wrappers = \[)([^\]]*)(\] \},)$}{
        my ($pre, $body, $post) = ($1, $2, $3);
        my %w = map { $_ => 1 } ($body =~ /"([^"]+)"/g), $PKG;
        $pre . join(", ", map { "\"$_\"" } sort keys %w) . $post
    }me;
}
spit("deny.toml", $deny);

# ---- task files ----
my %run = map { basename($_) => 1 } glob "$WT/B*";
my %fuzzset = map { $_ => 1 } @fuzz;
my $fuzz_re = join "|", map { quotemeta } @fuzz;
my %link;
# where a module named in a check lives after the move: M in the new crate, S in betterlite-server (planned paths count), N in another crate
sub module_kind {
    my ($m, $planned) = @_;
    return "M" if $moved{$m} || ($other{$m} // "") eq $name;
    return "S" if $srv_lib->{$m} || $planned->{$m};
    return "N";
}
# a corpus replay lives with the module whose tests replay it, as any open task links them
sub corpus_kind {
    my ($r, $planned, $planned_fuzz) = @_;
    return "M" if $fuzzset{$r} || $moved{$r};
    my @kinds = map { module_kind($_, $planned) } @{ $link{$r} || [] };
    return "M" if @kinds && !grep { $_ ne "M" } @kinds;
    return "S" if grep { $_ eq "S" } @kinds;
    return "S" if $planned_fuzz->{$r} || -f "$S/fuzz/fuzz_targets/$r.rs";
    return "N";
}
# the terms before a nextest filter's first ` - `, as [function, argument] pairs, and the text after it
sub filter_terms {
    my $cmd = shift;
    (my $flat = $cmd) =~ s/\s+/ /g;
    my (undef, $filter) = $flat =~ /-E (['"])(.*?)\1/;
    return ([], "") unless defined $filter;
    my ($pos, $neg) = ($filter, "");
    ($pos, $neg) = ($1, $2) if $pos =~ /^(.*?\)) - (.*)$/;
    my @terms;
    push @terms, [$1, $2] while $pos =~ /\b(test|package)\(([^)]*)\)/g;
    return (\@terms, $neg);
}
sub filter_modules {
    my $terms = shift;
    my @mods;
    for my $term (@$terms) {
        push @mods, split /\|/, $1 if $term->[0] eq "test" && $term->[1] =~ m{^/\^?\(?([\w|]+)\)?::};
    }
    return @mods;
}
sub term_kinds {
    my ($terms, $planned, $planned_fuzz) = @_;
    my @kinds;
    for my $term (@$terms) {
        my ($fn, $arg) = @$term;
        if ($fn eq "package") { push @kinds, "N"; next }
        if ($arg =~ m{^/\^?\(?([\w|]+)\)?::}) { push @kinds, map { module_kind($_, $planned) } split /\|/, $1; next }
        if ($arg =~ m{^/?\^?replays_the_(\w+)_corpus\$?/?$}) { push @kinds, corpus_kind($1, $planned, $planned_fuzz); next }
        push @kinds, "S";
    }
    return @kinds;
}
# a run value with its continuation lines, as [first, last] line indexes
sub run_spans {
    my $l = shift;
    my @spans;
    for (my $i = 0; $i < @$l; $i++) {
        next unless $l->[$i] =~ /^(\s*)run: /;
        my $indent = length $1;
        my $j = $i;
        $j++ while $j + 1 < @$l && $l->[$j + 1] =~ /^(\s*)\S/ && length($1) > $indent;
        push @spans, [$i, $j];
        $i = $j;
    }
    return @spans;
}
sub planned_corpora {
    my $t = shift;
    my %c = map { $_ => 1 } $t =~ m{\Q$S\E/fuzz/(?:fuzz_targets|corpus)/(\w+)}g;
    return %c;
}
# links each corpus a task names to the modules whose test filter excludes its replay, or that its text names as <module>::tests::replays_the_<corpus>_corpus
sub add_links {
    my $t = shift;
    while ($t =~ /\b(\w+)::tests::replays_the_(\w+)_corpus\b/g) { push @{ $link{$2} }, $1 }
    my %planned_fuzz = planned_corpora($t);
    my @l = split /^/, $t;
    for my $span (run_spans(\@l)) {
        for my $cmd (split /&&/, join "", @l[$span->[0] .. $span->[1]]) {
            my ($terms, $neg) = filter_terms($cmd);
            my @mods = filter_modules($terms);
            next unless @mods;
            push @{ $link{$_} }, @mods for $neg =~ /replays_the_(\w+)_corpus/g;
            next unless $neg =~ m{test\(/\^?replays_the_/\)};
            push @{ $link{$_} }, @mods for keys %planned_fuzz;
        }
    }
}
sub rewrite_text {
    my ($t, $with_cmds) = @_;
    my $n = 0;
    my @mixed;
    $n += ($t =~ s{crates/betterlite-server/src/($mod_re)(?![\w])}{crates/$PKG/src/$1}g);
    if (@fuzz) {
        $n += ($t =~ s{crates/betterlite-server/fuzz/fuzz_targets/($fuzz_re)\.rs}{$C/fuzz/fuzz_targets/$1.rs}g);
        $n += ($t =~ s{crates/betterlite-server/fuzz/corpus/($fuzz_re)(?![\w])}{$C/fuzz/corpus/$1}g);
    }
    $n += ($t =~ s/\bbetterlite_server::(?=(?:$mod_re)\b)/${LIB}::/g);
    if ($with_cmds) {
        my %planned = map { $_ => 1 } $t =~ m{\Q$S\E/src/(\w+)}g;
        my %planned_fuzz = planned_corpora($t);
        my @l = split /^/, $t;
        for my $span (run_spans(\@l)) {
            my @cmds = split /(&&)/, join "", @l[$span->[0] .. $span->[1]];
            for my $cmd (@cmds) {
                next unless $cmd =~ /-p\s+betterlite-server(?![-\w])|package\(betterlite-server\)/;
                my ($terms) = filter_terms($cmd);
                my @kinds = term_kinds($terms, \%planned, \%planned_fuzz);
                next unless grep { $_ eq "M" } @kinds;
                if (grep { $_ eq "S" } @kinds) {
                    (my $flat = $cmd) =~ s/\s+/ /g;
                    push @mixed, $flat;
                    next;
                }
                $n++ if $cmd =~ s/(-p\s+)betterlite-server(?![-\w])/$1$PKG/g;
                $n++ if $cmd =~ s/package\(betterlite-server\)/package($PKG)/g;
            }
            @l[$span->[0] .. $span->[1]] = split /^/, join "", @cmds;
        }
        $t = join "", @l;
        for my $r (sort keys %planned_fuzz) {
            next if $fuzzset{$r} || corpus_kind($r, \%planned, {}) ne "M";
            $n += ($t =~ s{\Q$S\E/fuzz/fuzz_targets/\Q$r\E\.rs}{$C/fuzz/fuzz_targets/$r.rs}g);
            $n += ($t =~ s{\Q$S\E/fuzz/corpus/\Q$r\E(?![\w])}{$C/fuzz/corpus/$r}g);
        }
        if ($t =~ m{\Q$C\E/fuzz/(?:fuzz_targets|corpus)/} && $t !~ m{\Q$S\E/fuzz/(?:fuzz_targets|corpus)/}) {
            $n += ($t =~ s{\Q$S\E/fuzz/Cargo\.toml}{$C/fuzz/Cargo.toml}g);
        }
    }
    if ($n && $t !~ m{crates/betterlite-server/(?:src|fuzz|tests)}) { $t =~ s{crates/betterlite-server/Cargo\.toml}{$C/Cargo.toml}g }
    return ($t, $n, \@mixed);
}
my (@task_changed, @skipped_running, @mixed_checks, @open_tasks);
for my $b (sort glob ".development/backlog/B*.yaml") {
    my $y = slurp($b);
    my ($id) = $y =~ /^id: (\S+)/m;
    my ($st) = $y =~ /^status: (\S+)/m;
    my ($file) = $y =~ /^file: (\S+)/m;
    next unless $id && $st && $st eq "todo" && $file && $file ne "null";
    my $tf = ".development/$file";
    push @open_tasks, [$id, $tf] if -f $tf;
}
add_links(slurp($_->[1])) for @open_tasks;
for my $task (@open_tasks) {
    my ($id, $tf) = @$task;
    my (undef, $probe, $mixed) = rewrite_text(slurp($tf), 1);
    push @mixed_checks, map { "$id: $_" } @$mixed;
    next unless $probe;
    if ($run{$id}) { push @skipped_running, $id; next }
    my ($t, $n) = rewrite_text(slurp($tf), 1);
    spit($tf, $t);
    push @task_changed, $tf;
}
for my $f (tracked("docs/deviations/*", ".ast-grep/rules/*.yml")) {
    my ($t, $n) = rewrite_text(slurp($f), 0);
    next unless $n;
    spit($f, $t);
    push @task_changed, $f;
}

# ---- format and lock ----
my @fmt = grep { -f $_ } (grep { /\.rs$/ } @moved_files), (map { "$C/fuzz/fuzz_targets/$_.rs" } @fuzz), @users, @kept_rs, keys %target_rs;
my @dirty = split /\n/, `git status --short`;
@fmt = grep { my $f = $_; grep { / \Q$f\E$/ || / \Q$f\E / } @dirty } @fmt;
system("rustfmt", "--edition", "2024", @fmt) == 0 or die "rustfmt failed\n" if @fmt;
system("$cargo update --workspace --offline") == 0 or die "cargo update failed\n";
# a fn widened to pub can draw a new lint (must_use_candidate); clippy's own fix settles it
system("$cargo clippy --fix --allow-dirty --allow-staged --lib --locked -p $PKG") == 0 or die "clippy --fix failed\n" if grep { /^item / } @made_pub;

print "moved to $C: @mods\n";
print "files moved: " . scalar(@moved_files) . " (" . scalar(@rs) . " rust), lines moved: $lines_moved\n";
print "references rewritten: " . ($refs + $outside) . " ($refs inside the moved files, $outside outside)\n";
print "files that now name a re-export's target: $resolved_files\n";
print "included data files moved: $included_moved\n";
print "items made pub: " . scalar(grep { !/^UNRESOLVED/ } @made_pub) . "\n";
print "  $_\n" for @made_pub;
print "fuzz targets moved: " . (@fuzz ? "@fuzz" : "none") . "\n";
print "alias in betterlite-server: " . ($alias_line || "none") . "\n";
print "outside packages changed: " . (join(", ", sort keys %changed_pkg) || "none") . "\n";
print "running flows skipped (their task files still name moved paths): " . (join(" ", @skipped_running) || "none") . "\n";
print "checks that test moved and staying modules in one command (split them by hand; hold these tasks too):\n";
print "  $_\n" for @mixed_checks;
print "running flows: " . join(" ", sort keys %run) . "\n";
print "task, deviation and lint rule files changed: " . scalar(@task_changed) . "\n";
print "  $_\n" for @task_changed;
