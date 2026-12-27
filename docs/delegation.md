# Run tasks on another machine

The **Origin** is the machine that schedules a run. It can delegate the run to a **Worker**, the machine that executes it. For example, keep your schedules on a Mac mini and let a laptop run tasks when it's available.

The origin keeps everything that must stay in one place: schedules, configuration, history, task memory, held PRs, and follow-ups. A worker asks the origin for a run, executes it under the same run ID in its own worktree and Tern tab, and sends back the result and the conversation. The worker always opens the connection, so it can be on another network, asleep, or offline.

## Set up the machines

Run the same version of reveil on both machines. Delegation requires protocol version 4. Before delegating new work, update the CLI and restart the daemon on both machines. Daemons with different protocol versions refuse to exchange runs.

Give each machine a different `worker_id` and its own checkout of the repository. A `repo` inside the origin's home directory is looked up at the same place in the worker's home directory.

On the origin, list the workers that a task prefers:

```toml
[settings]
worker_id = "mini"

[tasks.docs-review]
workers = ["studio"]
# ...
```

On the worker, name the origin:

```toml
[settings]
worker_id = "studio"

[worker]
origin = "mini.example"
```

The daemon connects with SSH and never asks for input. Register the host key first, then check the connection as the user who runs the daemon:

```sh
ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes mini.example \
  '"$HOME/.local/bin/reveil" --json status --worker'
```

`reveil worker status` and the **Machines** card in [`reveil ui`](dashboard.md) show the connection on either machine.

### Settings on the worker

| `[worker]` key | Default | Description |
| --- | --- | --- |
| `origin` | Required | SSH host alias or `user@host` of the origin |
| `binary` | `~/.local/bin/reveil` | Absolute path of reveil on the origin |
| `require_ac` | `true` | Accept new runs only on AC power. A run that has started continues on battery |
| `max_runs` | `max_concurrent` | Maximum number of delegated runs at once. They also count against the worker's own `max_concurrent` |

**Can accept** shows how many more delegated runs the worker can execute. The worker reserves a run slot for each queued run that could execute locally. Runs explicitly assigned to another machine do not reserve local slots. The worker also reserves room under `max_runs` for delegated runs paused after losing contact. It offers the smaller of the remaining slot count and the remaining allowance under `max_runs`. With five unused slots and one delegated run under `max_runs = 1`, the worker is **At capacity**. Other conditions, such as battery power, can also prevent new runs. An offline worker's last capacity and quota report no longer apply.

### Settings on the origin

