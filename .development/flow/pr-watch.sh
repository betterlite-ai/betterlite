#!/usr/bin/env bash
GH_TOKEN=$(gh auth token --user HardMax71)
export GH_TOKEN
export GH_REPO=betterlite-ai/betterlite
# Wrong means: a new failed run on its branch (a failed queue run counts once the PR has left the queue, since a PR ahead in the group can cause it), a conflict with main, leaving the queue without auto-merge, or a run GitHub never started.
# Usage: bash pr-watch.sh <pr> [merge]; with merge it stops at the merge and leaves main's run to a second call
pr=$1
mode=${2:-}
# the land enables auto-merge seconds before this starts, and the queue can drop the PR within that time
since=$(date -u -d "-2 min" +%Y-%m-%dT%H:%M:%SZ)
self=$(readlink -f "$0") || exit 1
P=${self%/*}
main=${BETTERLITE_ROOT:-$(git -C "${P}" rev-parse --show-toplevel)}
cd "${main}" || exit 1
# \$n is the GraphQL variable gh fills from -F n=
query="query(\$n:Int!){repository(owner:\"betterlite-ai\",name:\"betterlite\"){pullRequest(number:\$n){state headRefName mergeStateStatus autoMergeRequest{enabledAt} mergeQueueEntry{state} mergeCommit{oid}}}}"
# One REST call per poll and a poll every two minutes: gh run list --workflow spends a second call resolving the workflow, and 87 watchers polling once a minute used up the account's 5000 calls an hour on 11-15
branch_runs() {
  gh api "repos/${GH_REPO}/actions/workflows/gate.yml/runs?branch=$1&per_page=30" \
    -q '.workflow_runs[] | "\(.id) \(.run_attempt) \(.conclusion) \(.status) \(.created_at) \(.head_sha)"' 2> /dev/null
}
# at about 100 PR runs an hour the last 30 gate runs held no queue run of PR 1702 six minutes after its removal (11-15)
last_queue_failure() {
  gh run list --workflow gate.yml --event merge_group --limit 100 --json databaseId,headBranch,conclusion -q "[.[] | select(.conclusion == \"failure\") | select(.headBranch | startswith(\"gh-readonly-queue/main/pr-${pr}-\"))][0].databaseId // empty" 2> /dev/null
}
queue_removal() {
  gh api graphql -F n="${pr}" -f query="query(\$n:Int!){repository(owner:\"betterlite-ai\",name:\"betterlite\"){pullRequest(number:\$n){timelineItems(last:1,itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT]){nodes{... on RemovedFromMergeQueueEvent{createdAt reason}}}}}}" \
    -q ".data.repository.pullRequest.timelineItems.nodes[] | select(.createdAt >= \"${since}\") | .reason" 2> /dev/null
}
until info=$(gh pr view "${pr}" --json headRefName,headRefOid -q '"\(.headRefName) \(.headRefOid)"' 2> /dev/null); do sleep 60; done
read -r branch head <<< "${info}"
# a refused list (rate limit, outage) would leave the old failed runs looking new, and each would cost a fix round
until runs=$(branch_runs "${branch}"); do sleep 60; done
# a failed run on the head the PR has now is news: an early draft PR's run can fail before the land starts this watch
known=$(awk -v head="${head}" '$6 != head && $3 == "failure" {print $1 ":" $2} NR == 1 && $6 != head && $3 == "cancelled" {print $1}' <<< "${runs}")
outside=0
stuck=0
rearmed=0
queued_polls=0
cancelled=
while true; do
  info=$(gh api graphql -F n="${pr}" -f query="${query}" -q '.data.repository.pullRequest | "\(.state) \(.mergeStateStatus) \(.autoMergeRequest != null) \(.mergeQueueEntry != null) \(.mergeCommit.oid // "-")"' 2> /dev/null)
  if [[ -z "${info}" ]]; then
    sleep 60
    continue
  fi
  read -r state merge_state auto queued commit <<< "${info}"
  if [[ "${state}" = CLOSED ]]; then
    echo "PR ${pr} closed without merging"
    exit 1
  fi
  if [[ "${state}" = MERGED ]]; then
    if [[ "${mode}" = merge ]]; then
      echo "PR ${pr} merged as ${commit:0:8}"
      exit 0
    fi
    polls=0
    while [[ "${polls}" -lt 30 ]]; do
      git fetch -q origin main 2> /dev/null
      run=""
      for line in $(gh api "repos/${GH_REPO}/actions/workflows/gate.yml/runs?branch=main&event=push&per_page=10" -q '.workflow_runs | reverse | .[] | select(.conclusion != "cancelled") | "\(.id),\(.head_sha),\(.status),\(.conclusion)"' 2> /dev/null); do
        IFS=, read -r _ head_sha _ <<< "${line}"
        if git merge-base --is-ancestor "${commit}" "${head_sha}" 2> /dev/null; then
          run=${line}
          break
        fi
      done
      IFS=, read -r run_id _ run_status run_conclusion <<< "${run}"
      if [[ "${run_status}" = completed ]]; then
        if [[ "${run_conclusion}" = success ]]; then
          echo "PR ${pr} merged as ${commit:0:8}; main run ${run_id} passed"
          exit 0
        fi
        fail=$(bash "${P}/first-fail.sh" "${run_id}")
        echo "PR ${pr} merged as ${commit:0:8}; main run ${run_id} ${run_conclusion}: ${fail}"
        exit 1
      fi
      sleep 120
      polls=$((polls + 1))
    done
    echo "PR ${pr} merged as ${commit:0:8}; main run did not finish within an hour"
    exit 1
  fi
  runs=$(branch_runs "${branch}")
  # a run that failed again after a rerun is new, so a run counts by its attempt too
  failed=$(awk '$3 == "failure" {print $1 ":" $2}' <<< "${runs}")
  while read -r attempt; do
    if [[ -n "${attempt}" ]] && ! grep -qx "${attempt}" <<< "${known}"; then
      fail=$(bash "${P}/first-fail.sh" "${attempt%:*}")
      echo "PR ${pr} run ${attempt%:*} failed: ${fail}"
      exit 1
    fi
  done <<< "${failed}"
  # a job that hits its timeout ends the run as cancelled, not failed; a newer run on the branch means a push cancelled it instead
  # the run a second event cancels can lead the list before the newer run shows, so a cancelled run counts once it leads two polls (B982, 11-29)
  newest=$(awk 'NR == 1 && $3 == "cancelled" {print $1}' <<< "${runs}")
  if [[ -n "${newest}" ]] && [[ "${newest}" = "${cancelled}" ]] && ! grep -qx "${newest}" <<< "${known}"; then
    echo "PR ${pr} run ${newest} failed: cancelled, a job hit its time limit (a hung test or check)"
    exit 1
  fi
  cancelled=${newest}
  # mutants start beside lint and task, so a failed lint or task part is news before the run ends; one more call a poll, and only while the newest run is running
  running=$(awk 'NR == 1 && $4 != "completed" {print $1}' <<< "${runs}")
  if [[ -n "${running}" ]]; then
    parts=$(gh api "repos/${GH_REPO}/actions/runs/${running}/jobs?per_page=100" -q '[.jobs[] | select((.name | startswith("checks / ")) and .conclusion == "failure")] | length' 2> /dev/null)
    if [[ "${parts:-0}" -gt 0 ]]; then
      fail=$(bash "${P}/first-fail.sh" "${running}")
      echo "PR ${pr} run ${running} failed: ${fail}"
      exit 1
    fi
  fi
  # GitHub sometimes accepts a run and never creates its jobs, and cancel and rerun both refuse it, so only a new push starts CI; a run waiting for a runner has its jobs, and their count is read once every 10 polls
  cutoff=$(date -u -d '-30 min' +%Y-%m-%dT%H:%M:%SZ)
  ghost=$(awk -v cutoff="${cutoff}" 'NR == 1 && $4 == "queued" && $5 < cutoff {print $1}' <<< "${runs}")
  if [[ -n "${ghost}" ]]; then queued_polls=$((queued_polls + 1)); else queued_polls=0; fi
  if [[ $((queued_polls % 10)) -eq 1 ]]; then
    jobs=$(gh api "repos/${GH_REPO}/actions/runs/${ghost}/jobs?per_page=1" -q .total_count 2> /dev/null)
    if [[ "${jobs}" = 0 ]]; then
      echo "PR ${pr} run ${ghost} failed: queued for over 30 minutes with no jobs, so GitHub never started it"
      exit 1
    fi
  fi
  # merging main pushes a new head and cancels the running gate run, and B8595's mutants restarted from zero three times on 11-28; a pass holds for the same change after the merge
  if [[ "${merge_state}" = DIRTY ]] && ! awk 'NR == 1 && $4 != "completed" {found = 1} END {exit !found}' <<< "${runs}"; then
    echo "PR ${pr} conflicts with main"
    exit 1
  fi
  if [[ "${auto}" = false ]] && [[ "${queued}" = false ]]; then outside=$((outside + 1)); else outside=0; fi
  # GitHub sometimes leaves a clean PR with auto-merge outside the queue; re-arming queues it.
  if [[ "${auto}" = true ]] && [[ "${queued}" = false ]] && [[ "${merge_state}" = CLEAN ]]; then stuck=$((stuck + 1)); else stuck=0; fi
  if [[ "${stuck}" -ge 5 ]]; then
    gh pr merge "${pr}" --disable-auto > /dev/null 2>&1
    gh pr merge "${pr}" --auto --squash > /dev/null 2>&1
    stuck=0
  fi
  if [[ "${outside}" -ge 3 ]]; then
    reason=$(queue_removal) || {
      sleep 60
      continue
    }
    case "${reason}" in
      failed_checks)
        queue_run=$(last_queue_failure)
        queue_fail=
        [[ -z "${queue_run}" ]] || queue_fail=$(bash "${P}/first-fail.sh" "${queue_run}")
        echo "PR ${pr} is neither queued nor set to auto-merge (${merge_state})${queue_run:+; last queue run ${queue_run} failed: ${queue_fail}}"
        exit 1
        ;;
      merge_conflict)
        echo "PR ${pr} conflicts with main (the merge queue removed it for merge_conflict)"
        exit 1
        ;;
      # no failed check is behind these, and reporting an older failed queue run would cost a fix round
      invalid_merge_commit | checks_timed_out)
        if [[ "${rearmed}" -lt 3 ]]; then
          gh pr merge "${pr}" --auto --squash > /dev/null 2>&1
          rearmed=$((rearmed + 1))
          outside=0
          sleep 60
          continue
        fi
        ;;
      # off with no removal means turned off by hand or never set by the land, so it lets go and names no run
      "")
        echo "PR ${pr} is neither queued nor set to auto-merge (${merge_state}); the merge queue has not removed it since the land"
        exit 1
        ;;
      # any other removal reason gets the report below
      *) ;;
    esac
    echo "PR ${pr} is neither queued nor set to auto-merge (${merge_state}); the merge queue removed it for ${reason}, auto-merge re-armed ${rearmed} times"
    exit 1
  fi
  sleep 120
done
