# Tern dashboard

`reveil ui` opens Overview, and `reveil task list -i` opens Tasks. `reveil history readme-check --limit 50 -i` opens History with the latest 50 runs of the specified task. `-i` is short for `--interactive`. If you also pass `--json`, JSON output takes precedence. The `ui` command itself does not support `--json`.

## Tabs

| Tab | What it shows | What a row opens |
| --- | --- | --- |
| Overview | Runs that need action, tasks overdue for a check, reasons follow-ups are waiting, operating status, and upcoming occurrences | Run or task details |
| Tasks | Enabled or disabled status, next scheduled time, last check and recent runs, model and reasoning level, description, and repository. Sort by column header and filter by status or repository. | Task settings, prompt, and recent runs |
| Schedule | The next 20 scheduled occurrences across all enabled tasks. Shows times in your local time zone and distinguishes regular occurrences from rescheduled ones. | The selected occurrence's date and time and its task details |
| Runs | Run slots, counts of queued and running jobs, blocked tasks, and configuration or usage errors | Run details and events |
| History | Results, start times, durations, and branches for the runs loaded into History | Run details and events |
| Cleanup | Leftover worktrees, their reasons, ages, branches, and related PRs | Run details and the option to [retry cleanup](runs/recovery.md#inspect-leftover-worktrees) |
| Locks | Held named locks, their holders, and when they were acquired | The run holding the lock |
| Insights | Run count, share of runs that did not launch omp, outcome breakdown, cost, wait times, and recommendations for the selected period | History for the selected task |

## Polling

In **Tasks**, distinguish **Scheduled**, **Polling**, and **Both**. **Next poll** is a time to check for work, not a promise to start omp. **Last check** describes completed runs separately from the latest detector result.

Open a task's **Schedule** section to edit the interval and recurrence together. Review any pending next-run override before removing the schedule. A polling-only task has no next run to postpone. **Check now** tests the detector without queuing work. **Run now** requests a manual run.

Overview shows polling activity and errors. In Schedule, view polls separately from scheduled runs. They don't count toward projected launches or cost. Runs and History identify work queued by a poll. Insights counts automatic checks and detections separately from omp launches. See [Poll for work](scheduling/index.md#poll-for-work) for detector requirements.

## Insights and reasons for skips

In Insights, you can switch between the past 7, 14, or 30 days. For `no_changes`, you can distinguish runs where omp determined no changes were needed from runs that finished without launching omp.

| Reason | Event `kind` | Result |
| --- | --- | --- |
| omp reported that no changes were needed | `agent_no_changes` | `no_changes` |
| The preflight check returned exit code 10, or there were no [uninvestigated candidates](scheduling/preflight.md#record-findings-for-each-candidate) | `preflight_empty` | `no_changes` |
| The preflight key and the work to run matched the previous run | `preflight_unchanged` | `no_changes` |
| No changes matched `sources` | `sources_unchanged` | `no_changes` |
| Low remaining quota | `usage_deferred` | `skipped` |
| Skipped the regular occurrence because it had already been pulled forward | `early_covered` | `skipped` |
| Skipped because the same task was locked | `task_locked` | `skipped` |
| The task reached its daily or weekly budget | `budget_exceeded` | `skipped` |
| The run reached its [start deadline](scheduling/index.md#queue-start-deadline) in the queue | `start_deadline_exceeded` | `skipped` |

Under **Task outcomes and waits**, Insights shows these metrics for each task:

- **Agent no-change streak** counts consecutive `agent_no_changes` results, starting with the most recent run. **No-change cost** covers all `agent_no_changes` runs in the selected period, not just the streak. If only some costs are known, `≥` marks a lower bound. Unknown costs do not count as $0.
- **Human wait** and **Merge wait** total the time spent waiting for human action and for a PR to merge, respectively, within the selected period. Both include ongoing waits. Older PR wait records that do not distinguish between the two count toward neither metric.
- **Lock skips** counts skips caused by a lock on the same task. **Follow-up resolved** is the share of completed [follow-ups](scheduling/continuity.md) where omp reported `success` or `no_changes` without requesting another follow-up.

After three or more consecutive no-change reports, **Recommendations** suggests adding a preflight check. If a task stays blocked for at least 24 hours while waiting for action, after a failure, or for another reason, and a run of that task is skipped during that time, Recommendations shows the run ID to review. It does not change settings or release locks.

## Schedule, Runs, pending approvals, and Timeline

When runs execute on [more than one machine](delegation.md), **Schedule › Calendar** tells the machines apart:

- **Day** and **3 Days** give each machine its own column if the window is wide enough. **Week** does not.
- **Color › Machine** colors entries by machine and shows how the time divides between them. A strip under each group shows the machines in it.
- **Machine** filters by machine. **Not recorded** covers runs from before the machine had a `worker_id`.

A scheduled occurrence appears under the first machine in the task's `workers`, or the scheduling machine if the list is empty. This is a preview, not a reservation. [Automatic placement](delegation.md#where-a-run-executes) can choose another machine at launch. Skipped and missed occurrences appear under the machine that scheduled them.

Schedule calculates upcoming occurrences from the RRULE and any change to the next occurrence. Overrides whose scheduled time has passed no longer count as upcoming. Scheduled follow-ups appear under **Pending follow-ups** in task details. They do not count toward the launch rate or average duration of recurring runs.

In Overview, **Running & queued** shows each run's **Machine**. If you chose a machine for a manual run, it appears as `(requested)` while the run waits. When early checks run elsewhere, the machine doing the checks appears as `(checks)` beside the requested machine. Run details show your choice as **Requested machine**.

Runs and History can filter by **Machine** once there is more than one machine. **Not assigned** in Runs and **Not recorded** in History select runs without a machine. Search in Overview, Runs, and History also finds machine names.

If you use delegation, the **Machines** card in Overview shows the origin's record of each worker's status, delegated runs, and last report. **Can accept** counts additional delegated runs after [reserving room for queued and paused runs](delegation.md#settings-on-the-worker). **At capacity** means no room remains under the run slot limit or `max_runs`. **Low remaining quota** lists affected model providers. Offline workers do not show stale capacity or quota. **Not reported** marks a worker named by an enabled task that has not contacted the daemon since it started. The **Run on** selector also distinguishes these machines from ones that went offline.

On a worker, the card shows the origin, the last contact with it, any connection error, and the runs the worker executes for it. The card is hidden while the daemon is offline.

Queued runs appear in Runs. In a run's **Execution details**, **Trigger** distinguishes recurring runs, runs pulled forward, follow-ups, and other triggers. Select **Needs action** in Runs or History to see only runs that need your attention.

Overview and Runs show waits for a response in Tern, the scope and reason for launch pauses, and tasks with configuration problems. Before resuming launches, check which tasks or repositories are affected.

The **Timeline** in run details lets you follow the original run and its scheduled [follow-ups](scheduling/continuity.md#schedule-a-follow-up) as one case. You can trace back to the original run even if you open the timeline from a later run.

To find runs waiting only for tool approval, select **Needs approval** under **Action** in Runs or History. In run details, **Tool approval pending** shows the action and how long it has been waiting. Use **Open Tern tab** to respond in the original tab. The **Needs reply** filter includes both ordinary replies and pending approvals. `reveil ui` does not approve requests on your behalf.

## Controls and refresh

- Press `Tab` or `Shift+Tab`, or click to switch tabs. Press `/` to search and `Ctrl+U` to clear the search field. Press `Enter` or `Esc` to return to the list from the search field. Each tab retains its own search query.
- Press `↑` or `↓` to select a row and `Enter` to open its details. In Overview, **Pending follow-ups** opens the run that scheduled the follow-up, and **Tasks needing a check** opens the corresponding task. On a wide screen, clicking a row previews its details on the right.
- `Esc` closes the topmost view or goes back. It does not quit from a list. To quit, press `q` or select **Quit**. When you type a search, reason, or other input, `q` is treated as text.
- Press `?` for shortcuts on the current screen, `Ctrl+K` for **Quick open**, `Ctrl+R` for **Refresh**, or `p` to pause or resume automatic refresh.
- In task details, use **Run now** (`r`) or **Enable** / **Disable** (`e`). The **Disable** confirmation shows the keys of any follow-ups that will be canceled. The handoff remains. To [change only the next occurrence](scheduling/index.md#reschedule-the-next-run) of an enabled task, open **Schedule** or **More actions**.
- In run details, depending on the run's state, you can choose **Cancel run** / **Interrupt** (`x`), **Resume** (`r`), or **Unblock task** (`u`, equivalent to `clear` in the CLI). Press `o` to open the run's original Tern tab.

Automatic refresh pauses while a confirmation is open. Confirm with the button named for the action or with `Ctrl+Enter`. For example, select **Keep follow-up** or press `Esc` to keep a follow-up, or select **Cancel follow-up** to cancel it. After confirming, you can navigate while **In progress** is visible without stopping the operation. You cannot submit another change until it finishes.

**State changed** means reveil did not apply the action. If **Review latest** is available, compare **Reviewed** with **Latest**, then select **Review latest** or press `Enter` to reopen the confirmation. reveil waits for you to confirm again. For example, if a queued run starts before you cancel it, reveil does not automatically interrupt it instead.

When saving **Model & effort** or editing a task's schedule or polling interval, reveil checks which file defines the task. Moving the definition, deleting it, adding a duplicate, or pointing a symlink at a different file blocks the save even if the settings look identical. Close the dialog, fix any duplicate definitions, and reopen the editor on the current task. Unrelated edits, such as changes to comments or the prompt, are preserved.

Lists normally refresh every 5 seconds. While **Refreshing…** is displayed, you can still search, scroll, switch tabs, or quit. **Updated** shows when data was last fetched. **Stale** means some data may be from an earlier refresh. Check the current state once the connection returns.

In **Tasks** and task details, reveil uses the current refresh's **Last check** data only if the daemon and the local task agree on whether the task is enabled, its `max_unchecked` limit, and its next run. Otherwise, including when the daemon is offline, reveil reads local history for that task.

While the daemon is stopped, you can still view Tasks, Schedule, saved History, Timeline, and Cleanup, and enable or disable recurring runs. Live data for Runs and Locks is unavailable. Actions that need the daemon are also unavailable, even if the dashboard still shows data from before the disconnect.
