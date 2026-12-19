#!/bin/bash
set -u

base=.
[[ ${BASH_SOURCE[0]} == */* ]] && base=${BASH_SOURCE[0]%/*}
here="$(cd -- "${base}/.." && pwd)"
root="$(cd -- "${here}/../.." && pwd)"
readme="${here}/README.md"
structure="${here}/tests/nonroot.yaml"
dockerfile="${here}/Dockerfile.non_root"

fail() {
  echo "FAIL: $1" >&2
  exit 1
}

expect_line() {
  local file=$1 line=$2 problem=$3
  grep -Fxq -- "${line}" "${file}" || fail "${problem}: ${file} has no line [${line}]"
}

expect_text() {
  local file=$1 text=$2 problem=$3
  grep -Fq -- "${text}" "${file}" || fail "${problem}: ${file} has no line containing [${text}]"
}

refute_text() {
  local file=$1 text=$2 problem=$3
  if grep -Fqi -- "${text}" "${file}"; then
    fail "${problem}: ${file} contains [${text}]"
  fi
}

refute_pattern() {
  local file=$1 pattern=$2 problem=$3
  if grep -Eqi -- "${pattern}" "${file}"; then
    fail "${problem}: ${file} matches [${pattern}]"
  fi
}

[[ -f ${readme} ]] || fail "missing file ${readme}"
[[ -f ${structure} ]] || fail "missing file ${structure}"
[[ -f ${dockerfile} ]] || fail "missing file ${dockerfile}"

headings_text="$(sed -n 's/^## \(.*\)$/\1/p' "${readme}")" || fail "cannot read the section headings of ${readme}"
[[ -n ${headings_text} ]] || fail "${readme} has no section headings"
headings=()
while IFS= read -r heading; do
  headings+=("${heading}")
done <<< "${headings_text}"
expected_headings=(Quickstart Prerequisites "Building and Running the Application" "Hardened / Offline Testing" Troubleshooting)
[[ ${#headings[@]} -eq ${#expected_headings[@]} ]] || fail "README has ${#headings[@]} section headings, expected ${#expected_headings[@]}"
index=0
for heading in "${expected_headings[@]}"; do
  [[ ${headings[index]-} == "${heading}" ]] || fail "README section $((index + 1)) is [${headings[index]-}], expected [${heading}]"
  index=$((index + 1))
done

refute_text "${readme}" "prisma" "the guide describes a Python stack"
refute_text "${readme}" "node" "the guide describes a JavaScript toolchain"
refute_text "${readme}" "![" "the guide contains a badge or image"
refute_pattern "${readme}" '<[a-z/]' "the guide contains HTML"

expect_line "${readme}" "- Docker" "prerequisites list Docker"
expect_line "${readme}" "- Docker Compose" "prerequisites list Docker Compose"
expect_text "${readme}" "openssl rand -hex 32" "quickstart key generation"
expect_text "${readme}" "LITELLM_MASTER_KEY=your-secret-key" "master key placeholder"
expect_text "${readme}" "LITELLM_SALT_KEY" "salt key name"
expect_text "${readme}" "docker compose -f docker-compose.quickstart.yml up -d" "quickstart command"
expect_text "${readme}" "docker compose up -d --build" "build command"
expect_text "${readme}" "docker compose ps" "status command"
expect_text "${readme}" "docker compose logs -f litellm" "log command"
expect_text "${readme}" "docker compose down" "stop command"
expect_text "${readme}" "docker compose -f docker-compose.yml -f docker-compose.hardened.yml build --no-cache" "hardened build command"
expect_text "${readme}" "docker compose -f docker-compose.yml -f docker-compose.hardened.yml up -d" "hardened run command"
grep -Eq -- 'packaging/docker/Dockerfile([^A-Za-z0-9._/-]|$)' "${readme}" || fail "the guide never names the base image packaging/docker/Dockerfile"
grep -Eq -- 'packaging/docker/Dockerfile\.non_root([^A-Za-z0-9._/-]|$)' "${readme}" || fail "the guide never names the non-root image packaging/docker/Dockerfile.non_root"
for mount in /app/cache /app/migrations /var/lib/litellm/ui /var/lib/litellm/assets; do
  expect_text "${readme}" "${mount}" "hardened mount ${mount}"
done
refute_text "${readme}" "Master key is not initialized" "LiteLLM's master key message"
refute_text "${readme}" "build_admin_ui" "a script the image does not carry"
expect_text "${readme}" "betterlite refused to start" "master key refusal message"

compose_commands="$(grep -oE 'docker compose( -f [A-Za-z0-9._/-]+)+' "${readme}")" || fail "README names no docker compose -f command"
compose_files_text="$(awk '{
  for (field = 1; field <= NF; field++) {
    if ($field == "-f") {
      target = field + 1
      print $target
    }
  }
}' <<< "${compose_commands}")"
[[ -n ${compose_files_text} ]] || fail "README names no docker compose -f command"
compose_files=()
while IFS= read -r compose_file; do
  compose_files+=("${compose_file}")
done <<< "${compose_files_text}"
for compose_file in "${compose_files[@]}"; do
  [[ -f "${here}/${compose_file}" ]] || fail "README names docker compose file ${compose_file}, which is not in ${here}"
done
for compose_file in docker-compose.yml docker-compose.quickstart.yml docker-compose.hardened.yml; do
  [[ -f "${here}/${compose_file}" ]] || fail "missing compose file ${here}/${compose_file}"
  printf '%s\n' "${compose_files[@]}" | grep -Fxq -- "${compose_file}" || fail "README never runs docker compose -f ${compose_file}"
done

referenced_paths="$(grep -oE 'packaging/docker/[A-Za-z0-9._/-]+' "${readme}")" || fail "README names no path in packaging/docker"
while IFS= read -r referenced; do
  [[ -e "${root}/${referenced}" ]] || fail "README names ${referenced}, which does not exist"
done <<< "${referenced_paths}"

expect_line "${structure}" "schemaVersion: 2.0.0" "structure schema version"
expect_line "${structure}" "metadataTest:" "structure metadata block"
expect_line "${structure}" "fileExistenceTests:" "structure file checks block"

final_user="$(awk '/^USER[[:space:]]/ { value = $2 } END { print value }' "${dockerfile}")"
[[ ${final_user} =~ ^[0-9]+$ ]] || fail "the last USER line of ${dockerfile} is [${final_user}], not a numeric uid"
expect_line "${structure}" "  user: \"${final_user}\"" "structure user"

entrypoint="$(awk '/^ENTRYPOINT[[:space:]]/ { value = $0 } END { sub(/^ENTRYPOINT[[:space:]]+/, "", value); print value }' "${dockerfile}")"
[[ -n ${entrypoint} ]] || fail "${dockerfile} has no ENTRYPOINT line"
expect_line "${structure}" "  entrypoint: ${entrypoint}" "structure entrypoint"

workdir="$(awk '/^WORKDIR[[:space:]]/ { value = $2 } END { print value }' "${dockerfile}")"
expect_line "${structure}" "  workdir: \"${workdir}\"" "structure workdir"

structure_paths_text="$(sed -n 's/^ *path: "\(.*\)"$/\1/p' "${structure}")" || fail "cannot read the paths of ${structure}"
[[ -n ${structure_paths_text} ]] || fail "${structure} lists no fileExistenceTests paths"
structure_paths=()
while IFS= read -r path; do
  structure_paths+=("${path}")
done <<< "${structure_paths_text}"
for path in "${structure_paths[@]}"; do
  [[ ${path} == /* ]] || fail "${structure} path [${path}] is not absolute"
  grep -Eq -- "${path}([^A-Za-z0-9._/-]|$)" "${dockerfile}" || fail "${dockerfile} never creates or copies ${path} as a whole path"
done
for path in /usr/local/bin/betterlite /usr/local/bin/betterlite-db-admin /var/lib/litellm/ui /var/lib/litellm/assets; do
  printf '%s\n' "${structure_paths[@]}" | grep -Fxq -- "${path}" || fail "${structure} does not check ${path}"
done

folder_group="$(awk '/chgrp -R / {
  for (field = 1; field <= NF; field++) {
    if ($field == "-R") {
      target = field + 1
      print $target
      exit
    }
  }
}' "${dockerfile}")"
[[ ${folder_group} =~ ^[0-9]+$ ]] || fail "the chgrp -R line of ${dockerfile} names group [${folder_group}], not a numeric gid"
owners_text="$(awk '
  function flush() {
    if (entry_path != "") {
      print entry_path, (entry_uid == "" ? "-" : entry_uid), (entry_gid == "" ? "-" : entry_gid)
    }
    entry_path = ""
    entry_uid = ""
    entry_gid = ""
  }
  /^  - name:[[:space:]]/ { flush() }
  /^    path:[[:space:]]/ {
    entry_path = $2
    gsub(/"/, "", entry_path)
  }
  /^    uid:[[:space:]]/ { entry_uid = $2 }
  /^    gid:[[:space:]]/ { entry_gid = $2 }
  END { flush() }
' "${structure}")" || fail "cannot read the fileExistenceTests entries of ${structure}"
[[ -n ${owners_text} ]] || fail "${structure} lists no fileExistenceTests entries"
for folder in /var/lib/litellm/ui /var/lib/litellm/assets; do
  folder_owner="$(awk -v folder="${folder}" '$1 == folder { print $2, $3 }' <<< "${owners_text}")"
  [[ -n ${folder_owner} ]] || fail "${structure} has no fileExistenceTests entry for ${folder}"
  [[ ${folder_owner} == "${final_user} ${folder_group}" ]] || fail "${structure} gives ${folder} owner [${folder_owner}], expected [${final_user} ${folder_group}]"
done

refute_text "${structure}" "prisma" "the structure test checks a Python stack"
refute_text "${structure}" "python" "the structure test checks a Python stack"

echo ok
