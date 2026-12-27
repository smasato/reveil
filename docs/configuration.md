# Configuration

The default configuration file is `~/.config/reveil/config.toml`. reveil does not look for configuration in repositories. If you split your configuration across files, use the directory that contains `config.toml` as the base. See [Storage paths and data compatibility](directories.md) to change the default paths.

## File layout and precedence

| File | Contents |
| --- | --- |
| `config.toml` | Global `[settings]` and `[usage]`, shared `[defaults]`, and per-task `[tasks.<key>]` tables |
| `tasks/*.toml` | File-local `[defaults]`, a shared `[prompt]`, and per-task `[tasks.<key>]` tables |
| `snippets/*.md` | Text you can include in multiple prompts |

For the same key, reveil uses the first value it finds in this order: the task's own value, the task file's defaults, the main configuration's defaults, and the built-in defaults. Arrays replace inherited arrays rather than merging with them. To clear an inherited array, set it to `[]`.

See the [Configuration reference](configuration/reference.md) for all settings and [Task files and snippets](configuration/tasks-and-snippets.md) for how to split configuration across files and reuse snippets.

## Validation and editing

```sh
reveil config check
reveil config show
reveil --json config show
reveil config set settings max_concurrent 4
reveil task set readme-check timeout 15m
reveil task set readme-check loop_limit 3
reveil task set readme-check advisor_enabled true advisor_review_mode agent-end advisor_review_interval 1 advisor_sync_backlog strict
reveil task set readme-check rrule "FREQ=WEEKLY;BYDAY=MO" dtstart "2026-01-05T10:00:00"
```

`config show` displays the original contents of the main configuration, task files, and snippets. `--json config show` and `task show TASK` display the effective configuration with defaults applied and snippets expanded.

### Preview the impact of changes

You can see how an edit would change effective values and schedules before writing it. None of these three commands writes to the configuration or reloads the daemon.

```sh
reveil --json task set docs-review timeout 15m --dry-run
reveil --json config diff --against ./candidate/config.toml
reveil --json config affected --snippet read-only
```

`task set` accepts multiple `FIELD VALUE` pairs. It validates them together and saves them in one write. If any pair is invalid, nothing changes. With `--json`, the result contains `field` and `value` for a single field or a `changes` list for multiple fields. To pass a value that starts with `-`, put flags such as `--dry-run` first and insert `--` before the task key.

`task set --dry-run` validates the change just as it would when saving. `file_changed` indicates whether the file contents would change; `changed` indicates whether the effective value would change. `config diff` treats the current configuration as `before` and the comparison file as `after`. It reads the `tasks/` and `snippets/` directories next to each configuration file.

Both commands return differences in `settings` and `tasks`, changes to the next scheduled times in `next_runs`, and saved next-run overrides that would be dropped, along with their reasons, in `lost_overrides`. Even overrides whose scheduled time has passed appear in `lost_overrides` if the configuration change would discard them.

`lost_context` lists only tasks that would lose task memory, follow-ups, or a held PR record. In this example, disabling `docs-review` would cancel the `pr-123-ci` follow-up but keep the task memory.

```json
{"lost_context": [{"task": "docs-review", "memory": false, "follow_up_keys": ["pr-123-ci"], "held_pr": null}]}
```

`memory` indicates whether deleting the task would discard its task memory. The output does not show the memory itself. `held_pr` is the URL of the PR whose record would be lost if the task were deleted. reveil does not close the PR. In JSON, `lost_context` is `[]` if nothing would be lost, or `null` if reveil could not read the saved state. Plain-text output shows `unavailable` when the read fails.

See [Task files and snippets](configuration/tasks-and-snippets.md#find-tasks-that-use-a-snippet) for how to use `config affected`. Use [`reveil simulate`](cli/analytics.md#estimate-the-impact-of-configuration-changes) to estimate changes in run counts or cost.

### Trace inherited values and prompt assembly

If a setting is not taking effect as expected, use `--explain` to see each field's effective value and where it came from. In the [Task files and snippets](configuration/tasks-and-snippets.md) example, `timeout` comes from `[defaults]` in `tasks/review.toml`, while `sources` comes from the task itself.

```sh
reveil task show docs-review --explain
reveil --json task show docs-review --explain
```

`SOURCE` shows the file name, line number, and configuration scope. If no file sets the value, it shows `built-in` or `omp defaults`. After the table, the output lists the `header`, body, `footer`, and the source of each `include` in order, then shows the expanded prompt. This command needs neither the daemon nor run history.

### Add, update, and remove tasks

Run this example from the target repository root to add a disabled task to `tasks/checks.toml`. Omit `--file` to add it to the main configuration.

```sh
reveil task add weekly-check --file checks \
  --repo "$PWD" --base-branch main \
  --prompt "Summarize the test instructions in README.md." \
  --rrule "FREQ=WEEKLY;BYDAY=FR" --dtstart "2026-01-02T17:00:00"
```

`task set`, `task enable`, `task disable`, and `task remove` update the file that defines the task. `reveil task remove TASK` asks for confirmation before deleting the task from the configuration and leaves its history intact. Non-interactive removal requires `--yes`.

`config set` and `task set` preserve comments and validate all files together before writing. Pass `""` for `model`, `thinking`, `max_start_delay`, `max_unchecked`, `loop_limit`, `advisor_enabled`, `advisor_review_mode`, `advisor_review_interval`, or `advisor_sync_backlog` to remove an override and restore inheritance. See [Repeat after success](scheduling/index.md#repeat-after-success) and [Advisor reviews](configuration/reference.md#advisor-reviews) for examples.

Edit the TOML directly for `[usage]`, `resource_limits`, `resources`, `advisor_model`, `fallback_chains`, each preflight stage, `sources`, `inputs`, `budget`, `usage_defer`, `pull`, and `auto_clear_merged_pr`.

For a task with a suitable detector, choose one of these edits to change [how it starts](scheduling/index.md#poll-for-work). Clearing a schedule also clears its one-time override.

```sh
# Keep the existing schedule and also check every five minutes.
reveil task set readme-check poll_interval 5m
# Switch to polling only.
reveil task set readme-check poll_interval 5m rrule "" dtstart ""
# Switch to a daily schedule without polling.
reveil task set readme-check poll_interval "" rrule FREQ=DAILY dtstart 2026-01-01T09:00:00
```

## Reloading and error handling

The daemon reloads the configuration when files change, including when they are added or removed. A typo, wrong value type, or invalid schedule inside `[tasks.TASK]` stops only that task. The `task_config_errors` field in `status` shows the task name and reason. Fix the configuration and the task resumes on reload. While the task has a configuration error, reveil does not treat it as deleted or discard its saved task memory or follow-ups.

TOML syntax errors, duplicate task keys, and errors in shared settings invalidate the entire configuration. At startup, the daemon rejects it. If the daemon is already running, it reports the reason in `config_error` and stops starting new runs. `config check` and validation before writes also reject errors in individual tasks. `config edit` validates after saving, so run `config check` again after making corrections. If you distribute configuration with a tool such as chezmoi, edit the managed source rather than the deployed copy.
