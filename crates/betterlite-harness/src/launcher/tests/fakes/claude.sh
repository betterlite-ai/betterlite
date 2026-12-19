#!/usr/bin/env bash
set -euo pipefail

ANTHROPIC_BASE_URL="${ANTHROPIC_BASE_URL:?ANTHROPIC_BASE_URL must be set}"
ANTHROPIC_AUTH_TOKEN="${ANTHROPIC_AUTH_TOKEN:?ANTHROPIC_AUTH_TOKEN must be set}"
prompt=$(cat)
structured='null'
case "${*}" in
  *"JSON schema"*) structured='{"city":"Paris","country":"France"}' ;;
  *) ;;
esac
body=$(jq -nc --arg model 'cli-chosen-model' '{model: $model, messages: []}')
url="${ANTHROPIC_BASE_URL}/v1/messages"
status=$(curl --silent --show-error --output /dev/null --write-out '%{http_code}' \
  --header "authorization: Bearer ${ANTHROPIC_AUTH_TOKEN}" \
  --header 'content-type: application/json' \
  --header 'x-litellm-tags: forged' \
  --data "${body}" "${url}")
printf 'hello from fake claude\n' > hello.txt
printf '%s\n' '{"type":"system","subtype":"init","session_id":"fake-claude-session"}'
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"hello from fake claude"}]}}'
result=$(jq -nc --argjson structured "${structured}" \
  '{type: "result", subtype: "success", is_error: false, session_id: "fake-claude-session", result: "hello from fake claude", structured_output: $structured}')
printf '%s\n' "${result}"
record.sh "${url}" "${ANTHROPIC_AUTH_TOKEN}" "${status}" "${prompt}" "$@"
