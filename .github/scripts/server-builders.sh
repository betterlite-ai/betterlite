#!/usr/bin/env bash
# Prints the workspace packages whose build compiles betterlite-server, one per line; with --drop it filters an oracle-groups plan on stdin to the cases that run without it
set -euo pipefail
builders=$(cargo tree --locked --workspace --invert betterlite-server --edges normal,build,dev --prefix none --format '{p}' | cut -d ' ' -f 1 | sort -u)
if [[ ${1:-} != --drop ]]; then
  echo "${builders}"
  exit 0
fi
# a plan line starts with the package that runs the case, and a gateway case runs the betterlite binary
awk -v builders=" gateway ${builders//$'\n'/ } " '!index(builders, " " $1 " ")'
