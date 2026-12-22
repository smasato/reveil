# Task memory and follow-ups

omp can leave a handoff for the next run in the `memory` field of a `success` or `no_changes` [report](../runs/recovery.md#reports-and-cleanup). Use `follow_up` to check something again at a different time. Unlike [`next_run`](index.md#let-omp-set-the-next-run-time), it does not replace the regular schedule.

For example, if the goal is to open a PR, omp can report that it opened the PR and check only CI two hours later. On a task with scheduled runs enabled, allow follow-ups with `reveil task set TASK follow_up true`, then describe what to recheck in the `prompt`. If passing CI is part of the current run's completion criteria, do not report success while CI is still pending.

```json
{
  "outcome": "success",
  "summary": "Opened PR #123 to update dependencies.",
  "artifacts": ["https://github.com/OWNER/REPO/pull/123"],
  "memory": {
    "decision": "Stayed on v2 for compatibility.",
    "watch": ["https://github.com/OWNER/REPO/pull/123"],
    "next_check": "Check whether the requirements for migrating to v3 have changed"
  },
  "follow_up": {
    "after": "2h",
    "key": "pr-123-ci",
    "reason": "Check the CI results for PR #123",
    "ref": "https://github.com/OWNER/REPO/pull/123"
  }
}
```

## Leave a decision for the next run

You can use `memory` without changing any settings. Put the decision and its rationale in `decision`, an array of absolute HTTP(S) reference URLs in `watch`, and what to check next in `next_check`. At least one field must have content, and `memory` cannot exceed 4 KiB in total. `next_check` does not schedule a run on its own.

reveil saves one memory record per task. If a report omits `memory`, the previous record stays in place. For new runs, reveil passes memory to omp as context and tells it to check the current state. Memory is neither an instruction nor an approval. `resume` uses the original conversation.

Memory survives changes to [execution settings](preflight.md#skip-omp-when-nothing-has-changed-since-the-last-run) such as the prompt or model. If the current execution settings differ from those at the start of the run that wrote the memory, reveil passes it to omp with `task_changed: true` and tells omp to prioritize the current instructions. reveil does not pass that memory to preflight checks, so a decision made before the change cannot cause them to skip starting omp. If the task's purpose or repository changes and the old decision is no longer useful, remove it with `reveil task memory clear TASK`. Deleting the task clears its memory. Recreating it with the same ID does not restore the memory.

Only the run that saved the current memory and runs that started after it was saved can update it. For example, if run B saves memory and you resume an older run A, A's `memory` does not overwrite B's. After `reveil task memory clear TASK` deletes memory, no conversation that existed before the deletion can restore it, including the one that originally wrote it.

reveil still saves the run result and evaluates `follow_up` and `hold` under their own rules. In `reveil ui`, run details show **Task memory protected** under **Events**. In `reveil --json show RUN_ID`, that event has `data.memory_ignored` set to `stale`.

If you continue work in the same conversation, the memory and any unstarted follow-ups from that run stay in place while work is active or waiting for approval. reveil discards them if the resumed run ends in failure, with an unknown outcome, or with a `needs_attention` report. If the run is interrupted or times out, reveil keeps them until the daemon confirms that the run has stopped.

To clear only the memory you reviewed, use the `source_run` and `revision` returned by the first command as `RUN_ID` and `REVISION` in the second:

```sh
reveil --json task memory show TASK
reveil --json task memory clear TASK --if-source RUN_ID --if-revision REVISION
```

Always specify both conditions together. The `revision` changes even if the same conversation updates the memory. If the memory was updated or cleared after you read it, reveil returns `state_changed` without making changes. Read the latest record and try again. If you omit both conditions, reveil clears whichever record is current when the command runs.

In `reveil ui`, open the task details, find **Task memory** under **Context**, and select **Clear memory**. reveil clears the record only if the run ID and revision on the confirmation screen still match. If an older record has no revision, update the daemon and reload the record. Clearing memory does not delete scheduled follow-ups, past reports, full instructions, or conversations. Do not put credentials or secrets in memory.

## Carry over a held pull request

If you plan to continue work on the same PR later, for example after a release, add `hold` to a `success` or `no_changes` `result.json`. There is no need to extract the URL or commit from `summary`.

```json
{
  "outcome": "no_changes",
  "summary": "Will update the existing PR after the release.",
  "artifacts": [],
  "hold": {
    "pr": "https://github.com/OWNER/REPO/pull/123",
    "head": "0123456789abcdef0123456789abcdef01234567",
    "reason": "Waiting for release PR #456 to merge"
  }
}
```

`pr` is an HTTP(S) URL for the PR, at most 2048 bytes, with no credentials, query, or fragment. `head` is the full 40- or 64-digit commit ID. `reason` is one nonempty line of at most 240 characters.

`reveil --json task hold show TASK` returns the record with `source_run` and `updated_at`. If there is no record, it returns `null`. In Tern, the task details display the record under **Held pull request**.

reveil saves one record per task. If a report omits `hold`, the previous record stays in place. After resolving the hold, report the same URL, for example `"hold": {"resolved": "https://github.com/OWNER/REPO/pull/123"}`. Resuming an old conversation cannot overwrite a hold that a later run updated or resolved.

Changing the prompt or disabling the task does not clear the hold. reveil discards it if you delete the task or if the successful outcome of the run that recorded it is withdrawn. A hold does not grant permission, lock anything, or change the next scheduled time. Before continuing, check that the PR is open and that its repository and HEAD match the record.

## Schedule a follow-up

Each report can include one `follow_up`. You do not need `reschedule = true`.

| Field | What to specify |
| --- | --- |
| `after` | Time from when reveil reads the report. At least `15m` and less than `7d`. Values outside that range do not schedule a follow-up |
| `key` | A stable key for the same check. Start with an ASCII letter or digit. The remaining characters can be ASCII letters or digits, `-`, `_`, `.`, or `:`. At most 128 bytes |
| `reason` | What to check and why, on one line of at most 240 characters |
| `ref` | Optional absolute HTTP(S) reference URL. At most 2048 bytes |

If a task already has a valid reservation for the same key, reveil keeps the earlier reservation. A follow-up can schedule another follow-up only under the same key. Up to three runs are allowed, including the first follow-up, and the reservation expires seven days after the original request. After expiry, a regular run can schedule a new follow-up under the same key. A follow-up cannot change `next_run`. A run that was [pulled forward](budgets-and-usage.md#pull-runs-forward) cannot schedule a follow-up either.

A follow-up starts a new run. If its scheduled time passes while the daemon is down, an unstarted reservation can still run after restart if it has not expired. It waits until its deadline if a human-set next run is still pending, the same task is locked, no run slot is available, or a usage limit prevents it from starting. A follow-up never automatically resumes work waiting for approval.

In `reveil ui`, **Pending follow-ups** appears in Overview and under **Schedule** in the task details. It shows the request reason (**Requested because**) separately from why the follow-up is currently waiting (**Current wait**). You can see how much time remains before expiry and open the run that scheduled the follow-up or the run blocking it. The task details show the wait reason only if it matches the reservation ID in the latest state.

To cancel a follow-up, select **Cancel follow-up** under **Schedule** or pass the **Reservation ID** shown in the CLI list:

```sh
reveil task follow-up list TASK
reveil task follow-up cancel TASK KEY --if-reservation ID
```

You can reuse a key, but every reservation gets a new ID. The UI and the CLI with `--if-reservation` return `state_changed` if the reservation you reviewed expired, ended, or was replaced, leaving any new reservation in place. Omit `--if-reservation` to cancel whichever reservation currently matches the key. If older data has no reservation ID, start the updated daemon and list the reservations again.

`reveil --json status` sorts `follow_ups` by soonest expiry. `reason` is why the follow-up was requested, `wait.kind` and `wait.reason` describe its current state and why it is waiting, and `remaining_seconds` gives the seconds until expiry. For example, when `wait.kind` is `task_lock`, `wait.blockers` contains the ID of the run holding the lock.

reveil sends one advance warning if a reservation is past its scheduled time, still cannot start, and has 24 hours or less before expiry. It does not warn about reservations whose scheduled time has not arrived or those that are only waiting for reveil to check Tern's state just before starting. If a reservation expires without starting, reveil sends a separate [notification](../notifications.md).

The **Timeline** in the run details groups related runs by the ID of the run that made the reservation. Reusing the key later starts a separate group. You can see each run's outcome and artifacts, the current wait reason, the next scheduled time and expiry, total cost, run time, and time spent waiting for a person. If conversations are unreadable or pricing is unknown, the timeline distinguishes the known lower bound from the unknown portion.

**Human wait** does not include ordinary waits for a merge. If [PR monitoring](../runs/recovery.md#automatically-release-the-lock-after-a-merge) cannot check the PR or requires a manual check, the timeline counts from the time it detects the problem until the PR returns to normal merge waiting or the wait for a person ends.

Disabling a task or changing its [execution settings](preflight.md#skip-omp-when-nothing-has-changed-since-the-last-run), such as its prompt or `follow_up`, cancels unstarted reservations but leaves memory intact. Deleting a task discards both its reservations and its memory.

Expiry and cancellation reasons appear in **Timeline** and in `show RUN_ID` for the run that made the reservation. The event field `data.follow_up_end` distinguishes expiry (`expired`), manual cancellation (`manual_cancel`), a task change, disablement, or deletion (`task_changed`, `task_disabled`, `task_removed`), disabling follow-ups (`follow_ups_disabled`), and withdrawal of the source run's result (`source_withdrawn`).

If the task's execution settings change between the start of a run and the time reveil reads its report, reveil does not apply `next_run`, `follow_up`, or `candidates` from the old run. It saves `memory` as having been written [before the execution settings changed](#leave-a-decision-for-the-next-run). It saves the run result and records why the other fields were not applied in the events shown by `reveil show RUN_ID`.
