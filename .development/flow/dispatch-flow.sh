#!/usr/bin/env bash
self=$(readlink -f "$0") || exit 1
P=${self%/*}
main=${BETTERLITE_ROOT:-$(git -C "${P}" rev-parse --show-toplevel)}
worktrees=${BETTERLITE_WORKTREES:-$(dirname "${main}")/betterlite-worktrees}
L=${worktrees}/logs
maintenance() {
  if [[ -e "${main}/.git/betterlite/maintenance" ]] || [[ -e "${L}/maintenance.STOP" ]]; then
    echo "maintenance is active; no dispatch or background build started" >&2
    trap - EXIT
    exit 75
  fi
}
maintenance
# gh refuses to rerun a run in progress, and pr-watch reports a failed lint or task part while the mutants still run
rerun_when_done() {
  run_status=$(gh run view "$1" --json status -q .status 2> /dev/null)
  until [[ "${run_status}" = completed ]]; do
    sleep 120
    run_status=$(gh run view "$1" --json status -q .status 2> /dev/null)
  done
  # a merge queue run belongs to a group the queue already dropped, and landing again queues the PR in a new group (B10366 run 51256460780 reran 117 minutes for nothing, 12-23)
  run_event=$(gh run view "$1" --json event -q .event 2> /dev/null)
  [[ "${run_event}" = merge_group ]] && return 0
  gh run rerun "$@" > /dev/null 2>&1
}
# Dispatches one task and lands it. The gate keeps the task's progress in its journal until it merges, so this flow only pauses and reruns: a run that ends with every runner at its usage limit reruns once `gate availability <id>` finds a runner left on its own ladder, and says once that it waits, since a grant moves it to another vendor (uncapped, since a rerun against a marked vendor costs seconds), a run whose agent ended without an answer waits 20 minutes and reruns up to 4 times, a run whose reviewer hit its timeout reruns after a pause that doubles from 30 minutes, six times at most, and a worker ladder that ran out on a timeout gets one more start the same way, three times at most (a slow night API, not a wrong answer; the counts live in the journal), and a stale branch gets main merged and one rerun. Any other error is a cap the architect handles. An existing branch gets main merged first; a ready branch takes its early draft PR's commit (early-pr.sh) when that commit sits on its head, gets main merged only when the two conflict or both changed Cargo.lock, merges the draft branch back otherwise, then is pushed, gets its PR with auto-merge and its done mark (a push or PR that GitHub refuses lands again after 5 minutes, three times at most), and is watched until it merges; a red CI run on the PR goes back to the worker as a fix round with its FAIL lines, eight rounds at most (stage 3, since CI is the only place that builds), while a run that only lost a runner reruns its failed jobs, twice at most; once it merged, its checkout (target included) and temp folder are removed right away, since refs/betterlite/completed keeps its head, and the flow then waits for main's run on it to log the result. Usage: [GRANT=N] bash dispatch-flow.sh <id> <run> [note], where GRANT goes to the first dispatch only; LAND_ONLY=1 skips the dispatch for a branch that is already ready. Copied over dispatch-flow.sh once PR 388 is on main, so the feeder and the respawn scripts keep their names.
GH_TOKEN=$(gh auth token --user HardMax71)
export GH_TOKEN
id=$1
[[ ${id} =~ ^B[0-9]+$ ]] || exit 2
if [[ -n "${WAIT_FOR:-}" ]]; then
  [[ ${WAIT_FOR} =~ ^B[0-9]+$ ]] || exit 2
  printf '%(%H:%M)T %s\n' -1 "${id} waiting for ${WAIT_FOR} to merge before dispatch" >> "${L}/flow-events.log"
  until grep -q '^status: done$' "${main}/.development/backlog/${WAIT_FOR}.yaml"; do
    maintenance
    sleep 60
  done
  unset WAIT_FOR
fi
run=$2
note=$3
grant=${GRANT:-}
unset GRANT
mkdir -p "${L}/locks"
exec 7> "${L}/locks/${id}.lock"
flock 7
other=$(cat "${L}/locks/${id}.pid" 2> /dev/null)
if [[ -n "${other}" ]] && [[ "${other}" != "$$" ]] && cmdline=$(tr '\0' ' ' 2> /dev/null < "/proc/${other}/cmdline") && grep -q "dispatch-flow.sh ${id} " <<< "${cmdline}"; then
  printf '%(%H:%M)T %s\n' -1 "${id} already has a flow, so ${run} did not start" >> "${L}/flow-events.log"
  exit 0
fi
echo $$ > "${L}/locks/${id}.pid"
exec 7>&-
# a measured trial gives the next first dispatches the note in logs/trial-note.txt while logs/trial-slots counts above 0
if [[ "${run}" = run1 ]] && [[ -z "${note}" ]] && [[ -z "${LAND_ONLY:-}" ]] && [[ -s "${L}/trial-note.txt" ]] &&
  { flock 8 && slots=$(cat "${L}/trial-slots" 2> /dev/null) && [[ "${slots:-0}" -gt 0 ]] && echo $((slots - 1)) > "${L}/trial-slots"; } 8> "${L}/locks/trial.lock"; then
  note=$(cat "${L}/trial-note.txt")
  printf '%(%H:%M)T %s\n' -1 "${id} trial note for ${run}" >> "${L}/flow-events.log"
fi
# what the feeder needs to bring this flow back if the machine or the flow dies; a flow that ends on its own removes it
mkdir -p "${L}/flows"
args=${L}/flows/${id}.args
jq -n --arg run "${run}" --arg note "${note}" --arg grant "${grant}" --arg ci_rounds "${CI_ROUNDS:-0}" --arg conflicts "${CONFLICTS:-0}" --arg land_only "${LAND_ONLY:-}" '$ARGS.named' > "${args}"
trap 'rm -f -- "$args"' EXIT
worktree=${worktrees}/${id}
rm -f -- "${main}/.git/betterlite/${id}/parked"
events=${L}/flow-events.log
say() { printf '%(%H:%M)T %s\n' -1 "${id} $*" >> "${events}"; }
park() {
  say "blocked: $*"
  # the gate does not count a parked task as running, so tasks it blocks can go first; the flow clears the mark when it starts again
  [[ -d "${main}/.git/betterlite/${id}" ]] && : > "${main}/.git/betterlite/${id}/parked"
  # the reason column ends with a space, as every earlier parked.tsv row does
  printf '%(%F %H:%M)T\t%s\t%s\t%s\t%s \n' -1 "${id}" "${run}" "${main}/.git/betterlite/${id}" "${*//[$'\t\n']/ }" >> "${L}/parked.tsv"
}
# GitHub refuses a push or a new PR now and then with a short-lived error (HTTP 408, a bare remote rejected, a TLS timeout), so a ready branch lands again
land_again() {
  [[ "${LANDS:-0}" -lt 3 ]] || {
    say "$1"
    exit 4
  }
  say "$1; landing again in 5 minutes"
  sleep 300
  LANDS=$((${LANDS:-0} + 1)) LAND_ONLY=1 exec bash "${P}/dispatch-flow.sh" "${id}" "${run}" ""
}
if [[ -z "${LAND_ONLY}" ]]; then
  waiting=
  # a grant moves the next start to another vendor, so a used-up ladder does not hold a granted run
  while [[ -z "${grant}" ]] && ! (cd "${main}" && cargo gate availability "${id}") > "${L}/availability-${id}.log" 2>&1; do
    if grep -q 'worker ladder is unavailable' "${L}/availability-${id}.log"; then
      # with only the per-token vendors left (deepseek, the vercel trial) the other limits reset days later, so the run takes the grant instead of waiting (Max, 11-17)
      others=$(awk '/^vendors:/ {v = 1; next} /^[^ ]/ {v = 0} v && $1 == "-" && $2 == "id:" && $3 != "deepseek" && $3 !~ /^vercel-/ {print $3}' "${main}/.development/agents.yaml")
      others_out=1
      while read -r vendor; do
        grep -q -E "(\(|; )${vendor} (is |can't)" "${L}/availability-${id}.log" || others_out=
      done <<< "${others}"
      if [[ -n "${others_out}" ]]; then
        say "every vendor but deepseek is at its limit, so ${run} takes a grant and starts on deepseek"
        grant=1
        break
      fi
      # Claude workers are off for good (Max, 11-26), so a ladder left with only Claude rungs takes a grant onto its last rung, Codex, instead of waiting for the anthropic mark
      if grep -q -E '(\(|; )anthropic is ' "${L}/availability-${id}.log" && ! grep -q -E "(\(|; )openai (is |can't)" "${L}/availability-${id}.log"; then
        say "only Claude rungs are left on its worker ladder, so ${run} takes a grant and starts on Codex"
        grant=1
        break
      fi
      if [[ -z "${waiting}" ]]; then
        say "waiting: every runner left on its worker ladder is unavailable; a grant moves its next start to another vendor"
        waiting=1
      fi
    fi
    maintenance
    sleep 60
  done
  maintenance
  say "dispatch ${run}"
  if [[ -d "${worktree}" ]]; then
    # an agent sandbox that dies leaves its empty read-only .git/config.lock, and the gate then fails at remote set-url; no agent runs in this tree before next-slot
    [[ -f "${worktree}/.git/config.lock" ]] && [[ ! -s "${worktree}/.git/config.lock" ]] && rm -f -- "${worktree}/.git/config.lock" && say "removed a stale empty .git/config.lock"
    bash "${P}/stale-locks.sh" "${worktree}"
    # a paused worker leaves uncommitted work, and git merge refuses to start over it; a `git add -N` file fails both stash and merge, so the index is reset first; all worktrees share one stash list, so the entry is kept by its commit, never by position
    stashed=
    changes=$(git -C "${worktree}" status --porcelain) && [[ -n "${changes}" ]] && stashed=$({ flock 8 && git -C "${worktree}" reset -q && git -C "${worktree}" stash push -u -q -m "${id} ${run} uncommitted work" && git -C "${worktree}" rev-parse refs/stash; } 8> "${L}/locks/stash.lock")
    merge=$(bash "${P}/merge-main.sh" "${worktree}")
    grep -q -E '^merged' <<< "${merge}" || {
      park "main does not merge cleanly before ${run}${stashed:+ (uncommitted work kept in git stash ${stashed})}"
      exit 3
    }
    if [[ -n "${stashed}" ]]; then
      git -C "${worktree}" stash apply -q "${stashed}" || {
        park "the worker's uncommitted work conflicts with main after the merge (git stash ${stashed})"
        exit 3
      }
      { flock 8 && stashes=$(git -C "${worktree}" stash list --format=%H) && entry=$(grep -n -x -F "${stashed}" <<< "${stashes}") && git -C "${worktree}" stash drop -q "stash@{$((${entry%%:*} - 1))}"; } 8> "${L}/locks/stash.lock"
    fi
    # a crate loop with main or a running branch goes back to the worker with the report and the scope to move the code, three rounds at most
    if ! bash "${P}/crate-cycles.sh" "${worktree}" > /dev/null; then
      note=$(bash "${P}/unblock.sh" "${id}" "${worktree}" "crate cycle") || {
        cycle=$(bash "${P}/crate-cycles.sh" "${worktree}")
        park "crate cycle no rule could break: ${cycle%%$'\n'*}"
        exit 3
      }
      grant=1
      say "crate cycle, back to the worker: ${note%%$'\n'*}"
    fi
  fi
  # the review gets a draft PR, so CI runs while it reviews
  bash "${P}/early-pr.sh" "${id}" "$$" >> "${L}/early-pr-${id}.log" 2>&1 &
  early=$!
  GRANT=${grant} bash "${P}/next-slot.sh" "${id}" "${run}" "${note}" > /dev/null
  code=$?
  kill "${early}" 2> /dev/null
  # maintenance stopped the run: the flow comes back when it ends
  [[ "${code}" -eq 75 ]] && {
    trap - EXIT
    exit 75
  }
  log=${L}/dispatch-${id}-${run}.log
  # the review's litellm findings: LiteLLM bugs the task repeats, for the architect
  if [[ "${code}" -eq 0 ]] && repeats=$(grep -E "^${id} repeats a LiteLLM bug" "${log}"); then
    repeats=$(cut -c1-600 <<< "${repeats}")
    while read -r line; do say "${line#"${id} "}"; done <<< "${repeats}"
  fi
  if [[ "${code}" -ne 0 ]]; then
    # the gate keeps progress.json in the journal until the task merges, so a rerun goes on from the same counts and needs no note again
    rm -rf "${main}/.git/betterlite/${id}"/mutants-work*
    if [[ -z "${RETRIED}" ]] && grep -q -E 'does not match its format|merge conflict|behind main' "${log}"; then
      merge=$(bash "${P}/merge-main.sh" "${worktree}")
      grep -q -E '^merged' <<< "${merge}" || {
        park "main does not merge cleanly"
        exit 3
      }
      RETRIED=1 exec bash "${P}/dispatch-flow.sh" "${id}" "${run}b" "main is merged into your branch now; continue where the last run stopped."
    fi
    if grep -q -E 'at its usage limit|ladder is unavailable|every worker vendor is unavailable' "${log}"; then
      why=$(grep -o -E "[a-z][a-z0-9-]* (can't reach its API|is logged out|is at its usage limit)" "${log}") && why=$(sort -u <<< "${why}") && why=${why//$'\n'/,}
      say "paused: ${why:-vendor unavailable}; waiting for its reset or recovery before preparing another checkout"
      sleep 60
      maintenance
      LIMITS=$((${LIMITS:-0} + 1))
      BASE=${BASE:-${run}}
      export LIMITS BASE
      exec bash "${P}/dispatch-flow.sh" "${id}" "${BASE}l${LIMITS}" "${note}"
    fi
    if grep -q -E 'ended without an answer|ended without a final answer' "${log}" && ! grep -q "ladder ran out of attempts" "${log}" && [[ "${PAUSES:-0}" -lt 4 ]]; then
      say "paused: an agent ended without an answer, retrying after a short recovery pause"
      sleep 60
      maintenance
      PAUSES=$((${PAUSES:-0} + 1)) exec bash "${P}/dispatch-flow.sh" "${id}" "${run}p" "${note}"
    fi
    reason=$(grep -m1 -o -E 'cannot dispatch [^:]+: .*' "${log}")
    # a run that hit its timeout met a slow or hung API at night, so it reruns after a doubling pause before the task parks; night reviews that timed out had no answer at all, so theirs starts at 5 minutes (Max, 11-15)
    case ${reason} in
      *"reviewer hit its "*" minute timeout before its answer"*) kind=review who=reviewer cap=6 first=5 ;;
      *"ladder ran out of attempts"*" minute timeout before its final answer"*) kind=worker who=worker cap=3 first=30 ;;
      *) kind= ;;
    esac
    if [[ -n ${kind} ]]; then
      reruns=$(cat "${main}/.git/betterlite/${id}/${kind}-reruns" 2> /dev/null)
      if [[ "${reruns:-0}" -lt ${cap} ]]; then
        echo "$((${reruns:-0} + 1))" > "${main}/.git/betterlite/${id}/${kind}-reruns"
        pause=$((first << ${reruns:-0}))
        say "paused: the ${who} hit its timeout, so the ${kind} runs again in ${pause} minutes"
        sleep $((pause * 60))
        maintenance
        GRANT=1 exec bash "${P}/dispatch-flow.sh" "${id}" "${run}t" "The ${who} hit its time limit before it answered, so the ${kind} runs again. Your commits are kept: continue where the last run stopped, run the gate and answer with the report."
      fi
      reason="${reason} after ${reruns} ${kind} reruns"
    fi
    if [[ -n "${reason}" ]] && [[ -d "${worktree}" ]] && unblock_note=$(GATE_SHARED_BUILDS=${worktrees}/tmp/gate bash "${P}/unblock.sh" "${id}" "${worktree}" "${reason}"); then
      say "unblocked by a rule: ${unblock_note}"
      GRANT=1 exec bash "${P}/dispatch-flow.sh" "${id}" "${run}u" "${unblock_note}"
    fi
    park "${reason:0:300}"
    # Preserve the build target and task temp files for a later explicit resume.
    exit 2
  fi
