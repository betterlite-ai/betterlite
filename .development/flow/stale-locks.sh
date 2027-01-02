#!/usr/bin/env bash
# Removes an empty HEAD.lock or index.lock older than a minute from a task worktree and logs it: a Codex worker can leave one seconds after its last commit, and git fills a live one within milliseconds. Usage: bash stale-locks.sh <worktree>.
self=$(readlink -f "$0") || exit 1
P=${self%/*}
main=${BETTERLITE_ROOT:-$(git -C "${P}" rev-parse --show-toplevel)}
worktrees=${BETTERLITE_WORKTREES:-$(dirname "${main}")/betterlite-worktrees}
cd "$1" || exit 1
id=$(basename "$1")
for name in HEAD.lock index.lock; do
  lock=$(git rev-parse --git-dir)/${name}
  if [[ -f "${lock}" ]] && [[ ! -s "${lock}" ]] && stale=$(find "${lock}" -mmin +1) && [[ -n "${stale}" ]]; then
    made=$(date -r "${lock}" +%H:%M:%S)
    rm -f -- "${lock}" && printf '%(%H:%M)T %s\n' -1 "${id} removed a stale empty ${name} from ${made}" >> "${worktrees}/logs/flow-events.log"
  fi
done
exit 0
