# Scripting and conditional operations

Use field selection, pagination, conditions, and waiting to query and operate reveil safely from scripts or agents. See the [CLI reference](index.md) for basic commands and the `--json` error format.

## Find runs that need attention

```sh
reveil --json attention
reveil --json show RUN_ID --events-only
reveil --json task list --summary
reveil --json task list --fields id,enabled,model,next_run
```

`attention` selects runs using the same criteria as **Needs action** in Tern. Each row includes `run_id`, `task_id`, `status`, `segment`, `summary`, and `artifacts`. `blocks_task` tells you whether the run blocks the task's next run, and `available_actions` lists the actions you can take. When the daemon is stopped, the command uses saved state and returns no available actions.

`category` is one of `needs_reply` (waiting for a reply or decision), `needs_recovery` (waiting for recovery from a failure or similar problem), `check_unavailable` (repeated PR check failures), `manual_review` (the PR needs manual review), `pr_closed` (closed without merging), or `unclassified` (not yet determined whether the run is waiting for a reply or a merge). `attention --all` also includes tracked runs marked `waiting_for_merge` or `released`.

Runs waiting for tool approval also use `needs_reply`. When approval details are available, `reveil --json attention` includes `approval` on the corresponding row, and `status` and `show` include it on the run. `tool` is the tool name, `target` is the identified operation, `requested_at` is when the extension received the request, and `pending` is the number of unanswered requests. If more than one request is pending, reveil shows the oldest.

Approval details include only allowlisted tool names and Git or GitHub operation names. Fields reveil cannot identify are `null`. reveil does not copy the full command, its arguments, or the approval dialog text. If details are unavailable, for example with an older extension, check the relevant Tern tab.

`task list --summary` returns `id`, `enabled`, `model`, `next_run`, `last_status`, and `source` for each task key, omitting prompts. Use `--fields` to select only the fields you need.

## Filter run events

`show RUN_ID` returns the run and all its events. If the events exceed the daemon's 4 MiB response limit, the CLI fetches them in batches. If you do not need the run snapshot, use `--events-only` with `--fields` to fetch less data.

```sh
reveil --json show RUN_ID --events-only --fields at,kind,reason,status
reveil --json show RUN_ID --events-only --page --limit 50 --fields at,kind,reason
reveil --json show RUN_ID --events-only --cursor CURSOR --limit 50 --fields at,kind,reason
```

- `--events-only` returns an array of events, oldest first. Use `--limit N` to keep the first N events. N must be at least 1.
- `--page` or `--cursor` returns `{"events": [...], "next_cursor": ...}`. The default page size is 20. Fetch more pages for the same run ID until `next_cursor` is `null`.
- `--fields` accepts the top-level event fields `version`, `kind`, `at`, `status`, `reason`, `run`, `window`, `remaining`, `resets_at`, `follow_up`, `fingerprint`, `due_at`, `source_run`, `base_sha`, and `data`. Fields absent from an event are `null`.
- `show` requires `--events-only` when you use `--limit`, `--page`, `--cursor`, or `--fields`.

## Filter history

```sh
reveil --json history --since 7d --status failed,timed_out --all --fields id,task_id,status,summary
reveil --json history TASK --time-field first_result_at --since 2026-11-01T00:00:00Z --until 2026-12-01T00:00:00Z
reveil --json history --reason preflight_unchanged --all
reveil --json history --needs-action --agent-started
```

