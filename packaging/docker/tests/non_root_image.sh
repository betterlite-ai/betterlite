#!/bin/bash
set -u

base=.
[[ ${BASH_SOURCE[0]} == */* ]] && base=${BASH_SOURCE[0]%/*}
here="$(cd -- "${base}/.." && pwd)"
dockerfile="${here}/Dockerfile.non_root"
overlay="${here}/docker-compose.hardened.yml"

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

[[ -f ${dockerfile} ]] || fail "missing file ${dockerfile}"
[[ -f ${overlay} ]] || fail "missing file ${overlay}"

wolfi="cgr.dev/chainguard/wolfi-base@sha256:1d95114038f76513a9ace6fca107d5582b08c65981f81f61cb56bf7fd2ef216d"

expect_line "${dockerfile}" "ARG LITELLM_BUILD_IMAGE=${wolfi}" "build image pin"
expect_line "${dockerfile}" "ARG LITELLM_RUNTIME_IMAGE=${wolfi}" "runtime image pin"
expect_text "${dockerfile}" "ARG PGBOUNCER_VERSION=1.26.0" "pgbouncer version pin"
expect_text "${dockerfile}" "ARG PGBOUNCER_SHA256=afd25dd61ee6775d37b40629b87ce08736b3e6955f3057bb212e410fbf21c71d" "pgbouncer checksum pin"

stage_count="$(grep -c '^FROM ' "${dockerfile}")"
[[ ${stage_count} -eq 3 ]] || fail "stage count: ${dockerfile} has ${stage_count} FROM lines, expected 3"
first_stage="$(awk '/^FROM / { print; exit }' "${dockerfile}")"
second_stage="$(awk '/^FROM / { seen++; if (seen == 2) { print; exit } }' "${dockerfile}")"
third_stage="$(awk '/^FROM / { seen++; if (seen == 3) { print; exit } }' "${dockerfile}")"
[[ ${first_stage} == *" AS pgbouncer-builder" ]] || fail "stage order: the first FROM line is [${first_stage}], expected the pgbouncer builder"
[[ ${second_stage} == *" AS builder" ]] || fail "stage order: the second FROM line is [${second_stage}], expected the rust builder"
[[ ${third_stage} == *" AS runtime" ]] || fail "stage order: the third FROM line is [${third_stage}], expected the runtime"
expect_text "${dockerfile}" "FROM \$LITELLM_BUILD_IMAGE AS pgbouncer-builder" "pgbouncer builder stage"
expect_text "${dockerfile}" "curl -fsSL -o pgbouncer.tar.gz \"https://www.pgbouncer.org/downloads/files/\${PGBOUNCER_VERSION}/pgbouncer-\${PGBOUNCER_VERSION}.tar.gz\"" "pgbouncer download"
expect_text "${dockerfile}" "echo \"\${PGBOUNCER_SHA256}  pgbouncer.tar.gz\" | sha256sum -c -" "pgbouncer checksum verification"
expect_text "${dockerfile}" "./configure --prefix=/usr/local --with-openssl=/usr" "pgbouncer configure"
expect_text "${dockerfile}" "make -j\"\$(nproc)\" pgbouncer" "pgbouncer build"
expect_text "${dockerfile}" "install -m 0755 pgbouncer /usr/local/bin/pgbouncer" "pgbouncer install"

expect_line "${dockerfile}" "FROM rust:1.98.0-bookworm AS builder" "builder stage"
expect_line "${dockerfile}" "COPY Cargo.toml Cargo.lock rust-toolchain.toml ./" "builder manifest copy"
expect_line "${dockerfile}" "COPY .cargo/config.toml ./.cargo/config.toml" "builder cargo config copy"
expect_line "${dockerfile}" "COPY crates ./crates" "builder crate copy"
expect_line "${dockerfile}" "COPY tools ./tools" "builder tool copy"
expect_text "${dockerfile}" "cargo build --release --locked -p betterlite -p betterlite-db-admin" "rust build command"
expect_line "${dockerfile}" "COPY packaging/docker/prod_entrypoint.sh packaging/docker/entrypoint.sh packaging/docker/component_entrypoint.sh /app/docker/" "entrypoint copy"
expect_line "${dockerfile}" "RUN sed -i 's/\\r\$//' /app/docker/*.sh && chmod +x /app/docker/*.sh" "entrypoint setup"
expect_text "${dockerfile}" "mkdir -p /var/lib/litellm/assets" "assets folder creation"

expect_last_line "${dockerfile}" "FROM" "FROM \$LITELLM_RUNTIME_IMAGE AS runtime" "runtime stage"

expect_text "${dockerfile}" "apk upgrade --no-cache && break || sleep 5;" "runtime upgrade"
expect_text "${dockerfile}" "apk add --no-cache bash openssl tzdata libevent && break || sleep 5;" "runtime packages"
retry_loops="$(grep -Fc -- "for i in 1 2 3; do" "${dockerfile}")"
[[ ${retry_loops} -eq 2 ]] || fail "runtime retry loop: ${dockerfile} has ${retry_loops} retry loops, expected 2"
expect_text "${dockerfile}" "COPY --from=pgbouncer-builder /usr/local/bin/pgbouncer /usr/local/bin/pgbouncer" "pgbouncer binary copy"
expect_line "${dockerfile}" "COPY --from=builder /app/target/release/betterlite /usr/local/bin/betterlite" "betterlite binary copy"
expect_line "${dockerfile}" "COPY --from=builder /app/target/release/betterlite-db-admin /usr/local/bin/betterlite-db-admin" "db-admin binary copy"
expect_line "${dockerfile}" "COPY --from=builder /app/docker /app/docker" "entrypoint scripts copy"
expect_line "${dockerfile}" "COPY --from=builder /var/lib/litellm/assets /var/lib/litellm/assets" "assets folder copy"
expect_line "${dockerfile}" "COPY --from=dashboard ui /var/lib/litellm/ui" "dashboard ui copy"
expect_text "${dockerfile}" "HOME=/app" "home directory"
expect_text "${dockerfile}" "LITELLM_NON_ROOT=true" "non-root flag"
refute_text "${dockerfile}" "XDG_CACHE_HOME" "runtime cache override"

expect_text "${dockerfile}" "mkdir -p /nonexistent /app/.cache /var/lib/litellm/ui /var/lib/litellm/assets" "writable folder creation"
expect_text "${dockerfile}" "chown -R nobody:nogroup /app /nonexistent /var/lib/litellm/ui /var/lib/litellm/assets" "writable folder ownership"
expect_text "${dockerfile}" "chgrp -R 0 /app/.cache /var/lib/litellm/ui /var/lib/litellm/assets" "group zero ownership"
expect_text "${dockerfile}" "chmod -R g=u /app/.cache /var/lib/litellm/ui /var/lib/litellm/assets" "group copies owner permissions"
expect_text "${dockerfile}" "chmod -R g+w /app/.cache /var/lib/litellm/ui /var/lib/litellm/assets" "group write access"
expect_text "${dockerfile}" "chmod -R g+rX /app/.cache /var/lib/litellm/ui /var/lib/litellm/assets" "group read and traverse access"
expect_text "${dockerfile}" "chmod -R a+rX /usr/local/bin /app/docker" "readable binaries and scripts"

final_user="$(awk '/^USER[[:space:]]/ { value = $2 } END { print value }' "${dockerfile}")"
[[ ${final_user} =~ ^[0-9]+$ ]] || fail "final USER is [${final_user}], not a numeric uid"
[[ ${final_user} -ne 0 ]] || fail "final USER is [${final_user}], the root uid"
expect_last_line "${dockerfile}" "USER" "USER 65534" "final user"

expect_line "${dockerfile}" "EXPOSE 4000/tcp" "exposed port"
expect_line "${dockerfile}" 'ENTRYPOINT ["/app/docker/prod_entrypoint.sh"]' "entrypoint"
expect_line "${dockerfile}" 'CMD ["--port", "4000"]' "command"

refute_text "${dockerfile}" "python" "python runtime"
refute_text "${dockerfile}" "prisma" "prisma client"
refute_text "${dockerfile}" "uv sync" "uv sync"
refute_text "${dockerfile}" "venv" "venv"
refute_text "${dockerfile}" "enterprise" "enterprise copy"
refute_text "${dockerfile}" "nodejs" "node package"
refute_text "${dockerfile}" "npm" "npm package"
refute_pattern "${dockerfile}" '^FROM.*node' "node image in a FROM line"
refute_pattern "${dockerfile}" 'apk add.*(nodejs|npm)' "node or npm package"
refute_pattern "${dockerfile}" '\.(ico|svg|png)' "logo file"

expect_text "${overlay}" "context: ../.." "overlay build context"
expect_text "${overlay}" "dockerfile: packaging/docker/Dockerfile.non_root" "overlay dockerfile"
expect_text "${overlay}" "target: runtime" "overlay build target"
expect_text "${overlay}" "./proxy_server_config.yaml:/app/config.yaml:ro" "config mount"
refute_text "${overlay}" "additional_contexts" "dashboard context repeated in the overlay"

expect_text "${overlay}" "user: \"101:101\"" "overlay user"
expect_text "${overlay}" "\"2345\"" "supplementary group"
expect_text "${overlay}" "read_only: true" "read-only root"
expect_text "${overlay}" "- ALL" "dropped capabilities"
expect_text "${overlay}" "no-new-privileges:true" "no new privileges"
expect_text "${overlay}" "/app/cache:rw,noexec,nosuid,nodev,size=128m,uid=101,gid=101,mode=1777" "cache tmpfs"
expect_text "${overlay}" "/app/migrations:rw,noexec,nosuid,nodev,size=64m,uid=101,gid=101,mode=1777" "migration tmpfs"

expect_text "${overlay}" "depends_on:" "proxy dependencies"
expect_text "${overlay}" "- squid" "proxy waits on squid"
refute_text "${overlay}" "- db" "proxy waits on the database"

expect_text "${overlay}" "LITELLM_NON_ROOT: \"true\"" "overlay non-root flag"
expect_text "${overlay}" "XDG_CACHE_HOME: \"/app/cache\"" "overlay cache folder"
expect_text "${overlay}" "HTTP_PROXY: \"http://squid:3128\"" "http proxy"
expect_text "${overlay}" "HTTPS_PROXY: \"http://squid:3128\"" "https proxy"
expect_text "${overlay}" "NO_PROXY: \"localhost,127.0.0.1,db\"" "no proxy"
expect_text "${overlay}" "PRISMA_BINARY_CACHE_DIR: \"/app/cache/prisma-python/binaries\"" "ignored prisma cache setting"
expect_text "${overlay}" "LITELLM_MIGRATION_DIR: \"/app/migrations\"" "migration folder"
expect_text "${overlay}" "command: [\"--port\", \"4000\", \"--config\", \"/app/config.yaml\"]" "proxy command"

expect_text "${overlay}" "image: sameersbn/squid:3.5.27-2" "squid image"
expect_text "${overlay}" "restart: unless-stopped" "squid restart policy"
expect_text "${overlay}" '"3128:3128"' "squid port"
expect_text "${overlay}" "/var/spool/squid:rw,noexec,nosuid,nodev,size=64m" "squid spool tmpfs"
expect_text "${overlay}" "/var/log/squid:rw,noexec,nosuid,nodev,size=16m" "squid log tmpfs"

echo ok
