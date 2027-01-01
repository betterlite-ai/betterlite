#!/usr/bin/env bash
set -euo pipefail
mode=${1}
shift
cache=target/lint-cache
debug=target/debug
shopt -s nullglob
trees=$(git ls-tree -d --full-tree --format='%(objectname) %(path)' HEAD:crates)
while read -r tree name; do
  # A primary package must run Clippy even if main built the same tree as a dependency.
  if [[ " ${*} " == *" -p ${name} "* || ${1:-} == --workspace ]]; then continue; fi
  folder=${cache}/${name}/${tree}
  if [[ ${mode} == save ]]; then
    for lib in "${debug}/.fingerprint/${name}-"*/"lib-${name//-/_}"; do
      fingerprint=${lib%/*}
      metadata=${debug}/deps/lib${name//-/_}-${fingerprint##*-}.rmeta
      [[ -s ${metadata} ]] || continue
      mkdir -p "${folder}"/{.fingerprint,deps}
      cp -a "${fingerprint}" "${folder}/.fingerprint/"
      cp -a "${metadata}" "${folder}/deps/"
    done
  elif [[ -d ${folder} ]]; then
    # Cargo compares source mtimes with dep-info, and a fresh checkout postdates the cache.
    find "crates/${name}" -type f -name '*.rs' -exec touch -d @1 {} +
    mkdir -p "${debug}"
    cp -a "${folder}/." "${debug}/"
  fi
done <<< "${trees}"