| `[delegation]` key | Default | Description |
| --- | --- | --- |
| `placement` | `"preferred"` | Choose a machine [by preference or load](#where-a-run-executes). Set to `"load"` to compare the origin with the workers |
| `grace` | `"1h"` | How long a worker can keep working without reaching the origin. From `1m` to `7d`. Both daemons keep the value set at assignment for that run, even after a restart |
| `shared_locks` | `[]` | [Named locks](scheduling/concurrency.md#named-locks) that delegated runs acquire on the origin. Other locks apply only to the machine that executes the run |

`workers` can also go in `[defaults]`. A task with `workers` cannot use `worktree_preflight`, `sources`, or `preflight` together with `resources`, because those checks need the machine that executes the run. Use `probe` instead.

## Where a run executes

The origin runs `probe` and `preflight` first. Time spent on these checks counts against the task's `timeout` even when a worker executes the run. Tasks with these checks need `max_preflight_concurrent` of at least 1 for delegation. Follow-ups without either check always run on the origin.

For automatic placement, the origin considers a worker only when all of these are true:

- It reported to the origin within the last 45 seconds. Workers report every 10 seconds.
- It can accept another run, its Tern responds, and it meets `require_ac`.
- Its own [`[usage]`](scheduling/budgets-and-usage.md) settings do not flag the task's model provider for low remaining quota. Low remaining quota on the origin does not prevent delegation, except that follow-ups wait for it to reset.
- Every resource in `resources` has room. The origin applies its `resource_limits` separately to each machine, counting both local and delegated runs on that machine. Before starting the run, the worker rechecks capacity and enforces both machines' limits.

With `placement = "preferred"`, the default, the origin delegates to the first eligible worker in `workers`. If it reaches its own ID or the end of the list first, it runs the task locally as soon as it can. An empty list means local execution.

To compare load instead, set this on the origin:

```toml
[delegation]
placement = "load"
```

The origin considers machines that can start the run in `workers` order, including itself at its listed position or last if omitted. It starts with the first eligible machine. A later machine replaces the current choice only if its expected load is **more than 10 percentage points lower**. If either load is unknown, the current choice stands. If no machine can start, the run waits in the queue.

Expected load is the higher of CPU use across all cores and memory use, in percent. The origin adds 10 points per active run it started on that machine less than five minutes ago, since new runs may not yet show up in the measurements. After five minutes only the measured load counts for that run. For example, a machine at 50% with one new run scores 60. A later machine scoring 50 does not replace it, but one scoring 49 does.

### Choose the machine for a manual run

```sh
reveil run docs-review --worker studio
```

Set `--worker` to the `worker_id` of a known worker or the origin itself, even for a task without `workers`. The run waits for that machine and never falls back to another. If the worker rejects the assignment because it cannot start the run, the run fails. Without `--worker`, manual runs use the same automatic placement as scheduled runs. In `reveil ui`, choose a machine or **Automatic** under **Run on** in the confirmation.

### See where a run executed

**Machine** identifies where the run executes. **Requested machine** identifies the machine named with `--worker`. While a run waits, the lists mark that choice as `(requested)`. If checks run elsewhere, the lists also show the machine doing the checks as `(checks)`.

Use `status`, `history`, `show`, or the run lists and details in `reveil ui`. In `--json` and `history --fields`, the fields are `worker_id` and `requested_worker`. Before assignment, `worker_id` identifies the machine running early checks, or is `null` if checks have not started. It is also `null` for runs recorded before this feature and on a machine without a `worker_id`.

## What travels with a run

- The expanded prompt, model settings, task memory, held PR, follow-up request, uninvestigated candidates, and check logs.
- The text files in `bin/` next to the origin's `config.toml`. They replace files with the same name on the worker, so prompts can call them by the same path. Other files on the worker stay.

If the worker misses the reply, the origin resends the same assignment, including the original prompt, settings, check results and `bin/` files. Editing or removing the task affects future assignments, not the one already sent.

Within a delegated run, `reveil history`, `show`, `insights`, `report`, `task memory`, `task hold`, `task follow-up`, [`claim`](scheduling/concurrency.md#claims-on-work-items), and `lock` for a name in `shared_locks` go to the origin. They fail while it is unreachable.

The same [1 MiB result limit](runs/recovery.md) applies as for local runs. The worker saves each result when it accepts it. If several results do not fit in one exchange, the worker sends them in batches while reporting the current status of every run. Resuming a run does not discard an earlier result. The origin records earlier results in the run's history without replacing the current turn.

The worker retries until the origin saves the result. The origin does not repeat work while waiting for a result, even if the worker goes offline. If you upgrade an older worker after its original `result.json` disappeared or changed, the result stays pending rather than sending a different file as the original.

If a run needs a reply, answer in its Tern tab on the worker. Use `resume` on the worker as well. Use `interrupt` and `clear` on the origin. The worker receives the request at its next report, even if the run is waiting for approval. An interrupt request is not confirmation that the agent stopped. The origin does not restart work you interrupted.

## When a worker goes offline

A worker that cannot reach the origin keeps working. If the connection returns within `grace`, nothing changes.

After `grace`, the worker stops its agent. Five minutes later, the origin looks for published work. It looks for the run's branch on the remote and, if the branch is not there, runs the task's [`reclaim_checks`](#check-for-published-work):

| Published work | What the origin does |
| --- | --- |
| Not found | Closes the run as `interrupted` and checks whether the original trigger still applies. If it queues a replacement, the old run has a note with the new run ID |
| Found | Keeps the task locked and waits for the worker, because repeating the work could open a second PR. It notifies you once |
| Cannot tell | Checks again every five minutes and keeps the task locked. It notifies you once if two checks in a row cannot tell |

If the run has [claimed a work item](scheduling/concurrency.md#claims-on-work-items), the origin does not look. It treats the work as found, because the run may have changed the item before it pushed anything.

Once the origin has found published work, or the worker has reported pushing its branch, the run counts as published for good. Deleting the branch after a merge does not make the origin repeat the work.

To stop the run, use `reveil interrupt RUN_ID` on the origin. Check `reveil --json show RUN_ID` before using `reveil clear RUN_ID`. A run with `awaiting_stop: true` still holds its locks. `reveil lock list` shows them until the agent stops.

If the worker reconnects but has lost the run record, the origin keeps waiting for confirmation. Check the worker's Tern tab and processes. **Only after you verify the agent has stopped**, run `reveil clear RUN_ID --confirm-stopped` on the origin. This releases the locks and rejects later attempts to continue that assignment. The command refuses to clear a local run or a stop the worker is still tracking.

If the worker is still offline five minutes after `grace`, the origin can mark the run `interrupted` without confirmation. In that case the summary says `stop not confirmed`. Check on the worker that the agent has stopped before clearing the run, even if `awaiting_stop` is `false`. After `clear`, the origin no longer accepts the worker's result or memory for that run.

You cannot manually resume a run paused for lack of contact. The worker interrupts new activity in a retained tab while the assignment is paused or after the origin withdraws it. When the worker reconnects, it resumes the agent only if the origin confirms the assignment. Otherwise it leaves the worktree for inspection. The origin does not start over runs requested with `--worker` or runs that wait for a person.

A worker that wakes from sleep after `grace` stops its agent within a second or so. An agent could still push in that moment, so tasks that open PRs should check for an open PR of the same task before they start.

If a worker cannot start a run, for example because the checkout is missing, the origin applies the same [checks before starting over](daemon.md#restart-during-a-launch) to automatically placed work. For 30 minutes after the failure, automatic placement keeps that task on the origin instead of trying any worker. This applies across daemon restarts. An explicit `--worker` still selects the requested machine.

### Check for published work

A worker can lose the origin but still reach other services. It can then push, merge, and delete the branch before the origin looks, so a missing branch does not prove that nothing was published. Set `reclaim_checks` for tasks that leave results elsewhere, such as pull requests, issues, or packages:

```toml
[defaults]
workers = ["studio"]
reclaim_checks = ["~/.config/reveil/bin/run-published.sh"]
```

The commands run one after another on the origin, in the original checkout, only when the branch is not on the remote. Each can take up to 60 seconds, and the whole search up to four minutes. They must only read: they can run again every five minutes, at the same time as other runs in the repository. The exit codes match those of [preflight checks](scheduling/preflight.md):

| Exit code | Meaning |
| --- | --- |
| `0` | Found nothing. If every command exits with `0`, the work starts over |
| `10` | Found the work. The run waits for its worker |
| `11`, any other code, or timeout | Cannot tell. The remaining commands still run, and `10` from one of them wins |

| Environment variable | Contents |
| --- | --- |
| `REVEIL_RUN_ID` / `REVEIL_TASK_ID` | The run ID and task key |
| `REVEIL_BRANCH` | The run's branch. Not set if the worker went away before it reported the branch |
| `REVEIL_STARTED_AT` | When the run started, in RFC 3339 format |

For example, this script finds a GitHub pull request in any state:

```bash
#!/usr/bin/env bash
[ -n "${REVEIL_BRANCH:-}" ] || exit 11
count=$(gh pr list --head "$REVEIL_BRANCH" --state all --json number --jq length) || exit 11
[ "$count" = 0 ] || exit 10
```

The output of the last search is in `reclaim.log` in the run directory. Changing `reclaim_checks` does not invalidate task memory.