fi
landing=$(jq '.land_only = "1"' "${args}") && printf '%s\n' "${landing}" > "${args}"
branch=$(git -C "${worktree}" branch --show-current)
git -C "${worktree}" fetch -q origin main
# the draft run checked the reviewed head with the done mark on top, so the PR keeps that commit and its run (Max, 11-15)
drafted=
git -C "${worktree}" fetch -q origin "refs/heads/${branch}" 2> /dev/null && drafted=$(git -C "${worktree}" rev-parse -q --verify 'FETCH_HEAD^1')
tip=$(git -C "${worktree}" rev-parse HEAD)
[[ -n "${drafted}" ]] && [[ "${drafted}" == "${tip}" ]] && git -C "${worktree}" merge -q --ff-only FETCH_HEAD
fork=$(git -C "${worktree}" merge-base origin/main HEAD)
# the queue tests the PR merged with main, but CI's cargo fetch --locked refuses a lock that both sides changed and git merged without cargo
# GitHub reported the PR conflicting where git merge-tree saw none (a file main renamed, edited on the branch: B3613, #3563, after server split move 1), so a reland for a conflict merges main every time
if [[ "${CONFLICTS:-0}" -gt 0 ]] || { ! git -C "${worktree}" diff --quiet "${fork}" origin/main -- Cargo.lock && ! git -C "${worktree}" diff --quiet "${fork}" HEAD -- Cargo.lock; } || ! git -C "${worktree}" merge-tree --write-tree origin/main HEAD > /dev/null; then
  merge=$(bash "${P}/merge-main.sh" "${worktree}")
  grep -q -E '^merged' <<< "${merge}" || {
    park "ready, but main does not merge cleanly"
    exit 3
  }
