# Running tasks in Tern

For each task run, reveil creates a dedicated worktree and Tern tab and tracks omp's state through the bundled extension. To inspect results, resume work, or clean up, see [Results, recovery, and cleanup](recovery.md).

## Worktree and branch

The daemon fetches `base_branch` from `base_remote` and passes the fetched commit SHA as `--base` to `wt switch --create`. If another fetch moves the remote-tracking branch after reveil checks for changes, the run still starts from the commit it checked. The worktree does not include uncommitted changes or unpushed commits from the original checkout. omp also loads project instructions and skills from the new worktree.

The daemon runs fetches for the same repository one at a time across setup and cleanup. If a fetch fails during setup, the daemon retries once after 10 seconds. If it fails again, the daemon marks the run `failed` rather than using a stale ref.

The branch name is `omp/<Unix seconds>-<slug>`. To get `slug`, reveil replaces any character in the task key other than a letter, digit, `-`, or `_` with `-`, then takes the first 40 characters. If the name already exists in run history, locally, or on the remote, reveil appends `-2`, `-3`, and so on. reveil tells omp to work on this branch and leave the original checkout untouched.

## Conversation and tab

reveil creates a tab named `reveil TASK` in `tern_session` and launches omp from a login shell with the worktree as its working directory. New runs disable automatic resume and use the standard service tier for the advisor. reveil does not answer approval prompts automatically or relax permissions.

reveil saves the full initial prompt in `initial-prompt.txt` and pastes a short instruction to read it, only once. Until omp responds, reveil resends only Enter every 3 seconds for up to 30 seconds. It reads state from `state.json`, which the bundled [omp extension](../../src/launch/extension.ts) writes, rather than reading text from the screen. If reveil cannot confirm that the extension has started, it does not send the prompt.

In a run tab, you cannot replace the conversation with `/new`, `/resume`, or `/branch`. You can use `/tree` to navigate within the same conversation. The launch guard also blocks command replay through Tern's automatic restore or `/fork`. If reveil detects a conversation switch or multiple conversation files, it marks the active run `interrupted` without sending input to another conversation or closing the tab.

If reveil times out or cancels a new tab's launch before omp starts, it withdraws the unused launch permit. A delayed attempt to run that tab's command exits with code `75` instead of starting omp. This also applies when `resume` opens a new tab. It doesn't stop an agent already running in an existing tab.

## Timeout

The `timeout` covers preflight checks, fetches, `wt` hooks, and time spent waiting for CI or tools. When reveil reserves a run slot, it subtracts time already spent on checks in a dedicated preflight slot, even if a worker executes the run on another machine. Time waiting in the queue or for human action does not count. Restarting the daemon does not extend the deadline.

The initial and `resume` prompts include the start time and deadline of the current run segment, plus the time remaining when the prompt was written. With `timeout = "30m"`, if setup takes 8 minutes, 22 minutes remain. Rereading the saved initial prompt does not extend the deadline. Run details show the time remaining and whether the deadline has passed.

Resuming manually starts a new run segment and sets a new deadline using the task's current `timeout`. In `show`, `first_started_at` is the original start time and `started_at` is the start of the current segment. Tern's Started and Duration also refer to the current segment.
