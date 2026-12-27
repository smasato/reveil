# Preflight checks and change detection

Before starting omp, you can use shell commands and file diffs to check whether a run can start and whether there is work to do.

To run these checks independently of the schedule, [poll for work](index.md#poll-for-work). The exit-code table below describes ordinary runs. In a poll, exit `11` means wait for another check instead of starting omp. Poll detectors receive `REVEIL_TRIGGER=poll`, including when testing them with `reveil task check TASK`. A manual check uses a free preflight slot and has a total deadline of 110 seconds or the task timeout, whichever is shorter.

## Check stages and dedicated slots

| Setting | Where and when it runs | Limit per command | Log in the run directory |
| --- | --- | --- | --- |
| `probe` | In `repo`, in a dedicated preflight slot before acquiring a run slot and `resources` | 60 seconds | `probe.log` |
| `preflight` | In `repo`, in a dedicated preflight slot if `resources` is empty, or after acquiring `resources` otherwise | 60 seconds | `preflight.log` |
| `worktree_preflight` | In the new worktree, after the `wt` hooks finish and before creating a tab | 5 minutes | `worktree-preflight.log` |

When `settings.max_preflight_concurrent` is at least 1 (the default is `2`), eligible checks run first in dedicated preflight slots, whether or not a run slot (`max_concurrent`) is free. Eligible checks include `probe`, `preflight` for tasks that do not declare `resources`, and `sources` comparisons for tasks with no later checks. Set `max_preflight_concurrent = 0` to disable dedicated slots and run these checks together after acquiring a run slot and `resources`.

For example, if you only need a shared browser when there are updates to consider, check for updates separately from checking the browser:

```toml
resources = ["browser"]
probe = ["$HOME/.config/reveil/bin/find-updates"]
preflight = ["$HOME/.config/reveil/bin/check-browser"]
```

If `find-updates` returns `10`, the run ends without acquiring a run slot or the browser. If the check passes, the run stays queued until both a run slot and `browser` are available, then runs `check-browser` at startup.

- **Freshness while queued.** reveil does not repeat a `probe` or a `preflight` without `resources` at startup if it passed in a dedicated slot, even after a long wait in the queue. The result can go stale while the run waits. Put operations that use shared resources, or conditions you want to recheck just before work begins, in `preflight` on a task that declares `resources`, or in `worktree_preflight`.
- **Early `sources` comparisons and refetching.** If a `sources` comparison passes in a dedicated slot, reveil reuses the fetched base commit at startup if it was fetched within the last 60 seconds. Otherwise it fetches again. Either way, reveil finalizes candidate selection and the `sources` comparison against the base commit it actually uses to create the worktree.
- **Repository locking and time limits.** For a given repository, reveil never runs `probe`, `preflight`, and its own fetch concurrently. A dedicated slot tries to acquire the repository lock without waiting. If another run holds the lock, it moves on to an available repository. If early checks as a whole exceed `timeout` or the start deadline, reveil marks the run `skipped` without locking the task.

`probe` and `preflight` run in the original checkout. To check the latest remote contents, use `worktree_preflight`, for example `worktree_preflight = ["test -f README.md || exit 10"]`.

reveil runs each command in order with `/bin/sh -c` in the daemon's environment. `worktree_preflight` does not hold the repository lock, so do not fetch the base branch from it.

## Exit codes and environment variables

| Exit code | Effect on the run |
| --- | --- |
| `0` | Continue to the next check |
| `10` | No work to do. Skip the remaining checks and omp, and record `no_changes` without sending a notification |
| `11` | Inconclusive. Continue with the remaining checks. If they all pass, start omp even if the key or `sources` are unchanged |
| Other code or timeout | Skip the remaining checks and omp, and record `skipped`. Include the failed command and the end of its output in `summary`, and send a notification |

A run that ends during checks does not block future runs of the same task. reveil cleans up any worktree it already created. Checks run on scheduled runs, manual `run` invocations, and follow-ups. They do not run on `resume` or when you continue in a tab.

If an external API cannot provide the items to check and you want omp to decide what to do, use `exit 11`. If a later check returns `10` or an error, the run stops with that result. If an existing check used `11` as an error and should still stop the run, change it to another code such as `1`.

The following environment variables are available at every check stage. A variable is unset if the information does not apply.

| Environment variable | Contents |
| --- | --- |
| `REVEIL_RUN_ID` / `REVEIL_TASK_ID` | The current run ID and task key |
| `REVEIL_TRIGGER` | One of `regular`, `manual`, `rescheduled`, `poll` (including `task check`), `pulled_forward`, `follow_up`, or `loop` (a repeat after `success`) |
| `REVEIL_FOLLOW_UP_KEY` / `REVEIL_FOLLOW_UP_REF` | The follow-up key and, if specified, its reference |
| `REVEIL_MEMORY_PATH` | If the task has memory, the path to a JSON file with the contents of `task memory show` at startup. reveil does not pass memory written [before the task's execution settings changed](continuity.md#leave-a-decision-for-the-next-run) |
| `REVEIL_PREFLIGHT_KEY` | The path where the check writes a key for comparison |
| `REVEIL_CANDIDATES` | The path where the check writes a JSON array of candidates to investigate individually |

## Record findings for each candidate

If you only investigate part of a list each time, give each candidate its own `key` and a `fingerprint` that changes whenever the candidate needs another look. Do not use one key for the entire list. In this example, the check writes two entries to `$REVEIL_CANDIDATES` and exits with `0`:

```json
[
  {"key":"src/a.ts","fingerprint":"v3"},
  {"key":"src/b.ts","fingerprint":"v1"}
]
```

The UTF-8 array can contain up to 64 KiB and 512 entries. Each `key` must be unique within the list. Both strings must be 1 to 256 bytes long, with no leading or trailing whitespace or control characters. For example, if the decision depends on both the contents of a file and its CI results, include both in the `fingerprint`.

reveil writes only uninvestigated candidates to `pending-candidates.json`, in their original order, and tells omp where to find the file. The check log includes candidates you have already investigated. In `result.json` with an outcome of `success` or `no_changes`, omp reports only the candidates it reached a decision on.

```json
{
  "outcome": "no_changes",
  "summary": "a.ts does not need changes. b.ts has not been investigated.",
  "artifacts": [],
  "candidates": [
    {"key":"src/a.ts","decision":"The caller already validates the input limit","recheck_after":"7d"}
  ]
}
```

In this example, `b.ts` remains on the list for the next run. `a.ts` becomes eligible again when its contents change or 7 days pass. `decision` is a single line of 1 to 1,024 bytes that includes the reason. `recheck_after` ranges from `1s` to `30d`. An error such as a duplicate key or a key absent from the current list makes reveil discard the entire `candidates` array, but it still saves the run result.

- If the list is `[]` or every candidate has already been investigated, reveil records `no_changes` without starting omp. If you configure only `probe` and do not use `sources`, reveil can compare candidates before acquiring resources. If there are later checks, it compares candidates after those checks pass.
- Without a candidate list, reveil falls back to comparing the key or `sources` as usual. A candidate list takes precedence over the key for the whole list. An unreadable or malformed list is inconclusive; it does not mean there is no work to do.
- reveil reevaluates candidates when the execution settings or `inputs` change. If you also set `sources`, reveil uses the work's base commit in the comparison. Manual runs and runs scheduled by a change to the next run also receive candidates that have already been investigated. Follow-ups do not use the list to narrow the work.
- To see which candidates reveil passed to this run and how many decisions it reused, find the `preflight candidates selected` event in `reveil --json show RUN_ID --events-only`. The fields are `data.pending_candidates` and `data.reused`.

## Skip omp when nothing has changed since the last run

For example, a check can list available dependency updates and leave it to omp to decide whether to adopt them. Write a key representing the candidates to the file at `REVEIL_PREFLIGHT_KEY`, then exit with `0`.

```sh
printf '%s\n' 'pino 10.4.0>10.4.1' > "$REVEIL_PREFLIGHT_KEY"
```

After all the checks pass, reveil compares the current run with the most recent run of the same task that recorded a key. If that run ended with `no_changes` and **both the key and the execution settings match**, reveil reuses the previous conclusion without starting omp. If the number of days elapsed affects whether an update should be adopted, account for that in the key too.

reveil compares the expanded prompt, model and reasoning level, advisor, repository and base, checks at each stage, `sources`, time limits, the scope of changes omp can make to the next run, and the `follow_up` settings. Changes to snippet contents trigger reevaluation. Changes only to the description or schedule do not.

reveil uses the last value written. An empty or whitespace-only value means there is no key. A key that is not valid UTF-8 or that exceeds 64 KiB (65,536 bytes), including newlines, is inconclusive. reveil does not fall back to `sources` alone in that case. To see when a comparison was inconclusive, use `history --reason preflight_inconclusive`. The next comparison does not use decisions from before that inconclusive result either.

Manual `run` invocations, runs scheduled by a change to the next run, and follow-ups recheck even if the key matches. Runs that were pulled forward use the usual comparison.

## Reevaluate when external files change

If your checks use scripts or configuration files outside the repository, list their paths in `inputs`.

```toml
preflight = ["$HOME/.config/reveil/bin/check-deps"]
inputs = ["~/.config/reveil/bin/check-deps", "~/.config/reveil/deps.toml"]
```

`inputs` is an array of absolute paths or paths starting with `~/`. reveil does not expand globs. A change to a path or its contents triggers reevaluation even if the key or `sources` match the last run. Creating or deleting a file also counts as a change. An unreadable file, a directory, or file contents that change during a check make the result inconclusive.

`inputs` alone does not let reveil skip starting omp. Combine it with a candidate list, a key, or `sources`. Changing `inputs` does not remove task memory, follow-ups, or an override for the next run.

## Run only when matching files change

For tasks that can make decisions based on repository contents alone, set `sources` in `[defaults]` or on the task. This example checks for consistency only when Rust code, dependency declarations, or the README change:

```toml
sources = ["src/**/*.rs", "Cargo.toml", "README.md"]
```

Use `/`-separated paths relative to the repository root. `*` does not cross directory boundaries, and `**/` matches zero or more directory levels. Absolute paths, `./`, and `../` are not allowed. To remove an inherited setting, use `sources = []`.

After `preflight`, reveil fetches and compares the previous base commit with the current one. If the last run that began preparation ended with `success` or `no_changes`, and neither the execution settings nor the matching files changed, reveil records `no_changes` without creating a worktree or a tab. Additions and deletions count as changes. A rename triggers a run if either the old or the new path matches.

- If reveil cannot establish that nothing changed, it runs as usual. This includes the first run, a run after a failure, or a run whose comparison commit is no longer available. If the current fetch itself fails, reveil does not run with stale contents.
- If you also use a key, the previous run must have ended with `no_changes` and the key must match. If you set `worktree_preflight`, reveil creates a worktree and finishes the checks before comparing, so it can use the last key written. If it skips starting omp, it cleans up the worktree.
- Manual `run` invocations, runs scheduled by a change to the next run, and follow-ups recheck even when there is no diff. A check that itself returns exit code 10 still stops the run.
- New releases, new issues, and time passing do not show up in Git diffs. For tasks that depend on those changes, use a preflight key that reflects external state.
