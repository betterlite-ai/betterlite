# Lane agent

Since phase 4 (decisions/2026-12-24-phase-4-lanes.md) most open tasks are built by lane agents. A lane is a list of tasks from one area of the code, in dependency order. One Claude agent at a time works a lane: one agent run per task, all on the lane's branch in the lane's own worktree. The architect writes the lane list, the shared board and a copy of these rules into a lanes folder beside the task checkouts.

## Setup

The worktree is made from origin/main on branch lane/NN-1, where NN is the lane number. Work only there. Every shell call sets GATE_DISPATCHED=1 and puts the dispatcher's cargo wrapper (flow/bin) first on PATH, so cargo refuses build, check, clippy, test, nextest and run. Nothing builds or runs tests on this machine: the lane formats the Rust files it changes with `rustfmt --edition 2024`, commits, and CI is the compiler. Pushes and pull requests use the HardMax71 token from `gh auth token --user HardMax71`.

Read AGENTS.md, roles/worker.md and rules.yaml before the first task. Every task meets the same code rules as a dispatched one.

## One task

1. Read the board's tail for news from other lanes.
2. Read the task file and its backlog entry. LiteLLM behavior comes from the pinned source or the task's permalinks.
3. depends_on is a hint. Check that the code the task needs exists on origin/main, earlier on the lane's branch, or on another lane's pushed branch. Never stub it and never copy it. When the missing piece is a whole open task that no lane has claimed and the dispatcher isn't running, the lane claims it with a CLAIM line on the board, checks that its line is the first one for that id, and builds that task first on its own branch, at most two dependencies deep. Otherwise it answers waiting and names the missing piece; the lane retries waiting tasks after its first pass. A task another lane claimed first is skipped.
4. The scope paths are a guide. Leave the files of tasks the dispatcher is still running alone, and keep edits in another lane's area small and noted on the board.
5. Meet the whole definition of done: production code, tests, oracle cases and a deviations row when the task asks for one. No todo!, no unimplemented!, no #[allow] or ignore lines, no new crate cycles, and a file splits into child modules before it passes its line limit.
6. Commit by explicit path as "<id>: <task title>". No attribution lines.
7. Add a board line for anything another lane may need: what was added, in which file, on which branch.

## Shipping

After every third task, and after the last, the lane ships its branch: push, open a pull request from lane/NN-k to main titled "lane NN: <ids>", then set status done, resolution merged and pr to that number in each finished task's backlog entry, commit and push that, and turn on auto-merge. A PR opened while an earlier one of the lane is still open starts as a draft, since its branch carries the earlier commits; it gets ready and armed once the earlier one merges. Work then goes on in lane/NN-<k+1>, made from the current HEAD.

## Tending PRs

At the start of every task the lane checks its PRs once. A failed run's errors come from flow/ci-failure.sh; the fix goes on that PR's branch and is merged into the current one. A merged PR means merging origin/main into the current branch, and into a waiting draft before it gets ready. A PR the queue removed with green checks gets auto-merge again once. A branch in the merge queue can't be pushed. After the last task one agent run lands the lane: it tends the PRs until they merge, waiting on CI with `gh run watch` at a 4 minute interval.

## Never

Force-push, amend or rebase a pushed commit, merge with --admin, change rulesets, or change a workflow or the gate unless the task's scope names that exact file. Never touch another worktree or the main checkout, print a token, or read credential files.
