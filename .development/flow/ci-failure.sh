#!/usr/bin/env bash
# Downloads a failed gate run's logs into the worktree's target/ci-logs/<run id> and prints what a fix round needs from them: the FAIL lines, a failed mutants baseline, and the mutants CI missed or timed out. The land's fix round and a failed draft run both send it to the worker (Max, 11-18). Usage: bash ci-failure.sh <run id> <worktree>, with GH_REPO and GH_TOKEN set
self=$(readlink -f "$0") || exit 1
P=${self%/*}
run_id=$1
worktree=$2
rm -rf -- "${worktree}/target/ci-logs"
logs=${worktree}/target/ci-logs/${run_id}
gh run download "${run_id}" -D "${logs}" > /dev/null 2>&1
failed_log=$(bash "${P}/failed-log.sh" "${run_id}")
failed_log=$(awk -F'\t' '$1 != "gate"' <<< "${failed_log}")
job_logs=${failed_log}
failed_log=$(cut -f3- <<< "${failed_log}")
failed_log=$(sed -E 's/^\xEF\xBB\xBF//; s/^[0-9TZ:.-]+ //; s/(\x1b|\^\[)\[[0-9;]*m//g' <<< "${failed_log}")
failed_log=$(grep -v '^##\[' <<< "${failed_log}")
# a tests part prints thousands of nextest PASS lines before the one that failed, and its crash cause sits on a four-space thread line
failed_log=$(grep -v -E '^ +(PASS|SLOW|SKIP) \[' <<< "${failed_log}")
# GitHub prints each step's script, indented, at the top of the step, so an indented line counts only inside a FAIL block (B1137 and B1133 took the tests-part guard there for a failure, 12-03)
lines=$(awk -v thread="^    thread '" '/^FAIL / {block = 1; print; next} block && /^     / {print; next} {block = 0} $0 ~ thread {print}' <<< "${failed_log}")
lines=$(head -n 60 <<< "${lines}")
# a step outside the gate (the gate's own tests, a tool install) prints no FAIL line, so its last lines go instead
[[ -n "${lines}" ]] || lines=$(tail -n 40 <<< "${failed_log}")
# GitHub puts a lost runner's reason in the job's annotations, not its log, so B10169 got four fix rounds with no failure in their note (11-28)
runner=""
hung=""
if ! grep -q -E '^FAIL ' <<< "${lines}"; then
  jobs=$(gh run view "${run_id}" --json jobs -q '.jobs[] | select(.name != "gate" and (.conclusion == "failure" or .conclusion == "cancelled")) | [.databaseId, .name, (((.completedAt | fromdate) - (.startedAt | fromdate)) / 60 | floor), ([.steps[] | select(.conclusion != "success" and .conclusion != "skipped") | .name][0] // "")] | @tsv' 2> /dev/null)
  while IFS=$'\t' read -r job name minutes step; do
    [[ -n "${job}" ]] || continue
    notes=$(gh api "repos/{owner}/{repo}/check-runs/${job}/annotations" -q '.[].message' 2> /dev/null)
    reason=$(grep -m 1 -E 'lost communication with the server|No space left on device|Docker pull failed' <<< "${notes}")
    awk -F'\t' -v job="${name}" '$1 == job && /The runner has received a shutdown signal/ {found = 1} END {exit !found}' <<< "${job_logs}" && reason="The runner has received a shutdown signal."
    [[ -n "${reason}" ]] && runner+="The CI runner of job ${name} died after ${minutes} minutes in step \"${step}\" before any check failed: ${reason}"$'\n'
    # nextest hung before the unmutated baseline's first test in one mutants part while the other parts ran the same command at the same commit (B036 mutants-4, runs 49230172629 and 49294736172, 12-14)
    started=$(find "${logs}/gate-logs-${name##* }" -path '*/mutants.out/log/baseline.log' -exec grep -c -E '^ +Starting [0-9]+ tests' {} + 2> /dev/null)
    if grep -q 'exceeded the maximum execution time' <<< "${notes}" && [[ "${started}" = 0 ]]; then
      hung+="The CI job ${name} hit its time limit after ${minutes} minutes before its unmutated mutants baseline started a test: nextest printed no Starting line after the build, so no mutant ran. No code in this task causes that, so change nothing for it; report blocked and quote this line if it is the only failure."$'\n'
    fi
  done <<< "${jobs}"
fi
[[ -n "${runner}" ]] && lines="${runner}No test failed: the runner ran out of memory or disk, could not pull its container image, or was stopped. Heavy builds side by side cause this, and so does a test that grows without bound or never ends. Change code only if one of your task's tests can do that; otherwise report blocked and quote this line."
[[ -n "${hung}" ]] && lines="${hung}${lines}"
# until betterlite-server is split (.development/decisions/2026-11-29-server-split.md) its lib test build can run the 16 GB runner out of memory; the job log cuts rustc's line before its exit status, so the kill shows whole only in the part's gate logs (mutants.log in run 46270222249, server-tests.log in run 46317281388)
killed=""
unkilled=""
lost=""
failed_jobs=$(gh run view "${run_id}" --json jobs -q '.jobs[] | select(.name != "gate" and .conclusion == "failure") | .name' 2> /dev/null)
while IFS= read -r name; do
  [[ -n "${name}" ]] || continue
  job_text=$(awk -F'\t' -v job="${name}" '$1 == job' <<< "${job_logs}")
  part_text=$(find "${logs}/gate-logs-${name##* }" -name '*.log' -exec cat {} + 2> /dev/null)
  crates=$(grep -o -E -- '--crate-name [a-z0-9_]+ .*\(exit status: 137\)' <<< "${job_text}"$'\n'"${part_text}")
  crates=$(awk '{print $2}' <<< "${crates}")
  crates=$(sort -u <<< "${crates}")
  crates=$(paste -s -d ' ' <<< "${crates}")
  # a part whose runner shut down beside memory kills prints no FAIL line of its own, so it reruns with them (B10548 mutants-4, run 51133081086, 12-22)
  if [[ -z "${crates}" ]] && grep -q 'The runner has received a shutdown signal' <<< "${job_text}"; then
    lost+="${name}, "
    continue
  fi
  if [[ -z "${crates}" ]]; then
    unkilled=1
    continue
  fi
  killed+="${name} (${crates}), "
done <<< "${failed_jobs}"
if [[ -n "${killed}" ]] && [[ -z "${unkilled}" ]]; then
  [[ -n "${lost}" ]] && lost=" The runner of ${lost%, } received a shutdown signal in the same run."
  lines="The CI runner killed the build of ${killed%, } with exit status 137, out of memory, before any check ran on the change.${lost} No code in this task causes that, so change nothing for it; report blocked and quote this line if it is the only failure.
${lines}"
# a part killed beside a real failure gets a fix round, and dispatch-flow reruns on the line above, so this one starts differently (B10232 round 7, 11-30)
elif [[ -n "${killed}" ]]; then
  lines="Out of memory, not this task's code: the CI runner killed the build of ${killed%, } with exit status 137, so the errors those parts show, such as a crate that could not compile, are not real. Change nothing for them and fix the other failures; the run after your push builds those parts again.
${lines}"
fi
missed=$(find "${logs}" -path '*/mutants.out/missed.txt' -exec cat {} + 2> /dev/null)
missed=$(sort -u <<< "${missed}")
missed=$(head -n 40 <<< "${missed}")
# nextest sometimes never exits after building a mutant, and the build timeout lists that mutant in timeout.txt too (B359, 11-23)
stuck=$(find "${logs}" -path '*/mutants.out/outcomes.json' -exec jq -r '.outcomes[] | select(.summary == "Timeout" and .phase_results[-1].phase == "Build") | .scenario.Mutant.name' {} + 2> /dev/null)
stuck=$(sort -u <<< "${stuck}")
timed_out=$(find "${logs}" -path '*/mutants.out/timeout.txt' -exec cat {} + 2> /dev/null)
timed_out=$(sort -u <<< "${timed_out}")
timed_out=$(comm -23 - <(printf '%s\n' "${stuck}") <<< "${timed_out}")
timed_out=$(head -n 20 <<< "${timed_out}")
# a failed unmutated baseline prints only its last line in the job log, and its failing test and panic sit in mutants.log (B203 spent two rounds blind on 11-17)
baseline=$(grep -r -l --include=mutants.log 'cargo test failed in an unmutated tree' "${logs}" 2> /dev/null)
baseline=$(head -n 1 <<< "${baseline}")
if [[ -n "${baseline}" ]]; then
  baseline=$(awk '/^ +FAIL \[/ {sub(/\[ *[0-9.]+s\] /, ""); sub(/\( *[0-9]+\/[0-9]+\) /, ""); print; next} t {print; t = 0; next} /^    thread / {print; t = 1}' "${baseline}")
  baseline=$(awk '!seen[$0]++' <<< "${baseline}")
  baseline=$(head -n 20 <<< "${baseline}")
fi
# the FAIL block shows only clippy's first errors, so a fix round fixed one or two a run (B1034 used rounds 6 to 8 on 140 errors, 12-03)
clippy=$(find "${logs}" -name clippy.log -exec awk '/^(error|warning)/ {message = $0; next} message && /^ +--> / {split($2, place, ":"); key = place[1] ": " message; if (!(key in first)) {first[key] = $2; order[++n] = key}; count[key]++; message = ""} END {for (i = 1; i <= n; i++) {key = order[i]; print count[key] " x " first[key] ": " substr(key, index(key, ": ") + 2)}}' {} + 2> /dev/null)
clippy=$(sort -rn <<< "${clippy}")
clippy=$(head -n 60 <<< "${clippy}")
# the gate keeps three hint lines per check, so the note had an oracle case's pointer but not what each side answered there (B938 rounds 5 and 6 guessed at /steps/0/model, 12-03)
answers=$(find "${logs}" -name '*oracle*.log' -exec awk '/^FAIL / || /^     (litellm|betterlite): / {print}' {} + 2> /dev/null)
grep -q -E '^     (litellm|betterlite): ' <<< "${answers}" || answers=""
answers=$(head -n 60 <<< "${answers}")
printf '%s\n' "${lines}${clippy:+
Every clippy error of this run, as count x first place: lint, one line per file and lint (the FAIL lines above show only the first few), so fix them all in this round:
${clippy}}${answers:+
What each side answered where an oracle case differs, from the oracle log (litellm is the reference, so betterlite has to answer the same):
${answers}}${baseline:+
Mutants never ran: the unmutated baseline runs every workspace test, including ones your task commands never name, and it stops at the first failure, so check the tests next to this one too:
${baseline}}${missed:+
Mutants CI missed:
${missed}}${timed_out:+
Mutants that timed out in CI (the gate counts a timeout as a failure, so a test must fail on the mutant instead of hanging):
${timed_out}}${stuck:+
Mutant builds that never finished in CI (nextest did not exit after building them; this is not your code, so change nothing for them, and the run after your next push builds them again):
${stuck}}
The gate logs of that run are in target/ci-logs/${run_id}/ in your worktree."
