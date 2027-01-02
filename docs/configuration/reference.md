# Configuration reference

This page lists all the fields you can set in `config.toml` and `tasks/*.toml`. See [Configuration](../configuration.md) for file layout and precedence.

## `[settings]`

Put these settings in `config.toml`. They apply to all tasks.

| Key | Default | Description |
| --- | --- | --- |
| `tern_session` | `"reveil"` | Tern session for run tabs. reveil creates it if needed |
| `worker_id` | None | [Machine](../fleet.md) identifier. Up to 32 characters, starting with a lowercase ASCII letter and using only lowercase ASCII letters, digits, and `-`. `status` and `fleet` are reserved |
| `worker_name` | None | Display name in the Widget Bar. Up to 64 characters, with no control characters and at least one non-whitespace character. Defaults to `worker_id`, or `Reveil` if neither is set |
| `max_concurrent` | `2` | Maximum concurrent runs across all tasks. At least 1 |
| `max_preflight_concurrent` | `2` | Maximum concurrent preflight checks that can run ahead of and separately from run slots. At least 0. Set to `0` to disable |
| `resource_limits` | `{}` | [Concurrency limit per resource](../scheduling/concurrency.md). Each value must be at least 1 |

## Fields specific to `[tasks.<key>]`

Set these fields only in `[tasks.<key>]`. Task keys must be unique across all files and use only ASCII letters, digits, `.`, `_`, and `-`. Quote a key that contains a dot, as in `[tasks."deps.api"]`. Renaming a task key creates a separate task. Changing only `description` does not split the history.

