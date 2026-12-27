# Scheduling

A task can run on a schedule, poll for work, or do both. Scheduled times come from `rrule`, `dtstart`, and `timezone`. Polling uses a separate interval. For ways to control load, see [Preflight and change detection](preflight.md), [Continuity and follow-up checks](continuity.md), [Concurrency and locks](concurrency.md), and [Cost budgets and usage adjustments](budgets-and-usage.md).

## Recurrence rules and scheduled runs

`dtstart` is the reference date and time for the recurrence rule, not a launch time. Do not append `Z` or a UTC offset. reveil interprets it in `timezone` without rounding the seconds.

| When to run | `rrule` | Example `dtstart` |
| --- | --- | --- |
| Every day at 09:00:17 | `FREQ=DAILY` | `2026-01-01T09:00:17` |
| Weekdays at 09:00 | `FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR` | `2026-01-05T09:00:00` |
| Every other Monday at 10:00 | `FREQ=WEEKLY;INTERVAL=2;BYDAY=MO` | `2026-01-05T10:00:00` |
| Once | `FREQ=DAILY;COUNT=1` | The desired future date and time |

`task list` sorts tasks by their next run time, earliest first, and puts tasks with no scheduled run last. In text output, `NEXT RUN` uses `TZ` or, if unset, the system time zone, and includes a UTC offset. If the RRULE search reaches its limit, reveil returns an error rather than treating a partial calculation as a complete schedule.

Even while waiting for Tern to respond, the daemon evaluates run conditions at the scheduled time and saves eligible runs to the queue. Use `status`, `history`, `show`, `lock list`, `claim list`, and `cleanup list` to inspect what's happening. `claim list` shows the current claims even if a request to release one is still waiting. In `status`, `observing_since` is when the query began, and `last_observed_at` is when the last successful observation took place. If Tern hasn't responded for at least five seconds, the dashboard shows **Tern observation pending**.

