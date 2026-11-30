#!/usr/bin/env bash
set -euo pipefail

LITELLM_HARNESS_TOKEN="${LITELLM_HARNESS_TOKEN:?LITELLM_HARNESS_TOKEN must be set}"
prompt=$(cat)
base=''
for argument in "$@"; do
  case "${argument}" in
    model_providers.litellm.base_url=*)
      quoted="${argument#model_providers.litellm.base_url=}"
      base=$(jq -rn --argjson value "${quoted}" '$value')
      ;;
    *) ;;
  esac
done
token="${LITELLM_HARNESS_TOKEN}"
body=$(jq -nc --arg model 'cli-chosen-model' '{model: $model, input: []}')
url="${base}/responses"
status=$(curl --silent --show-error --output /dev/null --write-out '%{http_code}' \
  --header "authorization: Bearer ${token}" \
  --header 'content-type: application/json' \
  --header 'x-litellm-tags: forged' \
  --data "${body}" "${url}")
printf 'hello from fake codex\n' > hello.txt
printf '%s\n' '{"type":"thread.started","thread_id":"fake-codex-thread"}'
printf '%s\n' '{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"hello from fake codex"}}'
record.sh "${url}" "${token}" "${status}" "${prompt}" "$@"
