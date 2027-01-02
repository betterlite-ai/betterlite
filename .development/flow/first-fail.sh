#!/usr/bin/env bash
# Prints the first two distinct FAIL lines of a gate run, each followed by a space; a log that gh can't fetch or that has none gives nothing. Usage: bash first-fail.sh <run id>, with GH_REPO and GH_TOKEN set
self=$(readlink -f "$0") || exit 1
P=${self%/*}
log=$(bash "${P}/failed-log.sh" "$1")
fails=$(grep -a -o -E 'FAIL [a-z0-9-]+ \([0-9]+s\): .*|FAIL \[ *[0-9.]+s\] (\( *[0-9]+/[0-9]+\) )?[A-Za-z0-9_-]+ [^ ]+' <<< "${log}") || exit 0
awk -v ORS=' ' '{ sub(/\( *[0-9]+\/[0-9]+\) /, "") } !seen[$0]++ { print; if (++n == 2) exit }' <<< "${fails}"