| Key | Default | Description |
| --- | --- | --- |
| `prompt` | Required | Non-empty instructions. Multiline TOML strings are supported |
| `rrule` | Required unless polling | A single recurrence rule without the `RRULE:` prefix. Set together with `dtstart` |
| `dtstart` | Required unless polling | Reference date and time in `timezone`, in `YYYY-MM-DDTHH:MM:SS` format |
| `poll_interval` | Off | [Check for work](../scheduling/index.md#poll-for-work) after this interval, at least `"1m"`. Requires `probe` or a `preflight` without `resources`, and `max_preflight_concurrent` above zero |
| `enabled` | `false` | Enable scheduled runs and automatic polling |
| `description` | Empty string | Description shown in lists and completion suggestions |

## Fields shared by `[defaults]` and `[tasks.<key>]`

You can set these fields in either `[defaults]` or `[tasks.<key>]`. Specify durations as strings such as `"10m"` or `"2h"`, or as positive integers in seconds.

| Key | Default | Description |
| --- | --- | --- |
| `repo` | Required | Absolute repository path or a path starting with `~/` |
| `base_branch` | Required | Branch to start work from. reveil does not guess `main` or any other branch |
| `base_remote` | `"origin"` | Remote to fetch from |
| `timezone` | `"Asia/Tokyo"` | IANA time zone for the [schedule](../scheduling/index.md) |
| `max_start_delay` | None | [How long a run can wait in the queue](../scheduling/index.md#queue-start-deadline) after its scheduled or overridden start time |
| `timeout` | `"2h"` | [Time limit](../runs/index.md#timeout) for early checks, setup, and execution, excluding queue waits |
| `max_unchecked` | None | How long to wait after the [last successful task check](../scheduling/index.md#when-a-task-was-last-checked) before notifying |
| `model` | omp configuration | Main model. Use `provider/model` format for usage-based decisions |
| `thinking` | omp configuration | `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `persistent`, or `auto` |
| `advisor_model` | omp configuration | Advisor model. You can also set a reasoning level, as in `provider/model:high` |
| `advisor_enabled` | omp configuration | `true` enables advisor reviews. `false` disables them and excludes the advisor from usage-based pull-forward decisions |
| `advisor_review_mode` | omp configuration | `"turn"` counts each main-agent turn, including tool calls. `"agent-end"` counts only final responses |
| `advisor_review_interval` | omp configuration | Review every Nth eligible update within the same omp session. Integer from `1` to `9007199254740991` |
| `advisor_sync_backlog` | omp configuration | `"off"` never waits. `"1"`, `"3"` and `"5"` wait up to 30 seconds when pending reviews reach that count. `"strict"` waits for scheduled reviews without an omp time limit |
| `fallback_chains` | omp configuration | Map of omp fallbacks by model or wildcard, for example `{ "openai-codex/*" = ["anthropic/claude-opus-5-5:high"] }` |
| `resources` | `[]` | Array of resource names. A run uses one slot from each resource |
| `probe` | `[]` | [Preflight checks](../scheduling/preflight.md) before acquiring a run slot and any `resources` |
| `preflight` | `[]` | Preflight checks before worktree creation. Tasks without `resources` use an early preflight slot; tasks with `resources` run these checks after acquiring their slots |
| `worktree_preflight` | `[]` | Preflight checks after worktree creation |
| `sources` | `[]` | Array of globs for [files to check for changes](../scheduling/preflight.md#run-only-when-matching-files-change). An empty array skips the check |
| `inputs` | `[]` | Array of paths to [external files that trigger a recheck when changed](../scheduling/preflight.md#reevaluate-when-external-files-change) |
| `budget` | None | [Per-task cost budget](../scheduling/budgets-and-usage.md#per-task-cost-budgets). Set `daily_usd`, `weekly_usd`, or both |
| `reschedule` | `false` | Allow omp to [change the next run time](../scheduling/index.md#let-omp-set-the-next-run-time) |
| `reschedule_min` / `reschedule_max` | `"15m"` / `"7d"` | Minimum and maximum delay omp can specify for the next run |
| `follow_up` | `false` | Allow omp to [schedule a follow-up](../scheduling/continuity.md#schedule-a-follow-up) without changing the regular schedule |
| `loop_limit` | `1` | [Repeat after `success`](../scheduling/index.md#repeat-after-success). Total runs per loop, including the first: `1` to `4294967295`, or `"unlimited"` |
| `usage_defer` / `pull` | Both `true` | Independently allow `[usage]` to [defer runs or pull them forward](../scheduling/budgets-and-usage.md#defer-or-pull-runs-forward-based-on-usage) |
| `auto_clear_merged_pr` | `false` | [Unlock the task after its PR merges](../runs/recovery.md#automatically-release-the-lock-after-a-merge) |
| `workers` | `[]` | Ordered machine IDs for [automatic placement](../delegation.md#where-a-run-executes). An empty list runs the task locally |
| `reclaim_checks` | `[]` | Commands that [look for work a delegated run published](../delegation.md#check-for-published-work) before the origin starts it over |

### Advisor reviews

Set each option independently. Setting a model or a review interval does not enable the advisor. For example, review every fifth turn by default, wait for a final review on one task and skip reviews on another:

```toml
[defaults]
advisor_enabled = true
advisor_review_mode = "turn"
advisor_review_interval = 5
advisor_sync_backlog = "off"

[tasks.release]
advisor_review_mode = "agent-end"
advisor_review_interval = 1
advisor_sync_backlog = "strict"

[tasks.report]
advisor_enabled = false
```

These are excerpts. Keep each task's prompt and schedule. omp includes skipped updates in the next review. A new run starts a new session, so an interval of `5` does not mean every fifth scheduled run. Use `1` with `"agent-end"` to review each final response. The run's `timeout` still applies while waiting.

If a user or project `WATCHDOG.yml` or `WATCHDOG.yaml` defines named advisors, each uses its own review mode and interval, not these two task settings. Named advisors inherit `advisor_sync_backlog` unless they set their own `syncBacklog`.

## `[usage]`

To defer or pull forward runs based on `omp usage --json`, set `[usage]` and `[usage.windows."<provider>/<windowId>"]` in `config.toml`. See [Deferring and pulling forward runs based on usage](../scheduling/budgets-and-usage.md#defer-or-pull-runs-forward-based-on-usage) for all fields.

## `[worker]` and `[delegation]`

To execute runs that another machine schedules, set `[worker]` in this machine's `config.toml`. On the origin, set `placement` under `[delegation]` to `"preferred"` (the default) for list order or `"load"` to compare machine load. See [Run tasks on another machine](../delegation.md) for all fields.

## Unsupported options and precautions

reveil does not support `prompt_file`, cron, arbitrary omp arguments, switching authentication profiles, or settings that bypass approval. Do not include credentials in prompts because prompts are saved in run records.
