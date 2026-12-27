# Cost budgets and usage adjustments

You can set daily and weekly cost limits for each task and let reveil adjust the schedule based on model provider usage.

## Per-task cost budgets

Specify positive amounts in US dollars under `[defaults]` or on the task. You can set either a daily or a weekly limit, or both. A task's `budget` replaces the entire default `budget`.

```toml
budget = { daily_usd = 5, weekly_usd = 20 }
```

To check a budget, reveil rounds each request's cost to the nearest 0.000000001 US dollars before adding the costs together. For example, ten $0.10 requests reach a $1 limit. The totals follow the task's `timezone`. Daily totals reset at midnight, and weekly totals reset at midnight on Monday.

When a limit is reached, reveil sends one notification per limit per period. Until spending is below both limits, reveil marks regular runs and runs with an overridden next time `skipped`, stops pulling runs forward, and leaves follow-up checks waiting until their deadlines. It does not make up skipped regular runs later.

Budgets stop new automatic runs but don't interrupt runs already in progress. You can still use `run` and `resume` manually, and their costs count toward the budget. reveil uses the costs it can read from conversation records, so a budget does not guarantee a cap on your actual bill.

In `reveil --json status`, check `budgets.<task key>` for `limits`, `spent`, and `state`. `checking` means totals are pending, `available` means the task is within budget, and `exceeded` means it has reached a limit. If `spent.incomplete` is `true`, some prices may be unknown or conversations may be missing, so the amount is a lower bound. In Tern, see **Task budgets**. To inspect skipped runs, use `reveil --json history --reason budget_exceeded`.

## Defer or pull runs forward based on usage

Add `[usage]` to `config.toml` to let the daemon adjust run times using the remaining quota and reset times reported by `omp usage --json`. Without this section, the daemon leaves run times unchanged.

```toml
[usage]
command = ["omp", "usage", "--json"]
refresh = "5m"
defer_margin = "5m"
pull_lookahead = "5h"
advisor_provider = "openai-codex"

[usage.windows."anthropic/5h"]
defer_below = 15
pull_within = "2h"
pull_min_remaining = 30
pull_floor = 50

[usage.windows."anthropic/7d"]
defer_below = 10
pull_within = "24h"
pull_min_remaining = 30
```

The values above are the defaults for `command`, `refresh`, `defer_margin`, and `pull_lookahead`. `refresh` must be at least one minute. `advisor_provider` is optional and is used for these checks only when `advisor_model` is unset. It does not change omp's model settings. With `advisor_enabled = false`, reveil ignores both `advisor_provider` and `advisor_model` when deciding whether to pull a run forward.

Specify at least one `<provider>/<scope.windowId>` under `windows`. All percentages are **percent remaining** (0 to 100), not percent used. reveil matches provider names against the part of `model` and `advisor_model` before the `/`. If the main `model` is unset, reveil does not infer a provider from omp's normal settings to decide whether to defer a run.

reveil ignores unconfigured windows, model-specific limits, and limits without reset times. If it can't read usage or the result is older than three times `refresh`, it does not defer or pull forward any new runs. Check `usage.error` in `reveil --json status` for errors.

### Defer runs

When a scheduled run is about to start, reveil marks it `skipped` if every account for the main model has at least one window below `defer_below`. It finds the earliest time when all low windows on any one account will have reset, adds `defer_margin`, and sets that as the [next run time](index.md#reschedule-the-next-run). `task list` shows the reason, which starts with `usage:`. To cancel the override, use `task reschedule TASK --clear`.

If you set the next run time with `reveil task reschedule` while a run is queued, reveil still marks the queued run `skipped` if it meets the deferral conditions. It leaves the manually selected next run time unchanged.

Low remaining quota for the advisor alone does not trigger deferral. reveil also does not defer manual `run` requests or tasks with `usage_defer = false`.

### Pull runs forward

If a window resets within `pull_within` and has at least `pull_min_remaining` percent remaining, reveil can run tasks whose next occurrence is within `pull_lookahead` ahead of schedule. Set `pull_within` and `pull_min_remaining` together.

- For each provider used by the main model or advisor that appears in the report, reveil needs an account where no window is below `defer_below` and every `pull_floor` is met. If a provider is missing from the report, reveil excludes it from the check if it has no `pull_floor`; otherwise it does not pull the run forward.
- reveil also does not pull a run forward if a window with a configured `pull_floor` is missing from the report. In the example above, a run won't start early if the five-hour window has less than 50% remaining, even if the seven-day window has room.
- reveil considers enabled tasks in order of their next scheduled time. It starts a run early only if there is room under both the global limit and the required resource limits after accounting for active and queued runs. It pulls each task forward at most once per window and reset time.
- If the main model has low remaining quota before the run starts, reveil marks only the early run `skipped`. The next scheduled time stays unchanged.

If the early run **reaches the stage where reveil sends instructions to omp**, reveil marks the first regular occurrence within `pull_lookahead` as `skipped`. The event says `occurrence covered by an early run`, and the summary includes the early run's ID. If the early run ends during preflight, reveil keeps the regular occurrence. If that occurrence comes due while the early run is still being prepared, reveil treats it as an overlapping run of the same task.

If the daemon restarts during launch or the origin takes work back from a worker, a replacement early run can cover only the original scheduled time. If that time has arrived, has changed, or is missing from older run records, reveil doesn't queue another early run. Check `reveil show RUN_ID` on the original run for the reason. A retry never skips a later occurrence in its place.

Pulling a run forward does not change the RRULE or replace an existing next run override. reveil ignores `next_run` in an early run's report. Set `pull = false` for tasks where omp sets the next run time or where runs should never start ahead of schedule.