fi
if ! bash "${P}/crate-cycles.sh" "${worktree}" > /dev/null; then LAND_ONLY='' exec bash "${P}/dispatch-flow.sh" "${id}" "${run}d" ""; fi
cd "${worktree}" || exit 3
exec >> "${L}/land-${id}.log" 2>&1
# an early draft PR's branch holds the done mark on a commit this checkout never had
rm -f -- "${main}/.git/betterlite/${id}/ci-failures"
if git fetch -q origin "refs/heads/${branch}" 2> /dev/null && ! git merge-base --is-ancestor FETCH_HEAD HEAD; then
  git merge -q --no-edit FETCH_HEAD || {
    git merge --abort
    park "ready, but its draft PR's branch does not merge"
    exit 3
  }
fi
title=$(sed -n 's/^title: //p' "${main}/.development/backlog/${id}.yaml")
file=$(sed -n 's/^file: //p' "${main}/.development/backlog/${id}.yaml")
size=$(git diff --shortstat origin/main...HEAD -- . ':(exclude)Cargo.lock')
size=${size# }
if ! pushed=$(git push -q origin "HEAD:refs/heads/${branch}" 2>&1); then
  echo "${pushed}"
  grep -q GH013 <<< "${pushed}" && {
    say "ready, but GitHub push protection blocked the push, see logs/land-${id}.log"
    exit 5
  }
  land_again "ready, but the PR did not open: the push failed, see logs/land-${id}.log"
fi
body=${L}/pr-body-${id}.md
printf 'Builds %s, from [its task file](https://github.com/betterlite-ai/betterlite/blob/%s/.development/%s). %s, Cargo.lock aside. The lint checks pass locally and the review approved it. CI runs the tests, the oracle cases and mutants. The PR also marks %s done in the backlog.\n' "${title}" "${branch}" "${file}" "${size}" "${id}" > "${body}"
old=$(git show "origin/main:.development/${file}")
old=$(grep -o -E 'max_changed_lines: [0-9]+' <<< "${old}")
old=${old//max_changed_lines: /}
new=$(grep -o -E 'max_changed_lines: [0-9]+' ".development/${file}")
new=${new//max_changed_lines: /}
if [[ "${old}" != "${new}" ]]; then
  raised=$(git log -1 --format=%b --grep="^docs(tasks): ${id} budget " origin/main..HEAD)
  printf "\nThe architect raised its line budget from %s to %s: %s\n" "${old}" "${new}" "${raised%%$'\n'*}" >> "${body}"
fi
scoped=$(git log --reverse --format=%H --grep="^docs(tasks): ${id} scope " origin/main..HEAD)
for c in ${scoped}; do
  subject=$(git log -1 --format=%s "${c}")
  why=$(git log -1 --format=%b "${c}")
  printf "\nThe architect added %s to its scope: %s\n" "${subject#"docs(tasks): ${id} scope "}" "${why%%$'\n'*}" >> "${body}"
done
amended=$(git log --reverse --format=%H --grep="^docs(tasks): ${id} " origin/main..HEAD)
for c in ${amended}; do
  case "$(git log -1 --format=%s "${c}")" in
    "docs(tasks): ${id} budget "* | "docs(tasks): ${id} scope "*) ;;
    *)
      why=$(git log -1 --format=%b "${c}")
      printf "\nThe architect changed its task file: %s\n" "${why%%$'\n'*}" >> "${body}"
      ;;
  esac
done
pr=$(gh pr list --head "${branch}" --state open --json number -q ".[0].number")
[[ -n "${pr}" ]] || gh pr create --base main --head "${branch}" --title "${id}: ${title}" --body-file "${body}" ${PR_LABEL:+--label "${PR_LABEL}"} > /dev/null || land_again "ready, but the PR did not open, see logs/land-${id}.log"
tries=0
while [[ "${tries}" -lt 3 ]]; do
  pr=$(gh pr view "${branch}" --json number -q .number 2> /dev/null)
  [[ -n "${pr}" ]] && break
  sleep 10
  tries=$((tries + 1))
done
[[ -n "${pr}" ]] || land_again "ready, but the PR did not open, see logs/land-${id}.log"
sed -i "s/^status: .*/status: done/; s/^resolution: .*/resolution: merged/; s/^pr: .*/pr: ${pr}/" ".development/backlog/${id}.yaml"
if ! git diff --quiet -- ".development/backlog/${id}.yaml"; then
  git add ".development/backlog/${id}.yaml" && git commit -q -m "docs(backlog): ${id} done"
  if ! pushed=$(git push -q origin "HEAD:refs/heads/${branch}" 2>&1); then
    echo "${pushed}"
    land_again "PR #${pr} open, but the done-mark push failed, see logs/land-${id}.log"
  fi
fi
draft=$(gh pr view "${pr}" --json isDraft -q .isDraft)
if [[ "${draft}" = true ]]; then
  gh pr edit "${pr}" --body-file "${body}" > /dev/null
  gh pr ready "${pr}" > /dev/null || land_again "PR #${pr} is open, but it did not leave draft, see logs/land-${id}.log"
fi
# pr-watch lets go of a PR it finds unarmed, so a refused auto-merge left B5790's green PR 1431 outside the queue for 22 hours (11-12)
if ! gh pr merge "${branch}" --auto --squash > /dev/null; then
  armed=$(gh api graphql -F n="${pr}" -f query="query(\$n:Int!){repository(owner:\"betterlite-ai\",name:\"betterlite\"){pullRequest(number:\$n){autoMergeRequest{enabledAt} mergeQueueEntry{state}}}}" -q '.data.repository.pullRequest | .autoMergeRequest != null or .mergeQueueEntry != null')
  [[ "${armed}" = true ]] || land_again "PR #${pr} is open, but auto-merge did not turn on, see logs/land-${id}.log"
fi
say "PR #${pr} open: https://github.com/betterlite-ai/betterlite/pull/${pr}"
verified_head=$(git rev-parse HEAD) || exit 5
result=$(bash "${P}/pr-watch.sh" "${pr}" merge)
# a merge gets one line below, once main's run on it has finished
[[ ${result} == *"merged as"* ]] || say "${result:-pr-watch for PR #${pr} ended without a result; checkout kept}"
case "${result}" in
  *"merged as"*)
    cd "${main}" || exit 5
    # a Claude agent's socat relay can outlive its run with its cwd in the checkout, and that live process would keep the merged checkout
    relay="[s]ocat UNIX-LISTEN:${worktrees}/tmp/${id}/claude-http-"
    pkill -f -- "${relay}" && timeout 10 pidwait -f -- "${relay}"
    # find fails on other users' unreadable /proc/*/cwd links, so only its output counts
    if ! status=$(git -C "${worktree}" status --porcelain) || [[ -n "${status}" ]] ||
      ! worktree_branch=$(git -C "${worktree}" branch --show-current) || [[ "${worktree_branch}" != "${branch}" ]] ||
      ! worktree_head=$(git -C "${worktree}" rev-parse HEAD) || [[ "${worktree_head}" != "${verified_head}" ]] ||
      {
        users=$(find /proc/[0-9]*/cwd -maxdepth 0 \( -lname "${worktree}" -o -lname "${worktree}/*" \) 2> /dev/null)
        [[ -n "${users}" ]]
      }; then
      say "merged checkout retained: changed files or a live process"
    elif git fetch --no-tags "${worktree}" "HEAD:refs/betterlite/completed/${id}" &&
      completed=$(git rev-parse "refs/betterlite/completed/${id}") && [[ "${completed}" = "${verified_head}" ]] &&
      worktree_head=$(git -C "${worktree}" rev-parse HEAD) && [[ "${worktree_head}" = "${verified_head}" ]] &&
      status=$(git -C "${worktree}" status --porcelain) && [[ -z "${status}" ]] &&
      {
        users=$(find /proc/[0-9]*/cwd -maxdepth 0 \( -lname "${worktree}" -o -lname "${worktree}/*" \) 2> /dev/null)
        [[ -z "${users}" ]]
      }; then
      if [[ -f "${worktree}/.git" ]]; then
        git worktree remove "${worktree}" || exit 5
      else
        rm -rf -- "${worktree}"
      fi
      rm -rf -- "${worktrees}/tmp/${id}" "${main}/.git/betterlite/${id}"/mutants-work*
      say "archived ${verified_head}; removed merged checkout and its temp folder"
    else
      say "merged checkout retained: archival or final idle check failed"
    fi
    # the checkout is gone before main's run finishes, so the wait holds no disk and the feeder no longer counts this flow
    result=$(bash "${P}/pr-watch.sh" "${pr}")
    say "${result:-pr-watch for PR #${pr} ended without the main run result}"
    case "${result}" in *passed) exit 0 ;; *) exit 5 ;; esac
    ;;
  # CI runs every check that builds, clippy included since stage 3, so a red run goes back to the worker with its gate lines and logs, eight rounds at most
  *" run "*" failed"*)
    run_id=
    [[ ${result} =~ run\ ([0-9]+)\ failed ]] && run_id=${BASH_REMATCH[1]}
    # in a GitHub Actions outage the check jobs never start, or all pass and the run still fails, so the flow runs CI again instead of spending a fix round
    lost=$(gh run view "${run_id}" --json jobs -q '[.jobs[] | select(.name != "gate" and (.conclusion == "failure" or .conclusion == "cancelled"))] | length' 2> /dev/null)
    # a 5xx from GitHub's API in the job that picks the parts skips every check, so it is an outage too; so is an image registry limit or a git fetch the runner's network dropped (B10402 run 50320944358, B10381 run 50376491745, 12-18)
    if [[ "${lost}" != 0 ]]; then
      picked=$(bash "${P}/failed-log.sh" "${run_id}")
      grep -q -E 'curl: \(22\) The requested URL returned error: 5[0-9]{2}|toomanyrequests: |Docker pull failed|unable to access .https://github\.com/|fatal: early EOF' <<< "${picked}" && ! grep -q -E 'FAIL ' <<< "${picked}" && lost=0
    fi
    if [[ "${lost}" = 0 ]] && [[ "${OUTAGES:-0}" -lt 6 ]]; then
      say "CI run ${run_id} on PR #${pr} failed with no failed check, a GitHub outage; running CI again in 15 minutes"
      sleep 900
      rerun_when_done "${run_id}"
      OUTAGES=$((${OUTAGES:-0} + 1)) LAND_ONLY=1 exec bash "${P}/dispatch-flow.sh" "${id}" "${run}" ""
    fi
    report=$(bash "${P}/ci-failure.sh" "${run_id}" "${worktree}")
    # a runner that dies mid-job fails it with no FAIL line (B384 and B1549 on 11-15, B10169 on 11-28), so its failed jobs run again, twice at most, before the run costs a fix round
    if [[ "${LOSSES:-0}" -lt 2 ]] && grep -q '^The CI runner of job ' <<< "${report}"; then
      say "CI run ${run_id} on PR #${pr} lost a runner and no check failed; running its failed jobs again"
      rerun_when_done "${run_id}" --failed
      LOSSES=$((${LOSSES:-0} + 1)) LAND_ONLY=1 exec bash "${P}/dispatch-flow.sh" "${id}" "${run}" ""
    fi
    # a build the runner killed for memory passes on the next try about half the time until betterlite-server is split, so its jobs run twice more before a fix round (one rerun left B9093 and B10544 blocked three times on 12-21); drop this once the lib test build is under 12 GB
    if [[ "${OOMS:-0}" -lt 2 ]] && grep -q '^The CI runner killed the build of ' <<< "${report}"; then
      say "CI run ${run_id} on PR #${pr} lost a build to the runner's memory and no check failed; running its failed jobs again"
      rerun_when_done "${run_id}" --failed
      OOMS=$((${OOMS:-0} + 1)) LAND_ONLY=1 exec bash "${P}/dispatch-flow.sh" "${id}" "${run}" ""
    fi
    # a mutants part whose nextest hung before the baseline's first test passed with the same command in the other parts, so it runs once more before a fix round (B036, 12-14)
    if [[ "${HANGS:-0}" -lt 1 ]] && grep -q -E '^The CI job .* before its unmutated mutants baseline started a test' <<< "${report}"; then
      say "CI run ${run_id} on PR #${pr} hung in a mutants baseline before any test ran and no check failed; running its failed jobs again"
      rerun_when_done "${run_id}" --failed
      HANGS=$((${HANGS:-0} + 1)) LAND_ONLY=1 exec bash "${P}/dispatch-flow.sh" "${id}" "${run}" ""
    fi
    [[ "${CI_ROUNDS:-0}" -lt 8 ]] || {
      park "CI failed on PR #${pr} (run ${run_id}) after 8 fix rounds"
      exit 5
    }
    # deny failing alone on a branch that changes neither Cargo.lock nor deny.toml means new advisories on main, and no fix round can help (B9653 spent five on 11-17, Max)
    failed_checks=$(grep -E '^FAIL ' <<< "${report}")
    other_checks=$(grep -v -E '^FAIL deny ' <<< "${failed_checks}")
    base=$(git -C "${worktree}" merge-base HEAD origin/main)
    if [[ -n "${failed_checks}" ]] && [[ -z "${other_checks}" ]] && [[ -n "${base}" ]] && git -C "${worktree}" diff --quiet "${base}" -- Cargo.lock deny.toml; then
      park "CI failed on PR #${pr} (run ${run_id}) only on deny, and the branch changes neither Cargo.lock nor deny.toml, so the cause is on main; land it again once main passes deny"
      exit 5
    fi
    say "CI failed on PR #${pr} (run ${run_id}); fix round $((${CI_ROUNDS:-0} + 1))"
    LAND_ONLY='' CI_ROUNDS=$((${CI_ROUNDS:-0} + 1)) exec bash "${P}/dispatch-flow.sh" "${id}" "${run}c" "CI run https://github.com/betterlite-ai/betterlite/actions/runs/${run_id} failed on PR #${pr}.
