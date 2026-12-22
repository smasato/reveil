# Troubleshooting

If something goes wrong or stops, start with `reveil doctor` and `reveil status` to check the environment and current state.

## Diagnose the environment

`reveil doctor` checks the configuration, SQLite, the LaunchAgent, communication with the daemon, tool availability, and the Tern connection. It does not run tasks, fetch from Git, create worktrees, or launch omp.

```sh
reveil doctor
reveil --json doctor
reveil doctor --login-shell
reveil doctor --test-notification
```

- `ok` means the check passed, `notice` flags something to note, such as an environment difference, `problem` means the check found a fault, and `unchecked` means the check did not run. The exit code is 1 if there is any `problem`, or 0 otherwise. **An unchecked item has not passed.**
- If the daemon is stopped, `doctor` cannot check tool availability or the Tern connection from the daemon. If the daemon is running, `doctor` checks `git`, `wt`, and Tern from that process. It also checks `gh` if any task automatically releases its lock after a PR merges.
- `doctor` checks the `PATH` registered with the LaunchAgent separately from the running daemon's `PATH`. If `wt` works in your shell but is missing from the registered `PATH`, run `reveil service restart` from a shell with the intended `PATH` to update the registration.
- Only with `--login-shell` does `doctor` run `command -v omp` in the CLI's login shell. This also runs shell startup files. It does not check authentication or model connectivity inside Tern.
- Only with `--test-notification` does `doctor` send one test notification from the daemon for the specified configuration and state directory. If it cannot confirm the daemon is available, it sends nothing. With `--json`, check `notification_test` for `status` and, on delivery failure, `kind`.

## Troubleshoot by symptom

Use `reveil status` to check the queue and why dispatch stopped. Use `reveil show RUN_ID` to inspect a specific run.

| Symptom | What to check or do |
| --- | --- |
| `config_error` appears | Run `reveil config check` to identify the file, then fix it. reveil resumes starting new runs when it loads a valid configuration. |
| Runs stay `queued` and `backend_uncertain` is `true` | reveil cannot connect to Tern or verify a run it is tracking. Check that Tern is running and that `tern` is on the expected path. reveil skips scheduled runs that reach their [start deadline](scheduling/index.md#queue-start-deadline) before the connection recovers. |
| A manual run returns `state_changed` or becomes `cancelled` before starting | Use `reveil task show TASK --explain` to inspect the items in the error or `summary` and see whether the [configuration for the run](cli/automation.md#preview-runs-and-apply-conditions) changed. |
| `task_config_errors` appears | Fix the affected task's configuration and check it with `reveil config check`. Other tasks continue to operate. |
| `dispatch_suspensions` lists a reason | Identify whether the launch failed at the task, repository, or shared environment level. Fix the cause and [resume only the affected scope](#resume-dispatch-after-launch-failures). |
| A run becomes `failed` during fetch or `wt` setup | Check `setup.log` for the remote, branch, authentication, and hook approvals. If the failure happened before reveil created a tab or worktree, you do not need `clear`. |
| Prompt delivery failed | reveil does not resend the prompt automatically. If omp is idle, the conversation has no messages, and reveil can safely close the tab, it marks the run `failed`, cleans up, and releases the lock. If delivery is uncertain, check the conversation and events before recovering. |
| A run becomes `interrupted` after Tern restarts | Tern's automatic restore does not restart omp. Check the original conversation and worktree, then use `reveil resume RUN_ID`. |
| `Unix socket path is too long` | Keep the full path, including `daemon.sock`, under 104 bytes. Specify a shorter `--state-dir` for both the CLI and the daemon. |

## Resume dispatch after launch failures

After three consecutive launch failures in the same scope, reveil cancels queued runs that have not started in that scope. While dispatch is suspended, scheduled runs become `skipped` and manual `run` requests are rejected. Work already in progress continues. In `reveil --json status`, `dispatch_suspensions` shows the `scope`, affected `key`, `reason`, suspension time (`since`), and number of `failures`.

| What failed | Suspension scope | Command after fixing the cause |
| --- | --- | --- |
| A task-specific preflight check could not run | `task` | `reveil daemon resume --task TASK` |
| The daemon could not fetch the base branch | `repo` | `reveil daemon resume --repo PATH`. Use the repository path shown in `key`. |
| A shared Tern or omp failure, or a launch failure with no identified cause | `global` | `reveil daemon resume`. The reason for a global suspension also appears in `dispatch_suspended`. |

If a preflight check ran and reported failure through its exit code, reveil skips only that run. A successful launch resets the pre-suspension failure counts for its task, its repository, and the shared environment. Success in one repository does not affect fetch failure counts for other repositories.

Suspensions and failure counts survive daemon restarts. If multiple scopes are suspended, resume each separately. `daemon resume` without arguments lifts only the global suspension. reveil does not rerun skipped schedules.
