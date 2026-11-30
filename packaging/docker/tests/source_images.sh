#!/bin/bash
set -u

base=.
[[ ${BASH_SOURCE[0]} == */* ]] && base=${BASH_SOURCE[0]%/*}
here="$(cd -- "${base}/.." && pwd)"
root="${here}/Dockerfile"
database="${here}/Dockerfile.database"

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

expect_last_line() {
  local file=$1 keyword=$2 expected=$3 problem=$4
  local -a lines=()
  mapfile -t lines < "${file}"
  local line last=
  for line in "${lines[@]}"; do
    if [[ ${line} == "${keyword}"* ]]; then
      last=${line}
    fi
  done
  [[ ${last} == "${expected}" ]] || fail "${problem}: the last ${keyword} line in ${file} is [${last}], expected [${expected}]"
}

[[ -f "${root}" ]] || fail "missing file ${root}"
[[ -f "${database}" ]] || fail "missing file ${database}"

for file in "${root}" "${database}"; do
  expect_line "${file}" "FROM rust:1.98.0-bookworm AS builder" "builder stage"
  expect_text "${file}" "cargo build --release --locked -p betterlite -p betterlite-db-admin" "rust build command"
  expect_last_line "${file}" "FROM" "FROM \$LITELLM_RUNTIME_IMAGE AS runtime" "runtime stage"
  expect_line "${file}" "COPY --from=builder /usr/local/bin/betterlite /usr/local/bin/betterlite" "betterlite binary copy"
  expect_line "${file}" "COPY --from=builder /usr/local/bin/betterlite-db-admin /usr/local/bin/betterlite-db-admin" "betterlite-db-admin binary copy"
  expect_line "${file}" "COPY --from=builder /app/docker /app/docker" "docker scripts copy"
  expect_line "${file}" "COPY --from=dashboard ui /usr/local/bin/ui" "dashboard bundle copy"
  expect_line "${file}" "RUN apk add --no-cache bash openssl tzdata libevent" "runtime packages"
  expect_line "${file}" "COPY --from=pgbouncer-builder /usr/local/bin/pgbouncer /usr/local/bin/pgbouncer" "pgbouncer binary copy"
  expect_line "${file}" "EXPOSE 4000/tcp" "exposed port"
  expect_line "${file}" 'ENTRYPOINT ["/app/docker/prod_entrypoint.sh"]' "entrypoint"
  expect_line "${file}" 'CMD ["--port", "4000"]' "command"
  refute_pattern "${file}" '^FROM.*node' "node image in a FROM line"
  refute_text "${file}" "nodejs" "node package"
  refute_text "${file}" "npm" "npm command"
  refute_text "${file}" "npx" "npx command"
  refute_pattern "${file}" '\.(ico|svg|png)' "logo file"
done

expect_line "${root}" 'RUN echo "https://packages.wolfi.dev/os" >> /etc/apk/repositories' "public Wolfi repository"
refute_text "${database}" "packages.wolfi.dev" "public Wolfi repository"

echo "ok"
