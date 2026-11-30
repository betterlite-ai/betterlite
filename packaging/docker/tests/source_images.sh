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

expect_final_stage_last_line() {
  local file=$1 keyword=$2 expected=$3 problem=$4
  local -a lines=()
  mapfile -t lines < "${file}"
  local index start=0
  for index in "${!lines[@]}"; do
    if [[ ${lines[index]} == "FROM "* ]]; then
      start=$((index + 1))
    fi
  done
  local line last=
  for line in "${lines[@]:start}"; do
    if [[ ${line} == "${keyword}"* ]]; then
      last=${line}
    fi
  done
  [[ ${last} == "${expected}" ]] || fail "${problem}: the last ${keyword} line in the final stage of ${file} is [${last}], expected [${expected}]"
}

[[ -f "${root}" ]] || fail "missing file ${root}"
[[ -f "${database}" ]] || fail "missing file ${database}"

for file in "${root}" "${database}"; do
  expect_line "${file}" "ARG LITELLM_BUILD_IMAGE=cgr.dev/chainguard/wolfi-base@sha256:1d95114038f76513a9ace6fca107d5582b08c65981f81f61cb56bf7fd2ef216d" "build image pin"
  expect_line "${file}" "ARG LITELLM_RUNTIME_IMAGE=cgr.dev/chainguard/wolfi-base@sha256:1d95114038f76513a9ace6fca107d5582b08c65981f81f61cb56bf7fd2ef216d" "runtime image pin"
  expect_text "${file}" "ARG PGBOUNCER_VERSION=1.26.0" "pgbouncer version"
  expect_text "${file}" "ARG PGBOUNCER_SHA256=afd25dd61ee6775d37b40629b87ce08736b3e6955f3057bb212e410fbf21c71d" "pgbouncer checksum"
  expect_line "${file}" "FROM rust:1.98.0-bookworm AS builder" "builder stage"
  expect_text "${file}" "cargo build --release --locked -p betterlite -p betterlite-db-admin" "rust build command"
  expect_line "${file}" "COPY packaging/docker/prod_entrypoint.sh packaging/docker/entrypoint.sh packaging/docker/component_entrypoint.sh /app/docker/" "entrypoint script copy"
  expect_line "${file}" "RUN sed -i 's/\\r\$//' /app/docker/*.sh && chmod +x /app/docker/*.sh" "entrypoint script setup"
  expect_text "${file}" "curl -fsSL -o pgbouncer.tar.gz \"https://www.pgbouncer.org/downloads/files/\${PGBOUNCER_VERSION}/pgbouncer-\${PGBOUNCER_VERSION}.tar.gz\"" "pgbouncer download"
  expect_text "${file}" "echo \"\${PGBOUNCER_SHA256}  pgbouncer.tar.gz\" | sha256sum -c -" "pgbouncer checksum verification"
  expect_text "${file}" './configure --prefix=/usr/local --with-openssl=/usr' "pgbouncer configure"
  expect_text "${file}" "make -j\"\$(nproc)\" pgbouncer" "pgbouncer build"
  expect_last_line "${file}" "FROM" "FROM \$LITELLM_RUNTIME_IMAGE AS runtime" "runtime stage"
  expect_final_stage_last_line "${file}" "USER" "USER root" "runtime user"
  expect_final_stage_last_line "${file}" "WORKDIR" "WORKDIR /app" "runtime workdir"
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
  refute_text "${file}" "enterprise" "enterprise copy"
  refute_text "${file}" "libsndfile" "audio library"
  refute_text "${file}" "python" "python runtime"
  refute_text "${file}" "prisma" "prisma client"
  refute_pattern "${file}" '\.(ico|svg|png)' "logo file"
done

expect_line "${root}" 'RUN echo "https://packages.wolfi.dev/os" >> /etc/apk/repositories' "public Wolfi repository"
refute_text "${database}" "packages.wolfi.dev" "public Wolfi repository"

echo "ok"
