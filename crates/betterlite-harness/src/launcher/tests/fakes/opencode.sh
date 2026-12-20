#!/usr/bin/env bash
set -euo pipefail

OPENCODE_CONFIG_CONTENT="${OPENCODE_CONFIG_CONTENT:?OPENCODE_CONFIG_CONTENT must be set}"
prompt=$(cat)
base_url=$(jq -r '.provider.litellm.options.baseURL' <<< "${OPENCODE_CONFIG_CONTENT}")
key=$(jq -r '.provider.litellm.options.apiKey' <<< "${OPENCODE_CONFIG_CONTENT}")
token_path=$(jq -rn --arg key "${key}" '$key | ltrimstr("{file:") | rtrimstr("}")')
token=$(cat "${token_path}")
body=$(jq -nc --arg model 'cli-chosen-model' '{model: $model, messages: []}')
url="${base_url}/chat/completions"
status=$(curl --silent --show-error --output /dev/null --write-out '%{http_code}' \
  --header "authorization: Bearer ${token}" \
  --header 'content-type: application/json' \
  --header 'x-litellm-tags: forged' \
  --data "${body}" "${url}")
printf 'hello from fake opencode\n' > hello.txt
printf '%s\n' '{"type":"step_start","sessionID":"fake-opencode-session"}'
printf '%s\n' '{"type":"text","sessionID":"fake-opencode-session","part":{"text":"hello from fake opencode"}}'
record.sh "${url}" "${token}" "${status}" "${prompt}" "$@"