- `--since` is inclusive and `--until` is exclusive. Specify an RFC 3339 timestamp or a duration measured back from now, such as `7d` or `90m`.
- `--time-field` selects the timestamp used for filtering and sorting newest first. The default is `created_at`. `finished_at` is when the latest segment ended. `first_result_at` is the timestamp of the first event that recorded an end to the run and does not change when a run resumes. Runs without the specified timestamp are excluded.
- `--status` selects runs in any of the listed states. `--reason` selects runs with an event of the specified `kind`. For example, `--reason pr_closed` still matches after the PR reopens. Use `--needs-action` for runs that currently need attention. `--agent-started` selects only runs that launched omp.
- By default, the command returns the 20 most recent matches as an array. Use `--limit N` to change the count. `--all` ignores `--limit` and fetches all matches.
- Use `--fields` to fetch only the fields you need. In addition to the fields on the run, you can select `first_result_at`, [`start_deadline`](../scheduling/index.md#queue-start-deadline), `auto_clear_candidate`, `pr_closed_unmerged`, and `pr_check`. When the daemon is stopped, the start deadline and all three PR monitoring fields are `null`. Empty or unknown field names return `invalid_arguments` even when no runs match.

To fetch a large history in batches, use `--page` instead of `--all`. The example shows the last page.

```sh
reveil --json history --page --limit 100 --fields id,status
```

```json
{"runs":[{"id":"01KEXAMPLE","status":"success"}],"next_cursor":null}
```

If `next_cursor` is a string, fetch the next page with the same options and pass that value to `--cursor`. To keep the time range fixed while paging, use absolute timestamps for `--since` and `--until`.

## Preview runs and apply conditions

`run --dry-run` checks the configuration, whether dispatch is suspended, and whether the task is locked. `would_enqueue: true` means the run can join the queue, not that it can start immediately. The command does not enqueue the run, perform checks before launch, or create a worktree.

To make sure a run uses the configuration you reviewed, first save the preview and check details such as the repository, base branch, and model.

```sh
preview=$(reveil --json run readme-check --dry-run) && printf '%s\n' "$preview"
```

When you decide to run the task, pass the saved `guard` in the same shell. This example uses `jq`. If you repeat `--dry-run` right before running the task, you will miss changes made after you reviewed the preview.

```sh
guard=$(printf '%s\n' "$preview" | jq -ce '.guard') &&
  reveil --json run readme-check --if-guard "$guard"
```

- If the configuration differs when the daemon receives the request, it returns `state_changed` and the changed fields without adding the run to the queue. **Run now** in `reveil ui` checks against the configuration in effect when you opened the confirmation dialog.
- After accepting a manual run, the daemon checks again before launch, even if you omitted `--if-guard`. If the configuration changes while the run is queued, the daemon marks it `cancelled`, releases the lock, and sends a notification. Check `summary` in `show RUN_ID` for the changed fields before running it again.

The check compares effective values such as the expanded prompt, checks before launch, base branch, `timeout`, resources, Tern session, the origin's `worker_id`, the ordered `workers` list, and `[delegation]` `placement`. It excludes the description, live machine load, and slot availability. It does not pin the commit at the tip of the branch or the contents of files listed in `inputs`.

In the preview, `preferred_workers` gives the configured order, `placement` gives the selection rule, and `workers` lists the machines you can choose. To require a particular machine, pass the same [`--worker`](../delegation.md#choose-the-machine-for-a-manual-run) when previewing and running the task.

For a [loop](../scheduling/index.md#repeat-after-success), pass `--loop` both when previewing and when running with `--if-guard`. The preview shows the total `loop_limit` for this request, and the guard checks that limit. Without `--loop` the preview shows `1`. The idempotency key and `wait` refer to the first run only.

To safely retry a `run` request that did not get a response, include `--idempotency-key` starting with the first request.

```sh
reveil --json run readme-check --idempotency-key deploy-20261222-1
```

- Requests with the same key return the original run. They do not create a new run after completion, after the daemon restarts, or after a configuration change. `replayed` is `true` when the request returns an existing run. Check `status` for its current state.
- Reusing a key with a different task, `--model`, `--thinking`, `--worker`, or `--loop` choice returns `invalid_arguments`. Use a new key to run the task again. Keys do not expire.
- Keys are shared across all tasks. Start with an ASCII letter or digit, followed by ASCII letters, digits, or the characters `-`, `_`, `.`, and `:`. The maximum length is 128 bytes.
- You can combine `--idempotency-key` with `--if-guard`. If the daemon rejects the request without creating a run, the key remains unused. You cannot use it with `--dry-run`.

You can also wait for a run and check its state before acting on it:

```sh
reveil --json wait RUN_ID --timeout 30m
reveil --json clear RUN_ID --if-status failed --if-segment 1
```

`interrupt`, `clear`, and `resume` accept `--if-status` and `--if-segment` separately or together. If the state at the time of the operation does not match the specified values, the daemon returns `state_changed` without acting. For example, `interrupt RUN_ID --if-status working` does not send `Esc` if the run is waiting for approval by the time of the check. Check the new state with `attention` or `show` before choosing an action again.

Omitting the conditions does not make an operation valid in a state that does not allow it. For example, attempting to `interrupt` a cancelled run again leaves its history status as `cancelled`.

## Override the model and thinking level for one run

Pass `--model` or `--thinking` to `run` to override that setting for one run. This leaves the configuration file unchanged. The next scheduled run and any follow-ups use the task's settings.

```sh
reveil run readme-check --thinking high --dry-run
reveil run readme-check --thinking high
```

- If you omit an option, reveil uses the task's effective value. Pass `""` to unset that value for the run and let omp use its own configuration.
- The `model` and `thinking` in `--dry-run` output reflect the overrides. A field left to omp appears as `omp default`, or `null` in `--json` output. The `guard` does not save these overrides. Pass the same `--model` and `--thinking` options when you run with `--if-guard`.
- The result affects task memory, the next scheduled run, and follow-ups just as it does for a normal manual run. reveil does not save decisions about `candidates`.
- The task's `fallback_chains` also apply to an overridden model. omp may switch to another model.
- `resume` continues the saved conversation without passing `--model` or `--thinking` to omp again.

If you append a suffix like `:high` to `--model`, reveil still passes the task's `thinking` value to omp if one is set. Use `--thinking` to specify the thinking level.

To see the overrides used, check `settings` on the first event from `reveil --json show RUN_ID --events-only`. If you specified the same values as the task's settings, reveil treats it as a normal manual run and omits `settings`.

## Wait for a run to finish

`wait` waits for shutdown processing to finish and returns the run record. The exit code is 0 for `success` or `no_changes`, 4 for `attention`, and 1 for other results. If the time limit (30 minutes by default) expires, the command returns `wait_timeout` and exits with code 124. This stops the wait, not the run.
