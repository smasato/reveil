# Results, recovery, and cleanup

Use `reveil show RUN_ID` to inspect `status`, `summary`, `released`, and events. If `released = true`, the run does not block the next run of the same task.

## Run states

| State | Meaning and next step |
| --- | --- |
| `queued` | Waiting to start. Use `status` to check run slots, resources, and the Tern connection. Use `interrupt` to cancel the run if it is no longer needed. |
| `starting` / `working` | Setting up or working. Use `interrupt` to stop the run. |
| `success` / `no_changes` | Work is complete or no changes were needed. Check `summary` and `artifacts`. |
| `attention` | Waiting for approval, or omp reported `needs_attention`. Check the run tab and report. |
| `failed` / `timed_out` / `interrupted` | The run failed, ran out of time, or was interrupted. Investigate the cause, then resume the work or release the lock. |
| `unknown` | Prompt delivery or the result could not be confirmed. Before running again, inspect the conversation, changes, and any PRs already opened. |
| `skipped` | reveil skipped the scheduled run because of a duplicate, failed preflight check, usage adjustment, suspended automatic dispatch, or a similar reason. See `summary` for the reason. |
| `missed` | The scheduled time passed while the daemon was stopped or otherwise unavailable. reveil does not rerun it automatically. |
| `cancelled` | The run was cancelled before omp received any work. |

## Resume work or allow the next run

- **Answer an approval prompt or question.** Review it and respond in the run's Tern tab. `resume` does not answer for you. During an active run, `interrupt` sends `Esc` to omp, which rejects an open approval prompt.
- **Continue the same work.** Use `reveil resume RUN_ID`. If the original omp process is idle, reveil uses its tab. If the process has exited, reveil opens the saved conversation in a new tab. The extension delivers the resume prompt as a new message without touching any draft in the input field. If the conversation or worktree is missing, reveil refuses to resume rather than recreating it.
  To give direction when resuming, add `--message "Please continue with approach B"`. For longer instructions, use `--message-file PATH`, or `--message-file -` to read from standard input. The message can be up to 64 KiB. reveil appends it to the resume prompt, and it takes precedence if it conflicts with the original task instructions. The rules for where to work and how to report results still apply. The message stays in the conversation, so do not include credentials. You cannot use it while waiting for tool approval.
