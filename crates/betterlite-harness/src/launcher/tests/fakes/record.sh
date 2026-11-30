#!/usr/bin/env bash
set -euo pipefail

FAKE_RECORD_DIR="${FAKE_RECORD_DIR:?FAKE_RECORD_DIR must be set}"
url="${1}"
token="${2}"
status="${3}"
prompt="${4}"
shift 4

argv=$(jq -nc --args '$ARGS.positional' -- "$@")
environment=$(env)
record=$(mktemp "${FAKE_RECORD_DIR}/record.XXXXXXXX")
jq -n \
  --argjson argv "${argv}" \
  --arg url "${url}" \
  --arg token "${token}" \
  --arg status "${status}" \
  --arg prompt "${prompt}" \
  --arg env "${environment}" \
  '{argv: $argv, url: $url, token: $token, status: $status, prompt: $prompt, env: $env}' \
  > "${record}"