${report} Fix the cause and finish as usual. The final gate here builds nothing; CI runs clippy and the tests again once the branch is pushed."
    ;;
  # a new head starts CI: the land merges main, and the empty commit gives a new head when main is already in
  *" has no CI run "*)
    [[ "${DROPPED:-0}" -lt 3 ]] || {
      park "PR #${pr} got no CI run on 3 heads in a row"
      exit 5
    }
    say "PR #${pr} has no CI run on its head, GitHub dropped the push event; pushing a new head"
    git -C "${worktree}" commit -q --allow-empty -m "ci: push again, GitHub dropped the last push event"
    DROPPED=$((${DROPPED:-0} + 1)) LAND_ONLY=1 exec bash "${P}/dispatch-flow.sh" "${id}" "${run}" ""
    ;;
  # main moved under the open PR; the land path merges main again and stops when the merge needs a person, eight rounds at most, since main keeps adding bins next to a task's in a fuzz manifest while its CI runs (B8171, B6414, B3790 on 11-15)
  *" conflicts with main"*)
    [[ "${CONFLICTS:-0}" -lt 8 ]] || {
      park "PR #${pr} conflicts with main after 8 merges of main"
      exit 5
    }
    say "PR #${pr} conflicts with main; merging main and landing again"
    LAND_ONLY=1 CONFLICTS=$((${CONFLICTS:-0} + 1)) exec bash "${P}/dispatch-flow.sh" "${id}" "${run}m" ""
    ;;
  *) exit 5 ;;
esac
