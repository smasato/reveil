<a id="tern-workers-and-fleet"></a>

# Tern widgets and Fleet

**Reveil Fleet** shows run slots and recovery waits across machines. Each machine also has a widget for its own runs and any runs it delegates or executes for another machine. The widgets are read-only. Each machine manages its own schedules and locks. To delegate runs, see [Run tasks on another machine](delegation.md).

<a id="set-up-a-worker"></a>

## Set up a machine

Update the reveil CLI and daemon on each machine. If you monitor multiple machines, set a different ID in `[settings]` in each machine's `config.toml`.

```toml
[settings]
worker_id = "studio"
worker_name = "Studio"
```

After applying the settings, run `reveil --json status --worker` and check that `online` is `true` and `worker_id` matches the value you set. On the machine whose Tern shows the widgets, run this from the repository root:

```sh
tern plugin install ./plugins/reveil
```

In Tern's Widget Bar editor, add **Reveil Fleet** (`reveil/fleet`). With only one machine, that is all you need. Fleet shows this machine, and you can leave out the ID and name.

<a id="combine-workers-in-fleet"></a>

## Combine machines in Fleet

Install the plugin on the monitoring machine. List 1 to 27 machines in `~/.config/reveil/fleet.json`, which the Tern daemon reads. If `XDG_CONFIG_HOME` is set, use `reveil/fleet.json` under that directory instead.

```json
[
  { "id": "mini", "local": true },
  { "id": "studio", "ssh": "studio.example" }
]
```

In this example, the monitoring machine also runs tasks and has `worker_id = "mini"`. If it only monitors other machines, omit the `local` entry. Each `id` must match the target machine's `worker_id`. Do not reuse IDs or connection targets.

Fleet maintains an SSH connection to each remote machine independently of Tern Remote. Verify and register the host keys ahead of time, then check that the user running the Tern daemon can connect without interaction.

```sh
ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes studio.example \
  '"$HOME/.local/bin/reveil" --json status --worker'
```

If the remote executable is elsewhere, specify its absolute path in that entry, for example `"binary": "/opt/homebrew/bin/reveil"`. The JSON Fleet uses does not include task names unless you turn on `tasks`, and never includes prompts, conversations, approval details, or error details.

Two optional settings change what the widgets show for an entry:

| Setting | Default | Description |
| --- | --- | --- |
| `icon` | `"server"` | Icon of the machine: `"server"`, `"monitor"`, or `"laptop"` |
| `tasks` | `false` | List the names and running times of tasks running on that machine. The names cross the connection only for these entries. Update reveil on the machine before you turn this on |

```json
[
  { "id": "mini", "local": true, "icon": "laptop", "tasks": true },
  { "id": "studio", "ssh": "studio.example", "icon": "monitor", "tasks": true }
]
```

After creating or changing `fleet.json`, run `tern plugin reload reveil`. The Widget Bar editor then offers these widgets. Add the ones you want:

| Widget | Shows |
| --- | --- |
| **Reveil Fleet** (`reveil/fleet`) | How many machines are online, the total of their run slots, and what needs attention |
| **Reveil mini** (`reveil/mini`), one for each entry | That machine's slots, preflight slots, queue, items needing attention, and runs delegated to or by the machine |

Each widget can also show the share of slots in use as a bar or a ring. Choose the style in the editor. The widgets follow Tern's language, in English or Japanese.

The bar shows an icon and the slots in use. `1/6` means one of six run slots is in use. `1/6 · 2` means two runs also need attention. On a worker's widget, `+2` means it can accept two more delegated runs. The icon changes with the most pressing state:

| Icon | Meaning |
| --- | --- |
| Bell | Runs need attention |
| Plug | A machine does not answer |
| Warning | A machine has a problem, such as a configuration error |
| Pause | The worker cannot accept new delegated runs now |

Hover over a widget to see what needs attention with the longest wait, one bar for each run slot, and the running tasks if `tasks` is on. The Fleet card lists machines awaiting recovery first and shows each machine's share of slots in use. Runs waiting only for a merge do not count as warnings.

