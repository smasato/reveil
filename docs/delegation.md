# Run tasks on another machine

One machine, the **origin**, can lend runs to other machines, its **workers**. Use this to keep schedules on a machine that is always on while a laptop takes part of the work whenever it is available.

The origin keeps everything that must stay in one place: schedules, configuration, history, task memory, held PRs, and follow-ups. A worker asks the origin for a run, executes it under the same run ID in its own worktree and Tern tab, and sends back the result and the conversation. The worker always opens the connection, so it can be on another network, asleep, or offline.

## Set up the machines

Install the same version of reveil on both machines. Each needs a daemon, a different `worker_id`, and its own checkout of the repository. A `repo` inside the origin's home directory is looked up at the same place in the worker's home directory.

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

`reveil worker status` and the **Workers** card in [`reveil ui`](dashboard.md) show the connection on either machine.

### Settings on the worker

| `[worker]` key | Default | Description |
| --- | --- | --- |
| `origin` | Required | SSH host alias or `user@host` of the origin |
| `binary` | `~/.local/bin/reveil` | Absolute path of reveil on the origin |
| `require_ac` | `true` | Take new runs only on AC power. A run that has started continues on battery |
| `max_runs` | `max_concurrent` | Maximum lent runs at once. They also count against the worker's own `max_concurrent` |

### Settings on the origin

| `[delegation]` key | Default | Description |
| --- | --- | --- |
| `grace` | `"1h"` | How long a worker can keep working without reaching the origin. From `1m` to `7d` |
| `shared_locks` | `[]` | [Named locks](scheduling/concurrency.md#named-locks) that lent runs take on the origin. Other locks apply only to the machine that executes the run |

`workers` can also go in `[defaults]`. A task with `workers` cannot use `worktree_preflight`, `sources`, or `preflight` together with `resources`, because those checks need the machine that executes the run. Use `probe` instead.

## Where a run executes

The origin runs `probe` and `preflight` first. If there is work to do, the first worker in `workers` that can take the run gets it. If none can, the run starts on the origin right away. A worker can take a run when all of these are true:

- It reported to the origin within the last 45 seconds. Workers report every 10 seconds.
- It has a free slot, its Tern responds, and it meets `require_ac`.
- Its own [`[usage]`](scheduling/budgets-and-usage.md) settings do not show low usage for the task's model provider. Usage on the origin does not matter for a run that a worker takes, except that follow-ups wait for it.
- Every resource in `resources` has room. `resource_limits` on the origin applies to each machine separately.

Follow-ups of a task without `probe` or `preflight` always run on the origin.

### Choose the machine for a manual run

```sh
reveil run docs-review --worker studio
```

`--worker` takes the `worker_id` of any known worker or of the origin itself. The run executes only there: it waits while the machine is unavailable and never moves. You can use it for tasks without `workers` too. In `reveil ui`, select the machine under **Run on** in the confirmation. **Automatic** follows the task's `workers`.

### See where a run executed

`worker_id` on a run is the machine that executed it, and `requested_worker` is the one named with `--worker`. Both appear in `status`, `history`, and `show`, including `--json` and `history --fields`, and in the run lists and details of `reveil ui`. `worker_id` is `null` until a run starts, for runs recorded before this feature, and on a machine without a `worker_id`.

## What travels with a run

- The expanded prompt, model settings, task memory, held PR, follow-up request, uninvestigated candidates, and check logs.
- The text files in `bin/` next to the origin's `config.toml`. They replace files with the same name on the worker, so prompts can call them by the same path. Other files on the worker stay.

Within a lent run, `reveil history`, `show`, `insights`, `report`, `task memory`, `task hold`, `task follow-up`, [`claim`](scheduling/concurrency.md#claims-on-work-items), and `lock` for a name in `shared_locks` go to the origin. They fail while it is unreachable.

If a run needs a reply, answer in its Tern tab on the worker. Use `resume` on the worker as well. `interrupt` and `clear` work on the origin; the worker applies them at its next report. An interrupted run never starts over, even if its worker stays offline.

## When a worker goes offline

A worker that cannot reach the origin keeps working. If the connection returns within `grace`, nothing changes.

After `grace`, the worker stops its agent. Five minutes later, the origin looks for published work. It looks for the run's branch on the remote and, if the branch is not there, runs the task's [`reclaim_checks`](#check-for-published-work):

| Published work | What the origin does |
| --- | --- |
| Not found | Closes the run as `interrupted` and starts the work over in a new run. The old run has a note with the new run ID |
| Found | Keeps the task locked and waits for the worker, because repeating the work could open a second PR. It notifies you once |
| Cannot tell | Checks again every five minutes and keeps the task locked. It notifies you once if two checks in a row cannot tell |

If the run has [claimed a work item](scheduling/concurrency.md#claims-on-work-items), the origin does not look. It treats the work as found, because the run may have changed the item before it pushed anything.

Once the origin has found published work, or the worker has reported pushing its branch, the run counts as published for good. Deleting the branch after a merge does not make the origin repeat the work.

To run the task again without waiting for the worker, use `reveil interrupt RUN` on the origin, check with `reveil show RUN` that the run is `interrupted`, and then use `reveil clear RUN`. The origin then no longer accepts the worker's result or memory for that run.

When the worker returns, it resumes the agent if the run is still its own. Otherwise it stops and leaves the worktree for inspection. The origin does not start over runs requested with `--worker` or runs that wait for a person.

A worker that wakes from sleep after `grace` stops its agent within a second or so. An agent could still push in that moment, so tasks that open PRs should check for an open PR of the same task before they start.

If a worker cannot start a run, for example because the checkout is missing, the origin takes the run back and keeps that task for 30 minutes.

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