- **Allow the next run.** If you do not need to continue the work, use `reveil clear RUN_ID` to release the task lock. This does not delete the tab, conversation, worktree, or history. You cannot clear a run while it is queued, active, or stopping. After interrupting a run, wait for `awaiting_stop` to become `false`. If a [worker went offline](../delegation.md#when-a-worker-goes-offline) and the summary says `stop not confirmed`, check the agent on that machine before clearing the run. If the worker lost the run record while stopping, verify the agent has stopped there before using `reveil clear RUN_ID --confirm-stopped` on the origin.

`clear` does not rerun the task. If you want to start over immediately in a new worktree, run `reveil run TASK` after clearing the lock.

## Reports and cleanup

omp going idle does not mean the run succeeded. reveil checks the conversation state against `result.json` at the path it added to the prompt. The report must contain an `outcome` of `success`, `no_changes`, `needs_attention`, or `failed`, a nonempty `summary`, and an `artifacts` array of absolute URLs. If there are no artifacts, use `[]`.

reveil tells omp to begin the `summary` of a `needs_attention` report with what you have to do: the action or decision, where to do it, and the reply that lets the run continue or finish. The findings follow.

Write the report when the work is complete. If you leave an interim report, reveil treats it as the final result once omp stops. Write a fresh report after resuming or after a human reply. A missing report, invalid required fields, invalid JSON, or a report larger than 1 MiB produces `unknown`. The same limit applies to [delegated runs](../delegation.md). If an advisor reply is the only response after a report that requests attention, the run remains in `attention`.

Only `success` and `no_changes` reports may include the optional [`next_run`](../scheduling/index.md#let-omp-set-the-next-run-time), [`memory` and `follow_up`](../scheduling/continuity.md), [`candidates`](../scheduling/preflight.md#record-findings-for-each-candidate), or [`hold`](../scheduling/continuity.md#carry-over-a-held-pull-request). If a value is invalid, reveil ignores only that field and saves the result and the other valid fields. The events in `reveil show RUN_ID` explain why a field was ignored.

For `success` and `no_changes`, reveil saves the result and conversation reference, closes the run tab, and cleans up the worktree with `wt remove`.

- If someone added panes or the run pane is missing and the tab cannot be closed safely, reveil keeps the rest of the tab and the worktree, and records `skipped` in `cleanup`.
- If the configuration for the same repository is still available, reveil fetches the base branch again. If the fetch fails, it still attempts removal and records the failure in `cleanup` and the log.
- reveil does not force removal. It keeps worktrees with uncommitted changes and branches that `wt` cannot confirm are merged. If removal fails, reveil sends a notification but does not block the next run.

## Inspect leftover worktrees

```sh
reveil cleanup list
reveil cleanup inspect RUN_ID
reveil cleanup retry RUN_ID
```

`list` and `inspect` work even when the daemon is stopped. With `inspect`, you can look up a run by ID even if its path no longer exists. In `reveil ui`, open a row under **Cleanup** to see the path, branch, PR, and reason the worktree was kept. To retry, select **Retry cleanup** and confirm the target.

`retryable: true` marks a candidate for retry. When processing the request, the daemon checks that the repository, worktree, and branch match the originals and that no other run is using them. If cleanup requires closing a tab, the daemon leaves it alone if the original conversation is still active or the tab has another pane. It also keeps work that needs recovery or resumption.

For a manual retry, the daemon checks Git state both when it accepts the request and just before removal. It stops if it finds uncommitted changes, untracked files, or a Git operation in progress. Unlike automatic cleanup, a manual retry also protects files covered by `.gitignore`. Move anything you need, such as `.env` or notes in an ignored directory, outside the worktree before retrying.

`cleanup: pending` means the daemon accepted the request. Check the result with `cleanup inspect RUN_ID`. If the daemon stops during cleanup, on startup it records `interrupted` and does not retry automatically. It also refuses manual retries while the previous `wt remove` is still running.

## Automatically release the lock after a merge

For tasks that can run again once someone merges a PR, set `auto_clear_merged_pr = true`. Make the authenticated GitHub CLI (`gh`) available to the daemon and tell omp to record exactly one URL in `artifacts` for `needs_attention`: `https://github.com/OWNER/REPO/pull/NUMBER`.

The daemon checks on startup and every 5 minutes. It releases the lock as `clear` would only if the PR was merged after the report, the merge was from the run branch into `base_branch` in the same repository, the PR URL matches, and the same conversation remains idle. The run stays in history as `attention`, and the tab and worktree remain in place.

After a check, monitored runs have a `pr_check` field. Run details and `reveil --json show RUN_ID` show the most recent check time (`checked_at`), the last successful check time (`last_success_at`), the number of consecutive failures (`failures`), and the reason (`reason`).

| Display | `pr_check.state` | What to do |
| --- | --- | --- |
| Waiting for merge | `waiting` | The PR is waiting to merge. If a query fails temporarily, wait for the next check. |
| Check unavailable | `unavailable` | Three checks in a row failed. Check `gh` authentication, network connectivity, and Tern. |
| Manual review required | `manual` | The URL or branch does not match, the PR is from a fork, the merge predates the report, or a similar condition applies. Compare the PR with the run details. |

The daemon does not notify you while the PR is waiting to merge normally. If checks become unavailable or manual review is required, it keeps the lock and queues a notification. It does not queue duplicates while the same problem persists, even across restarts. When normal checks resume, the daemon cancels any unsent notification about the problem.

If the daemon confirms the PR closed without merging, it keeps the lock and queues one [notification](../notifications.md). In Tern's Overview, the run moves to **Needs action** and shows **PR closed**. As long as the PR stays closed, restarting the daemon does not queue another notification about it.

Use `reveil show RUN_ID` to inspect the work. To continue it, use `reveil resume RUN_ID`. To allow the next run, use `reveil clear RUN_ID`. If you reopen the PR, the run goes back to waiting for a merge when the daemon checks it.

PRs from forks and runs with multiple artifacts do not qualify for automatic release. The daemon also keeps the lock if it cannot check GitHub or Tern, or if work resumes during the check.