If a machine [delegates runs](delegation.md), its card shows the origin's latest information about each worker:

- **Can accept** is the number of additional delegated runs the worker can execute after [reserving room for queued and paused runs](delegation.md#settings-on-the-worker).
- **At capacity** means no room remains under the run slot limit or `max_runs`. The card also reports other reasons a worker is unavailable, such as battery power or a problem with Tern.
- **Low remaining quota** lists model providers for which the origin avoids that worker during automatic placement.

When a worker goes offline, its last capacity and quota readings no longer apply. A delegated run uses a slot only on the worker. If it needs attention, both machines' widgets show it. Reply on the worker. When both machines report the same run, Fleet uses the origin's status for the attention count and longest wait.

On a macOS monitoring machine, Fleet sends a notification when a new item needs attention on a remote machine. It does not notify on the first fetch or notify again about the same item after a disconnect. Each machine's daemon still handles its own local notifications. To distinguish new items, `status --worker` returns hashed identifiers in `action_tokens` instead of run IDs. Older versions of reveil do not support these notifications.

Wait times start when the machine records a report or failure. If an active run is waiting for approval, the wait starts when it requested approval. If a PR check fails, the wait still starts when the run reported, not when the failure was detected.

- **Daemon offline**: The CLI is responding, but the reveil daemon is stopped.
- **Machine ID mismatch**: The target's ID differs from the configured ID. Check the SSH target and the settings on both machines.
- **Disconnected** / **Stale**: The SSH connection dropped, or more than 15 seconds have passed without an update. The plugin tries to reconnect.

Fleet excludes these machines from slot and run totals until they respond normally again.

## Monitor Fleet from the CLI

On the monitoring machine, you can use the same `fleet.json` without opening Tern. The CLI looks for it next to `config.toml`. If you use `--config` or `REVEIL_CONFIG` to select a different config file, put `fleet.json` next to that file. The monitoring machine does not need a running reveil daemon if it only monitors other machines.

```sh
reveil fleet status
reveil fleet dashboard
reveil fleet attention
reveil fleet doctor
reveil fleet schedule --next 12h
```

`status` shows run slots, the queue, a breakdown of items needing attention, and the last response in a single snapshot. `dashboard` and `status --watch` update the same view every 5 seconds. Press Ctrl-C to exit. `attention` and `doctor` also support `--watch`. Combine it with `--json` to print one line of JSON per update.

In `attention`, `REPLY` means awaiting a reply, `RECOVERY` means awaiting recovery, and `REVIEW` means manual review. `CHECK` means a PR check failed, `CLOSED` means the PR closed without merging, and `UNKNOWN` means unclassified. `MERGE` means awaiting merge and does not count toward the number of items needing attention or the longest wait, `OLDEST`. A `-` marks a breakdown that an older version cannot report. To investigate a specific run, use `reveil attention` on that machine.

`doctor` checks the SSH connection, CLI, daemon, and machine ID in that order. It also reports `FAIL` if the CLI and daemon versions differ. A one-time diagnostic exits with code 1 if any check reports `FAIL`. `doctor --watch` tracks the last successful response and the reconnect count only while the command is running. If it connects to the wrong machine or authentication fails, first compare the `id` in `fleet.json` with the SSH target.

<a id="forecast-load-per-worker"></a>

## Forecast load per machine

`reveil fleet schedule --next 12h` calculates the same forecast as [`schedule --group-by hour --estimate-load`](cli/analytics.md#analyze-run-history-and-schedules) for each machine and orders the results using the monitoring machine's time zone. `--next` defaults to `24h` and accepts durations from 1 second to 366 days, in whole seconds. Update the CLI and daemon on each machine before using it.

`Use` is the estimated slot utilization, `Queue` is the average number of runs waiting during that time window, and `Wait` is their cumulative wait time. `At limit` identifies time windows when slots or resources reach their limits. `No estimate` marks scheduled occurrences that could not be estimated. The forecast assumes that every run executes on the machine that schedules it, even for tasks configured for [delegation](delegation.md). Spare capacity on another machine does not reduce estimated wait times.
