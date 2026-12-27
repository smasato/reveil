# CLI reference

`TASK` is a task key in the configuration. `RUN_ID` identifies one run. Each run of a task gets a different ID, but `resume` continues a run under the same ID. For all subcommands and options, use `reveil --help` or `reveil COMMAND --help`.

See [Scripting and conditional operations](automation.md) for conditional operations and filtering, [Run analytics, forecasts, and reports](analytics.md) for summaries and forecasts, and [Shell completion](../shell-setup.md) for shell completion.

## Common commands

| Command | Purpose |
| --- | --- |
| `reveil task list` | List tasks in order of their next run time. |
| `reveil task show TASK` | See the configuration, expanded prompt, next scheduled run, [last confirmed time](../scheduling/index.md#when-a-task-was-last-checked), and 10 most recent history entries. |
| `reveil run TASK --dry-run` | Check whether a run can be queued without launching it, and get the information you need to [run with the configuration you reviewed](automation.md#preview-runs-and-apply-conditions). |
| `reveil run TASK` | Run a task once, whether or not scheduled runs are enabled. |
| `reveil run TASK --loop` | Start a [loop](../scheduling/index.md#repeat-after-success) now using the enabled task's `loop_limit`. |
| `reveil run TASK --model MODEL --thinking LEVEL` | [Override the model and thinking level for one run](automation.md#override-the-model-and-thinking-level-for-one-run). You can specify either option on its own. |
| `reveil run TASK --worker MACHINE` | [Run only on the machine with this `worker_id`](../delegation.md#choose-the-machine-for-a-manual-run). |
| `reveil worker status` | Show [delegation](../delegation.md) status, including the workers this machine delegates to and the origin it executes runs for. |
| `reveil status` | Check run slots, the queue, tracked runs, and configuration errors. |
| `reveil attention` | Find runs that need human attention and see what actions you can take. |
| `reveil history [TASK] [--limit N]` | Show run history, newest first. The default is 20 entries. |
| `reveil show RUN_ID` | See the outcome, working location, artifacts, and event timeline. |
| `reveil interrupt RUN_ID` | Cancel a run that has not started or interrupt one that has. |
| `reveil resume RUN_ID` | Resume work in the same worktree and conversation. Pass [additional instructions](../runs/recovery.md#resume-work-or-allow-the-next-run) with `--message TEXT`. |
| `reveil clear RUN_ID` | Allow the task's next run without resuming this one. |
| `reveil clear RUN_ID --confirm-stopped` | [Release a pending stop that a worker lost](../delegation.md#when-a-worker-goes-offline) only after you verify the agent stopped on that worker. |
| `reveil ui` | Open the [Tern dashboard](../dashboard.md). |
| `reveil fleet dashboard` | [Monitor multiple machines](../fleet.md#monitor-fleet-from-the-cli) from the terminal. |
| `reveil doctor` | [Diagnose](../troubleshooting.md) the configuration, daemon environment, tools, and connection to Tern. |
| `reveil doctor --test-notification` | Send one [test notification](../notifications.md) to macOS from the running daemon. |
| `reveil cleanup list` | List [leftover worktrees](../runs/recovery.md#inspect-leftover-worktrees), including their location, age, reason for retention, and related PRs. |

## Configuration, scheduling, continuity, analytics, and daemon commands

| Command | Purpose |
| --- | --- |
| `reveil config edit` | Open the configuration file in `$VISUAL`, or `$EDITOR` if `$VISUAL` is unset. |
| `reveil task show TASK --explain` | See where configuration values come from and in what order reveil assembles the prompt. |
| `reveil task enable TASK` / `reveil task disable TASK` | Enable or disable scheduled runs and polling. |
| `reveil task check TASK` | Test the [work detector](../scheduling/index.md#poll-for-work) now without starting omp or adding a run to history. |
| `reveil task reschedule TASK --after 2h` | [Reschedule only the next run](../scheduling/index.md#reschedule-the-next-run). |
| `reveil task memory show TASK` | Read the [notes for the next run](../scheduling/continuity.md). |
| `reveil task memory clear TASK` | Delete task memory without deleting run history. Use both `--if-source` and `--if-revision` to [delete only the revision you inspected](../scheduling/continuity.md#leave-a-decision-for-the-next-run). |
| `reveil task hold show TASK` | See the URL, commit, and reason for a [PR on hold](../scheduling/continuity.md#carry-over-a-held-pull-request). |
| `reveil task follow-up list TASK` | Show keys and reservation IDs for scheduled follow-ups. |
| `reveil task follow-up cancel TASK KEY --if-reservation ID` | [Cancel only the reservation you saw in the list](../scheduling/continuity.md#schedule-a-follow-up). |
| `reveil wait RUN_ID --timeout 30m` | Wait for a run to finish or need human attention. |
| `reveil insights --days 7 --compare previous` | Compare results and costs from the last 7 days with the preceding 7 days. |
| `reveil schedule --next 24h --group-by hour --estimate-load` | See the next 24 hours of scheduled runs and the projected load by hour. |
| `reveil simulate --against ./candidate/config.toml --next 7d` | [Compare launch counts, congestion, and costs](analytics.md#estimate-the-impact-of-configuration-changes) without changing the configuration. |
| `reveil report daily` / `reveil report weekly` | Produce [daily and weekly reports](analytics.md#daily-and-weekly-reports) in Markdown or JSON. |
| `reveil daemon status` | Check whether the daemon is running. Exits with code 1 if it is stopped. |
| `reveil daemon stop` | Shut down the daemon cleanly without stopping running omp processes. |
| `reveil daemon resume` | Lift a global dispatch suspension caused by launch failures. Use `--task TASK` to lift a task suspension or `--repo PATH` to lift a repository suspension. |
| `reveil cleanup inspect RUN_ID` | See why reveil kept a worktree and whether cleanup can be retried. |
| `reveil cleanup retry RUN_ID` | Ask the daemon to recheck whether cleanup is safe and try again. |

The CLI does not start the daemon automatically. When the daemon is stopped, you can still view and edit the configuration, read saved history, and use `schedule`, `simulate`, `insights`, `report`, `task memory show`, `task hold show`, and `task follow-up list`. The daemon is required for run operations, `run --dry-run`, `task check`, `status`, rescheduling the next run, clearing task memory, cancelling follow-ups, and operating named locks and claims. [Update the installed daemon](../daemon.md#update-the-installed-service) when you update the CLI.

## Text and JSON output

In Tern, `task list`, `task show`, `status`, `history`, and `show` display tables or cards and immediately return to the shell. They produce text in a regular terminal or when piped. To force text output in Tern, use `TERN_TSP=0 reveil task list`.

Use `--json` in scripts. This gives you full run IDs even when a table omits them, and lets you read values without relying on display formats for timestamps.

| Command | Main fields |
| --- | --- |
| `reveil --json config show` | `settings` and `tasks` indexed by task key. Each task's `source` identifies where it was defined. |
| `reveil --json task list` | Configuration by task key. Tasks with a rescheduled next run include `next_run_override`. |
| `reveil --json task show TASK` | `task.prompt`, `next_run.at`, `next_run.override`, [`polling`](../scheduling/index.md#poll-for-work), [`freshness`](../scheduling/index.md#when-a-task-was-last-checked), `memory`, `hold`, `follow_ups`, and `history`. If fetching history fails, the output includes `history_error`. |
| `reveil --json task check TASK` | `result` (`work`, `empty`, `inconclusive`, or `error`) and a short `summary`. This runs the detector without starting omp. |
| `reveil --json task memory show TASK` | Task memory and its `source_run`, `revision`, and `updated_at`. If the memory predates a [change to what the task does](../scheduling/continuity.md#leave-a-decision-for-the-next-run), the output includes `task_changed: true`. If no memory has been saved, the result is `null`. |
| `reveil --json task follow-up list TASK` | An array with `key`, `reservation` (the reservation ID), `due_at`, `expires_at`, `attempt`, `reason`, `ref`, `source_run`, and other fields. An empty list is `[]`. |
| `reveil --json task show TASK --explain` | `task` is the task key. The output includes `fields.<setting-name>.value` and `source`, plus ordered `prompt_parts`. Durations are in seconds. |
| `reveil --json doctor` | Each entry in `checks` has `name`, `status`, and `message`, with `path` and `hint` where applicable. |
| `reveil --json run TASK --dry-run` | `would_enqueue`, run destination and model, slot usage, and the [`guard` for checking the configuration](automation.md#preview-runs-and-apply-conditions). |
| `reveil --json status` | `worker_id`, `worker_name`, `runs`, `occupied_slots`, `max_concurrent`, `occupied_preflight_slots`, `max_preflight_concurrent`, `resources`, `overrides`, [`polling`](../scheduling/index.md#poll-for-work), [`follow_ups`](../scheduling/continuity.md#schedule-a-follow-up), [`freshness`](../scheduling/index.md#when-a-task-was-last-checked), `usage`, `budgets`, [`outbox`](../notifications.md), `config_error`, `task_config_errors`, `dispatch_suspensions`, `dispatch_suspended`, `backend_uncertain`, `observing_since`, and `last_observed_at`. |
| `reveil --json status --worker` | [Machine](../fleet.md) identity, run slots, counts, and whether any problems are present. With `--watch`, the command writes one line of JSON at startup and every 5 seconds thereafter. With `--tasks`, it also includes the names and running times of the tasks that are running. |
| `reveil --json fleet status` | `summary` contains totals for machines that responded, and `workers` contains machine status in configuration order. Machines that could not be queried return `online: false` and `problem`. |
| `reveil --json fleet doctor` | Each machine's `checks` lists the diagnostic `name`, `result`, and `detail`. |
| `reveil --json fleet schedule --next 12h` | `workers` contains a forecast for each machine. Each machine's `hours` shows slot usage, wait times, and counts of runs that could not be estimated, by hour. |
| `reveil --json show RUN_ID` | `run.status`, `run.summary`, `run.approval`, `run.pr_check`, `run.artifacts`, `run.cleanup`, `run.rescheduled`, `run.polled`, and `events`. |
| `reveil --json claim list` | `claims`, each with `key`, `run_id`, `task_id`, `note`, `claimed_at`, and `abandoned`. |
| `reveil --json cleanup list` | `id`, `task_id`, `worktree`, `branch`, `age_seconds`, `reason`, `pull_requests`, `retryable`, and other fields for each leftover worktree. If there are none, the result is `[]`. |

To count runs by reason, use `events[].version` and `events[].kind` rather than the display text in `events[].reason`. In version `1`, for example, `usage_pulled_forward` includes the usage `window` used to decide whether to pull the run forward, the `remaining` percentage, and the reset time in `resets_at`. `next_run.override.usage_deferred` tells you whether the next run was deferred because of usage.

When you use [automatic clearing after merge](../runs/recovery.md#automatically-release-the-lock-after-a-merge) and the daemon is running, `status`, `history`, and `show` include `auto_clear_candidate: true` for runs waiting for a merge. If reveil confirms that the PR closed without merging, `auto_clear_candidate` becomes `false` and `pr_closed_unmerged: true` appears. In `show`, `events[].kind` records `pr_closed` when the PR closes and `pr_reopened` when reveil confirms it has reopened.

## JSON errors and save results

When an operation fails with `--json`, read `error.code` on standard output to identify the cause. For example, if a task is locked, use `blocking_run_id` to look up the run holding the lock.

```json
{"error":{"code":"task_locked","message":"daemon rejected run: task review is locked by run r1 (Failed); inspect or explicitly clear it","blocking_run_id":"r1","retryable":false}}
```

Other codes include `task_not_found`, `run_not_found`, `daemon_unavailable`, `config_invalid`, and `resource_exhausted`. Argument parsing errors exit with code 2. Ordinary operation errors exit with code 1. `retryable` indicates whether you can retry the same request later.

For commands that save configuration, check `saved: true` separately from the daemon reload result. `reload` is `reloaded` if the daemon applied the changes, `not_running` if it will apply them on the next start, `not_requested` if no reload was requested, or `failed` if the reload failed. A failed reload after saving does not undo the save, and the command still exits with code 0. Check `reload_error` and investigate the cause rather than repeating the same change.
