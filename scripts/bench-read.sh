#!/bin/sh
# Times cold reads from a library, as an app reads (ADR-0038): run it before
# and after every change to the read path, against the same library.
#
#   scripts/bench-read.sh LIBRARY [MATCH]
#
# Takes the largest file in LIBRARY (or the largest whose record matches
# MATCH), then reads at random places, so the chunks aren't here yet:
# a 16 KiB read, three 1 MiB reads, and one 64 MiB read. Each place is new,
# but a read can still land on chunks an earlier one fetched; with a large
# file that's rare. VORK names the CLI (default: vork-storage on PATH).
set -eu

lib=${1:?usage: bench-read.sh LIBRARY [MATCH]}
match=${2:-}
vork=${VORK:-vork-storage}

# The record lines, one record a paragraph; the largest file's read cap.
cap=$("$vork" query "$lib" | awk -v m="$match" '
    /^[^ ]/ { if (rec != "" && (m == "" || index(rec, m))) flush(); rec = $0; caps = ""; next }
    { rec = rec "\n" $0; if ($1 == "block") caps = caps " " $2 }
    function flush(   n, i, c, f, s) {
        n = split(caps, c, " ")
        for (i = 1; i <= n; i++) {
            f = split(c[i], parts, ":"); s = parts[f] + 0
            if (s > best) { best = s; cap = c[i] }
        }
    }
    END { if (rec != "" && (m == "" || index(rec, m))) flush(); print cap }')
[ -n "$cap" ] || { echo "no file in $lib${match:+ matching $match}" >&2; exit 1; }
size=${cap##*:}
echo "$lib: a file of $size bytes"

now_ms() { date +%s%3N; }
rand() { # a random offset where LEN bytes fit
    r=$(od -An -N6 -tu8 /dev/urandom | tr -d ' ')
    echo $(( r % ($size - $1) ))
}
read_at() { # LEN: time one cold read
    off=$(rand "$1")
    t0=$(now_ms)
    got=$("$vork" read "$cap" --offset "$off" --len "$1" --library "$lib" --wait 300 | wc -c)
    t1=$(now_ms)
    ms=$(( t1 - t0 ))
    [ "$ms" -gt 0 ] || ms=1
    printf '%9s bytes at %12s: %7s ms  %8s KB/s\n' "$got" "$off" "$ms" $(( got / ms ))
}

read_at 16384
for _ in 1 2 3; do read_at 1048576; done
read_at 67108864
