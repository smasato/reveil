# Run analytics, forecasts, and reports

These commands summarize past runs and costs, forecast schedules and load, simulate configuration changes, and produce daily and weekly reports. They all work while the daemon is stopped.

## Analyze run history and schedules

```sh
reveil --json insights --days 14 --group-by task --compare previous
reveil --json insights --days 30 --group-by model
reveil --json schedule --next 24h
reveil --json schedule --next 7d --group-by hour --estimate-load
```

`insights` groups runs by when they were created. `--days` accepts 1 to 365 days and defaults to 7. `runs` is the total number of recorded runs. `overall` includes run and success counts, failure rate, the share of runs that needed attention, average duration in seconds, and cost. `reasons` counts runs by reason, such as why they made no changes or were skipped. `--compare previous` returns the preceding period of the same length in `previous`.

`polling` counts automatic checks, positive detections (`work`), and resulting omp launches separately. `work_rate` is the fraction of checks that found work. The period covers UTC calendar days, including today. A launch counts on the day its poll found work. Manual checks do not count. The schedule forecast excludes future polls because their outcomes are unknown.

Breakdowns are available by task in `tasks`, by model in `models`, and by role in `roles` (`main`, `advisor`, `subagent`, `utility`). `--group-by task` keeps only the task breakdown. `--group-by model` keeps the model and role breakdowns. Rates range from 0 to 1. If a conversation is unreadable or pricing is unknown, a `cost_usd` marked `partial: true` is a lower bound based on known costs. Unknown amounts and rates are `null`.

`schedule` returns upcoming occurrences of enabled tasks in `occurrences`. `--next` accepts 1 second to 366 days and defaults to `24h`. `kind` is `regular` for the normal schedule, `manual` for a manual change, `agent` for a time set by omp, or `usage` for a usage-based deferral. `--group-by hour` or `--group-by day` returns `buckets` in the machine's local time instead of a list. Tasks whose schedules cannot be calculated are excluded from the totals and listed in `errors`.

`--estimate-load` estimates the launch rate and average runtime from up to the 50 most recent records per task over the last 30 days. For resumed runs, reveil adds the active time of each segment and excludes time spent waiting for human input. `load.tasks` shows the basis for the estimates. `follow_ups.pending` lists booked follow-ups separately from the regular schedule.

A busy schedule does not necessarily mean the slots will be full at the same time.

- `expected_secs` is the total number of slot-seconds expected from runs scheduled in that bucket. `slot_use` is the share of available slot capacity. If `unestimated` is present, the total covers only runs with estimates. If none could be estimated, the total is `null`.
- `expected_preparation_secs` is the portion of `expected_secs` used before omp launches. It includes runs that stop after a check. When `max_preflight_concurrent` is at least 1, preflight checks use dedicated slots (`forecast.preflight`) and consume neither run slots nor named resources. With `max_preflight_concurrent = 0`, they count toward run slot usage.
- `buckets[].forecast.slots.use` projects slot usage based on active runs, queued runs, follow-ups, and work that spans buckets. For example, a 30-minute run starting at 9:50 uses 10 minutes in the 9:00 bucket and 20 minutes in the 10:00 bucket. It uses slots in the 10:00 bucket even if nothing new is scheduled then.
- `forecast.preflight` and `forecast.resources` show active seconds, peak concurrent use, and time at capacity for preflight slots and individual resources. `forecast.waits.longest` lists up to five runs in descending order of wait time. `forecast.beyond` lists work that will not finish within the forecast period.

For tasks that do work before launch, `load.tasks` also shows `expected_probe_secs` for the check stage, `expected_stopped_secs` for runs that acquire a run slot but finish without launching omp, and `expected_worktree_secs` for worktree preparation. These measurements overlap. Use `expected_secs` for the total. Time spent waiting for slots or resources does not count as usage.

The forecast uses estimated launch rates and does not guarantee start times. It assumes runs execute on the scheduling machine. It does not predict which machine [automatic placement](../delegation.md#where-a-run-executes) will choose. `forecast.unknown` shows how many runs were left out of the estimates. `forecast.not_projected` lists factors the forecast cannot account for, such as future usage or someone releasing a lock.

## Estimate the impact of configuration changes

```sh
reveil --json simulate --against ./candidate/config.toml --next 7d
```

`simulate` compares the current configuration (`current`) with the proposed configuration (`candidate`) using the same time and history for both. It also reads `tasks/` and `snippets/` next to the candidate file. It does not change files or reservations or launch tasks. `--next` accepts 1 second to 366 days and defaults to `7d`.

`delta` subtracts the current values from the candidate values. Compare `expected_launches`, `expected_usd`, and `waiting_secs` for launch counts, costs, and wait times. `tasks` shows per-task differences and the basis for the estimates. `unknown` lists cases such as tasks with too little history or missing pricing.

`simulate` includes work before launch. If you move a check from `preflight` to `probe`, look at `expected_preparation_secs` and resource usage time separately. The forecast cannot account for time in the new stage until it has history for that stage.

Cost estimates use up to the 20 most recent launches. `null` means the estimate is unknown. If `unestimated` or `unpriced_launches` is present, totals cover only what reveil could estimate. `budget_usd` is the budget for the calendar days or weeks covered by the period, not the remaining balance after spending. Treat `over_budget` as an estimate. The simulation does not assume the budget will stop launches or lower costs.

## Daily and weekly reports

```sh
reveil report daily
reveil report weekly
reveil --json report daily --since 2026-12-01T00:00:00+09:00 --until 2026-12-02T00:00:00+09:00
reveil --json report weekly | jq '.cost.roles, .increased, .forecast.busiest'
```

The default output is Markdown in the machine's local time. `--json` returns times in UTC. Use RFC 3339 timestamps for `--since` (inclusive) and `--until` (exclusive). The period can be at most 31 days. By default, it ends now and starts 24 hours earlier for `daily` or 7 days earlier for `weekly`.

- `daily` counts each run once, at the time of its first result. Runs that first produced a result in an earlier period and resumed and finished in this one appear separately in `resumed`. Costs include only requests within the period.
- `weekly` selects runs by scheduled time and includes the full cost of each conversation. The report shows changes from the preceding period of the same length, tasks that cost more, costs for runs that made no changes, time spent waiting for attention, and projected congestion over the next 7 days.
- `attention` and `active` show the current state even when you specify a past period. Forecasts also start from the current time. Reports do not contact external services for the latest PR or CI status. If `cost.partial` is `true`, the reported cost is a lower bound based on known costs.
