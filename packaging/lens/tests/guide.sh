#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
cd "${root}"

readme=packaging/lens/README.md
compose=packaging/lens/compose.yaml
build=packaging/lens/compose.build.yaml

fail() {
  printf 'guide-check: %s\n' "$1" >&2
  exit 1
}

contains() {
  grep -Fq -- "$2" "$1" || fail "$1 is missing: $2"
}

refuses() {
  if grep -Eqi -- "$2" "$1"; then
    fail "$1 matches [$2]: $3"
  fi
}

section() {
  awk -v heading="## $1" '
    $0 == heading { inside = 1; next }
    inside && /^## / { exit }
    inside { print }
  ' "${readme}"
}

for file in "${readme}" "${compose}" "${build}"; do
  test -f "${file}" || fail "${file} does not exist"
done

expected=(
  "Deployment status"
  "Start a worker"
  "Configure a lens"
  "Read the results"
  "What a scan does"
  "Operations and limits"
  "API access"
  "Quality evaluation"
  "Upgrading from the original Lens API"
)
headings_text="$(sed -n 's/^## //p' "${readme}")" || fail "cannot read the sections of ${readme}"
headings=()
while IFS= read -r heading; do
  headings+=("${heading}")
done <<< "${headings_text}"
[[ ${#headings[@]} -eq ${#expected[@]} ]] || fail "the guide has ${#headings[@]} sections, expected ${#expected[@]}"
index=0
for heading in "${expected[@]}"; do
  [[ ${headings[index]} == "${heading}" ]] || fail "section $((index + 1)) is [${headings[index]}], expected [${heading}]"
  index=$((index + 1))
done

status="$(section "Deployment status")"
for text in CLICKHOUSE_URL CLICKHOUSE_READER_URL "Lens storage is unavailable" "HTTP 501" 503 409; do
  grep -Fq -- "${text}" <<< "${status}" || fail "the Deployment status section is missing: ${text}"
done
evaluation="$(section "Quality evaluation")"
grep -Fq -- "is an external tool" <<< "${evaluation}" || fail "the Quality evaluation section does not call the evaluator external"
grep -Fq -- "https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/" <<< "${evaluation}" || fail "the Quality evaluation section does not link the pinned evaluator"

for name in LITELLM_URL LENS_WORKER_TOKEN LENS_WORKER_IMAGE LENS_WORKER_TMP_SIZE; do
  grep -Eq -- "\\\$\\{${name}(:[?-]|\\})" "${compose}" || fail "${compose} does not read ${name}"
  grep -Eq -- "^- \`${name}\` is " "${readme}" || fail "the guide does not document ${name}"
done
required="$(grep -oE '\$\{[A-Z_]+:\?' "${compose}" | sed -E 's/^\$\{//; s/:\?$//')" || fail "${compose} declares no required variable"
[[ -n ${required} ]] || fail "${compose} declares no required variable"
while IFS= read -r name; do
  grep -Eq -- "^- \`${name}\` is required" "${readme}" || fail "${compose} requires ${name}, the guide does not say so"
done <<< "${required}"
defaults="$(grep -oE '\$\{[A-Z_]+:-[^}]*\}' "${compose}" | sed -E 's/^\$\{//; s/\}$//')" || fail "${compose} declares no defaulted variable"
[[ -n ${defaults} ]] || fail "${compose} declares no defaulted variable"
while IFS= read -r declaration; do
  name="${declaration%%:-*}"
  value="${declaration#*:-}"
  contains "${readme}" "- \`${name}\` is optional and defaults to \`${value}\`."
done <<< "${defaults}"
documented="$(grep -oE "^- \`[A-Z_]+\` is " "${readme}" | sed -E "s/^- \`([A-Z_]+)\` is /\\1/")" || fail "the guide documents no variable"
while IFS= read -r name; do
  grep -Fq -- "\${${name}:" "${compose}" || fail "the guide documents ${name}, ${compose} does not read it"
done <<< "${documented}"

contains "${build}" 'image: betterlite-lens-worker:local'
contains "${readme}" 'docker compose --env-file /path/to/lens.env -f packaging/lens/compose.yaml up -d'
contains "${readme}" 'LENS_WORKER_IMAGE=betterlite-lens-worker:local docker compose --env-file /path/to/lens.env'
contains "${readme}" '-f packaging/lens/compose.yaml -f packaging/lens/compose.build.yaml up -d --build'
contains "${readme}" '/lens/workers/register'
for file in Dockerfile Dockerfile.dockerignore compose.yaml compose.build.yaml tests/files.sh tests/guide.sh; do
  contains "${readme}" "\`packaging/lens/${file}\`"
done
referenced="$(grep -oE 'packaging/lens/[A-Za-z0-9._/-]*[A-Za-z0-9_]' "${readme}")" || fail "the guide names no path in packaging/lens"
while IFS= read -r path; do
  test -e "${path}" || fail "the guide names ${path}, it does not exist"
done <<< "${referenced}"

refuses "${readme}" 'ghcr\.io|docker\.io/|@sha256:|--platform|linux/(amd|arm)64' 'the guide names a published image, digest or architecture'
refuses "${readme}" 'python[0-9.]* -m' 'the guide runs a Python module'
refuses "${readme}" 'prisma' 'the guide runs a Prisma command'
refuses "${readme}" '/engine/' 'the guide calls the retired /engine API'

examples=0
inside=0
block=""
while IFS= read -r line; do
  if [[ ${inside} -eq 0 && ${line} == '```bash' ]]; then
    inside=1
    block=""
  elif [[ ${inside} -eq 1 && ${line} == '```' ]]; then
    inside=0
    examples=$((examples + 1))
    bash -n <<< "${block}" || fail "bash example ${examples} does not parse"
  elif [[ ${inside} -eq 1 ]]; then
    block+="${line}"$'\n'
  fi
done < "${readme}"
[[ ${inside} -eq 0 ]] || fail "the last bash example is not closed"
[[ ${examples} -ge 5 ]] || fail "the guide has ${examples} bash examples, expected at least 5"