reveil does not catch up on runs that came due while the daemon was stopped or the Mac was asleep. It records the missed period as `missed`. On restart, the daemon cancels queued runs that haven't started and reconciles existing runs with Tern's state before starting new work. For runs already in `starting`, see [Restart during a launch](../daemon.md#restart-during-a-launch).

## Poll for work

Set `poll_interval` on an individual task to check for work without waiting for the next scheduled time. Omit both `rrule` and `dtstart` to rely on detection alone. This task checks for issues at most once every five minutes:

```toml
[tasks.triage]
enabled = true
repo = "~/src/project"
base_branch = "main"
prompt = "Triage one open issue."
poll_interval = "5m"
probe = ["$HOME/.config/reveil/bin/check-issues"]
```

Use a read-only detector that returns `0` when there is work and `10` when there is none. A command that always succeeds can start a paid session every interval. Use `reveil task check triage` to test the detector without queuing a run. It runs the commands, but does not start omp, move the next poll, or count toward automatic polling statistics.

- The daemon checks enabled tasks on the origin using the shared preflight slots. Use `probe` or, if the task has no `resources`, `preflight`. A task with resources needs `probe`. Its `preflight` waits for the resources. `worktree_preflight` still runs in the new worktree.
- Polling uses the usual [candidate, key and file comparisons](preflight.md). Unlike a scheduled run, a poll that cannot decide, including exit `11`, does not ask omp. A failed check backs off by doubling the interval per failure, up to one hour or the configured interval if longer.
- An eligible new task can poll immediately. The next interval starts when a check or run finishes. A restart preserves the next check time and never replays a backlog. A queued or locked task cannot poll again. A due scheduled run takes precedence over a simultaneous detection.
- Only a positive automatic detection creates a run. Its trigger is `poll`. It joins the ordinary queue and is subject to the same limits, [budgets and quota](budgets-and-usage.md) as other automatic runs. The queue start deadline counts from detection. Checks that have passed are not repeated at launch.
- A next-run override does not pause polling. A poll does not consume that override or change the regular schedule. A polling-only task cannot set a next run, even with `reschedule = true`. Removing the schedule clears any pending override. Disable the task to stop both automatic triggers.

Removing a schedule cancels queued regular, rescheduled, and early runs, even if the task still polls. Turning off polling cancels runs queued by a poll, even if the task still has a schedule.

Use `reveil --json status` to see `polling` by task. `last_result` is `work`, `empty`, `inconclusive`, or `error` after the first check. `last_checked_at` here refers to detection, not the last completed run in `freshness`.

## Repeat after success

For a task that processes one item at a time, set `loop_limit` to the total number of runs allowed per regular occurrence or positive poll. A later poll can start another loop. Use a budget to limit spending across loops. For example, this task can process up to three items each morning:

```toml
[tasks.triage]
enabled = true
repo = "~/src/project"
base_branch = "main"
prompt = "Triage one open issue. Report no_changes if there are none left."
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T09:00:00"
loop_limit = 3
```

Only `success` adds a new run at the back of the ordinary queue. `no_changes`, an empty preflight, an error, a request for attention, or an interruption ends the loop. Each run gets a new ID, worktree, and session. Automatic runs still pass through the usual checks, concurrency limits, budgets, and usage policy. Low quota can drop a repeat without changing the schedule.

The default is `1` (run once). With `loop_limit = "unlimited"`, a task that always reports `success` can keep spending until you stop it. Changing the limit stops the current loop and applies the new limit to future starts. To stop repeating without disabling the schedule, run `reveil task set triage loop_limit 1`. To stop only the current loop, use `reveil interrupt RUN_ID` on its running or queued run.

A loop does not move the next regular occurrence. An explicit next time, including an accepted `next_run` in the result, takes priority over a repeat. A regular occurrence replaces a waiting repeat; if a run has already started, the normal same-task lock applies. A rescheduled run, a run pulled forward for usage, a follow-up check, and a resumed conversation do not start loops.

`reveil run triage` runs once. Use `reveil run triage --loop` to start a loop now. The task must be enabled and have a limit greater than `1` or `"unlimited"`. The first run alone uses any `--model`, `--thinking`, or `--worker` choice. To see the iteration, limit, and previous run ID, use `reveil --json history triage --fields id,status,loop_state`.

## Queue start deadline

To skip a daily 9:00 check if it can't start by 9:30, set `max_start_delay` on the task:

```sh
reveil task set readme-check max_start_delay 30m
reveil --json history readme-check --status queued --fields id,scheduled_at,start_deadline
reveil --json history readme-check --reason start_deadline_exceeded --since 7d --all
```

The deadline is the scheduled time plus `max_start_delay`. If you change just the next run time, the deadline uses the new time. If a run reaches its deadline while waiting for a run slot, resources, or a Tern connection, reveil marks it `skipped` without starting omp and releases the task lock. It does not retry the run later.

In `reveil ui`, Runs shows **Start deadline** and the time remaining. Insights shows the number of runs skipped. For example, if the run gets a slot at 9:25, it can continue past 9:30. The separate [`timeout`](../runs/index.md#timeout) includes time already spent on early checks, even if another machine executes the run.

If `max_start_delay` is unset, there is no limit on queue time. It does not apply to manual `run` or `resume` commands. Each [follow-up check](continuity.md#schedule-a-follow-up) has its own expiration deadline.

## When a task was last checked

This example sends a notification when a daily check hasn't taken place for two days. For tasks that don't run on weekends, set the limit longer than the normal gap between scheduled runs.

```sh
reveil task set readme-check max_unchecked 48h
reveil task show readme-check
reveil --json task list --fields id,freshness
```

`task show` and the task details distinguish between a run coming due, omp starting, and the task actually being checked. The `freshness` object in `--json task show TASK` and the per-task entries under `freshness` in `--json status` contain these fields:

| Field | Meaning |
| --- | --- |
| `last_due_at` | The most recent scheduled time that came due. If the Mac missed several runs while asleep, this is the last scheduled time, not the time the Mac woke up. |
| `last_checked_at` | When the last run other than a follow-up check finished with `success` or `no_changes`. This includes manual runs and runs where `sources` or preflight found no changes. |
| `last_omp_at` | When reveil last confirmed that omp started. Reserving a run slot does not update this field. |
| `last_success_at` | When the last run finished with `success`, including follow-up checks. Does not include `no_changes`. |
| `not_checked` | The `run_id`, `status`, and `reason` for runs that did not check the task after the last check, newest first. |

`max_unchecked` measures time since the last check or, if the task has never been checked, since the earliest scheduled time in its history. When an enabled task reaches the limit, `overdue` becomes `true`, and reveil sends one notification while the task remains unchecked. Failed or skipped runs and successful follow-up checks do not reset the clock. reveil records check times even when `max_unchecked` is unset.

In `reveil ui`, see **Last check** under Tasks and **Tasks needing a check** under Overview. **Overdue** means a task has reached the limit. **Unfulfilled** means no future run is scheduled and the last scheduled run did not check the task, as when a one-time run is missed. reveil detects unfulfilled tasks even without `max_unchecked`. If needed, run the task manually with `reveil run TASK`.

## Reschedule the next run

You can replace just the next run time. reveil skips regular occurrences before the replacement time and returns to the original RRULE after the replacement occurrence passes. For a task with scheduling enabled, use one of these commands:

| Action | Command |
| --- | --- |
| Move to two days from now | `reveil task reschedule TASK --after 2d --reason "Waiting for the release"` |
| Specify a future time in RFC 3339 format | `reveil task reschedule TASK --at 2027-01-15T09:00:00+09:00` |
| Cancel the change | `reveil task reschedule TASK --clear` |

Add `--dry-run` to preview the impact without changing the schedule. To apply only the change you reviewed, pass the returned `guard` to `--if-guard`.

```sh
preview=$(reveil --json task reschedule TASK --after 2d --dry-run) && printf '%s\n' "$preview"
reveil --json task reschedule TASK \
  --at "$(printf '%s\n' "$preview" | jq -r '.proposed_at')" \
  --if-guard "$(printf '%s\n' "$preview" | jq -r '.guard')"
```

- `current_at` is the current next run time, `proposed_at` is the new time, and `skipped` contains the first three regular occurrences that would be skipped. If there are more, `more_skipped` is `true`.
- `--after` calculates a new time each time you run the command, so you can't use it with `--if-guard`. Pass `proposed_at` to `--at` instead. If you previewed a cancellation, pass the `guard` with `--clear`.
- If the schedule or the next run override has changed since the preview, reveil returns `state_changed` without making the change. Start again with `--dry-run`.
- If there's no override to cancel, `--clear --dry-run` returns `invalid_arguments`.

`--after` and `--at` accept an optional `--reason`. Manual changes don't require the `reschedule` permission and aren't subject to the minimum or maximum delay. `task list` shows the reason for the change.

In `reveil ui`, **In 30m**, **In 1h**, and **In 1d** set the next run to 30 minutes, one hour, or 24 hours after you open the confirmation dialog. They don't add time to the current scheduled run. For example, choosing **In 30m** at 10:00 moves an 18:00 run up to 10:30. Waiting to confirm doesn't shift that time.

The dialog shows the old and new times, how much earlier or later the run will be, the first three regular occurrences that would be skipped, and whether there are more. Enter a **Reason** if needed, then select **Set next run** to confirm. **Keep schedule** closes the dialog without making a change. **Restore schedule** cancels the one-time override and returns to the regular schedule.

While a manual override is in place, it takes precedence over any `next_run` that an active omp run reports later. reveil keeps the run result unchanged and records why it ignored `next_run` in the events shown by `reveil show RUN_ID`.

Disabling or deleting the task, or changing its `timezone`, `dtstart`, or `rrule`, cancels the override. If the override time passes while the daemon is stopped, the daemon records that occurrence as `missed` on restart before accepting a new `next_run`. It does not run the missed occurrence.

## Let omp set the next run time

Set `reschedule = true` and explain when to reschedule in the `prompt`. For example: "If the only remaining versions were released less than 24 hours ago, check again when a version meets the age requirement." reveil adds instructions for writing the report.

```json
{
  "outcome": "no_changes",
  "summary": "The candidate update was released 18 hours ago, so I skipped it this time.",
  "artifacts": [],
  "next_run": {"after": "6h", "reason": "Check again 24 hours after release"}
}
```

`after` is measured from when reveil reads the report. If the delay falls outside the allowed range, reveil clamps it to `reschedule_min` or `reschedule_max`. Only `success` and `no_changes` runs of enabled tasks can set the next run time. reveil ignores invalid requests and requests from [runs that were pulled forward](budgets-and-usage.md#pull-runs-forward) without changing the run result. It records the reason in the events shown by `show RUN_ID`.

reveil also cancels an override set by omp if the run that requested it later needs human action or fails, if you disable `reschedule`, or if the requested delay exceeds the new `reschedule_max`.
