# Notifications

The daemon sends macOS notifications through a SQLite outbox when something goes wrong or needs human attention.

## Events that trigger notifications

The daemon sends macOS notifications when a run needs attention, fails, is interrupted, times out, or has an unknown result. It also notifies you when a preflight check fails, a budget is reached, automatic dispatch is suspended, reveil starts waiting for a Tern connection, or worktree removal fails. A [PR waiting to release a lock automatically](runs/recovery.md#automatically-release-the-lock-after-a-merge) also triggers a notification if it closes without merging. Successful runs and runs with nothing to do do not trigger notifications.

Other notifications cover [manual runs cancelled after a configuration change](cli/automation.md#preview-runs-and-apply-conditions), [upcoming and actual expiration of follow-up checks](scheduling/continuity.md#schedule-a-follow-up), and [`max_unchecked` warnings about tasks that have not been checked](scheduling/index.md#when-a-task-was-last-checked).

## Delivery queue and retries

The daemon stores notifications in the SQLite outbox along with run state changes. It continues to process upcoming schedules and CLI requests during delivery. If delivery through `osascript` fails, the daemon retries after 5 seconds, then 30 seconds, then 5 minutes, for up to four attempts including the first. Before sending, it checks the current state and discards notifications for approvals already answered or locks already released, expiration warnings for cancelled follow-up checks, and warnings for tasks that have since been checked.

On shutdown, the daemon waits up to 2 seconds for delivery. Unsent notifications carry over to the next startup. Successful delivery means `osascript` exited normally. reveil cannot tell whether macOS displayed the notification or whether anyone read it. If the daemon stops after `osascript` succeeds but before recording it, it may send the same notification again.

## Check delivery and send a test notification

In a Tern terminal, `reveil status` shows pending notifications and recent delivery results under **Notification delivery**. For the individual fields, check `outbox` in `reveil --json status`. Diagnostic records do not store notification text or command arguments.

To send a single test notification, run `reveil doctor --test-notification`, or choose **Send test notification** from **Quick open** in Overview or Runs of `reveil ui` and confirm. The daemon does not retry test notifications automatically.

| Field | Meaning |
| --- | --- |
| `pending` | Number of notifications that have not completed their first delivery attempt |
| `retrying` | Number of notifications waiting for a retry or being retried |
| `next_retry_at` | Time of the next scheduled retry, or `null` if none is pending |
| `failed` | Number of notifications that reached the retry limit in the past 24 hours |
| `last_success_at` | Time of the most recent successful handoff to macOS, or `null` if none was recorded |
| `last_failure_at` | Time of the most recent failed handoff. This value survives later successes. |
| `last_failure_kind` | `environment_unavailable` (execution environment unavailable), `missing_executable` (command not found), `permission_denied` (insufficient permissions), `spawn_failed` (could not start the process), `timeout` (time limit exceeded), or `nonzero_exit` (nonzero exit status). If no failure was recorded, the value is `null`. |

If notifications do not appear, check notification permissions for Script Editor and your Focus settings. To follow the daemon log, run `tail -f "$HOME/.local/state/reveil/daemon.log"`.
