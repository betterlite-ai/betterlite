#!/usr/bin/env bash
# Prints the logs of a gate run's failed jobs as job, step and line, tab-separated, like `gh run view --log-failed`. gh refuses a run in progress, and pr-watch reports a failed lint or task part while the mutants still run, so then each failed job's log comes from the jobs API. Usage: bash failed-log.sh <run id>, with GH_TOKEN set inside a checkout or GH_REPO set
run_id=$1
status=$(gh api "repos/{owner}/{repo}/actions/runs/${run_id}" -q .status 2> /dev/null)
# gh prints nothing for the whole run when one failed job lost its runner and left no log, so then the other jobs come from the jobs API too (B028 run 49260680827, 12-14)
if [[ "${status}" = completed ]] && gh run view "${run_id}" --log-failed 2> /dev/null; then
  exit 0
fi
jobs=$(gh api "repos/{owner}/{repo}/actions/runs/${run_id}/jobs?per_page=100" -q '.jobs[] | select(.conclusion == "failure") | [.id, .name] | @tsv' 2> /dev/null)
while IFS=$'\t' read -r job name; do
  [[ -n "${job}" ]] || continue
  log=$(gh api --allow-escape-sequences "repos/{owner}/{repo}/actions/jobs/${job}/logs" 2> /dev/null)
  awk -v job="${name}" '{print job "\tUNKNOWN STEP\t" $0}' <<< "${log}"
done <<< "${jobs}"
