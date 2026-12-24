# Tern workers and Fleet

A **Worker** is a machine that runs tasks. **Reveil Fleet** shows run slots and recovery waits across all Workers. A separate widget for each Worker shows that machine alone and the runs it lends or takes. The widgets are read-only. Each Worker manages its own schedules and locks. To let one Worker execute another's runs, see [Run tasks on another machine](delegation.md).

## Set up a Worker

Update the reveil CLI and daemon on each Worker. If you use multiple Workers, set a different ID in `[settings]` in each machine's `config.toml`.

```toml
[settings]
worker_id = "studio"
worker_name = "Studio"
```

After applying the settings, run `reveil --json status --worker` and check that `online` is `true` and `worker_id` matches the value you set. On the machine whose Tern shows the widgets, run this from the repository root:

```sh
tern plugin install ./plugins/reveil
```

In Tern's Widget Bar editor, add **Reveil Fleet** (`reveil/fleet`). With only one Worker, that is all you need: Fleet shows this machine, and you can leave out the ID and name.

## Combine Workers in Fleet

Install the plugin on the monitoring machine. List 1 to 27 Workers in `~/.config/reveil/fleet.json`, which the Tern daemon reads. If `XDG_CONFIG_HOME` is set, use `reveil/fleet.json` under that directory instead.

```json
[
  { "id": "mini", "local": true },
  { "id": "studio", "ssh": "studio.example" }
]
```

In this example, the monitoring machine is also a Worker with `worker_id = "mini"`. On a machine that only monitors Workers, omit the `local` entry. Each `id` must match the target Worker's `worker_id`. Do not reuse IDs or connection targets.

Fleet maintains an SSH connection to each remote Worker independently of Tern Remote. Verify and register the host keys ahead of time, then check that the user running the Tern daemon can connect without interaction.

```sh
ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes studio.example \
  '"$HOME/.local/bin/reveil" --json status --worker'
```

If the remote executable is elsewhere, specify its absolute path in that entry, for example `"binary": "/opt/homebrew/bin/reveil"`. The JSON Fleet uses does not include task names unless you turn on `tasks`, and never includes prompts, conversations, approval details, or error details.

Two optional settings change what the widgets show for an entry:

| Setting | Default | Description |
| --- | --- | --- |
| `icon` | `"server"` | Icon of the machine: `"server"`, `"monitor"`, or `"laptop"` |
| `tasks` | `false` | List the names and running times of the tasks that are running on that machine. The names cross the connection only for these entries. Update reveil on the Worker before you turn this on |

```json
[
  { "id": "mini", "local": true, "icon": "laptop", "tasks": true },
  { "id": "studio", "ssh": "studio.example", "icon": "monitor", "tasks": true }
]
```

After creating or changing `fleet.json`, run `tern plugin reload reveil`. The Widget Bar editor then offers these widgets. Add the ones you want:

| Widget | Shows |
| --- | --- |
| **Reveil Fleet** (`reveil/fleet`) | All Workers: how many are online, the total of their run slots, and what needs attention |
| **Reveil mini** (`reveil/mini`), one for each entry | That Worker: its slots, preflight slots, and queue, what needs attention there, and the runs it lends or takes |

Each widget can also show the share of slots in use as a bar or a ring. Choose the style in the editor. The widgets follow Tern's language, in English or Japanese.

The bar shows an icon and the slots in use. `1/6` means one of six run slots is in use. `1/6 · 2` means two runs also need attention. On the widget of a machine that takes lent runs, `+2` means it accepts two more. The icon changes with the most pressing state:

| Icon | Meaning |
| --- | --- |
| Bell | Runs need attention |
| Plug | A Worker does not answer |
| Warning | A Worker has a problem, such as a configuration error |
| Pause | The machine takes no lent runs now |

Hover over a widget to see what needs attention with the longest wait, one bar for each run slot, and the running tasks if `tasks` is on. The Fleet card also lists each Worker with its share of slots in use. Workers awaiting recovery appear first. Runs that are only waiting for a merge do not count as warnings.

If a Worker [lends runs to another machine](delegation.md), the card shows what the lender knows about that machine:

- `takes 2 more`: How many more runs it accepts now. This is the smaller of its free slots and what is left of `max_runs`, so it can be lower than the free slots.
- `takes no runs`: Followed by the reason: `on battery`, `config error`, `waiting for Tern`, or `paused`.
- **Low usage on studio**: Model providers that are low on usage there. The lender keeps tasks that use them.

A lent run takes a slot only on the machine that executes it. If it needs attention, both machines' widgets show it, because you reply on the machine that executes it. The Fleet total counts it once if both report it.

On a macOS monitoring machine, Fleet sends a notification when a new item needs attention on a remote Worker. It does not notify on the first fetch or notify again about the same item after a disconnect. Each machine's daemon still handles its own local notifications. To distinguish new items, `status --worker` returns hashed identifiers in `action_tokens` instead of run IDs. New-item notifications are not available for older Workers.

Wait times start when the Worker records a report or failure. If an active run is waiting for approval, the wait starts when it requested approval. If a PR check fails, the wait still starts when the run reported, not when the failure was detected.

- **Daemon offline**: The CLI is responding, but the reveil daemon is stopped.
- **Worker ID mismatch**: The target's ID differs from the configured ID. Check the SSH target and the settings on both machines.
- **Disconnected** / **Stale**: The SSH connection dropped, or more than 15 seconds have passed without an update. The plugin tries to reconnect.

Fleet excludes these Workers from slot and run totals until they respond normally again.

## Monitor Fleet from the CLI

On the monitoring machine, you can use the same `fleet.json` without opening Tern. The CLI looks for it next to `config.toml`. If you use `--config` or `REVEIL_CONFIG` to select a different config file, put `fleet.json` next to that file. The monitoring machine does not need a running reveil daemon if it only monitors Workers.

```sh
reveil fleet status
reveil fleet dashboard
reveil fleet attention
reveil fleet doctor
reveil fleet schedule --next 12h
```

`status` shows run slots, the queue, a breakdown of items needing attention, and the last response in a single snapshot. `dashboard` and `status --watch` update the same view every 5 seconds. Press Ctrl-C to exit. `attention` and `doctor` also support `--watch`. Combine it with `--json` to print one line of JSON per update.

In `attention`, `REPLY` means awaiting a reply, `RECOVERY` means awaiting recovery, and `REVIEW` means manual review. `CHECK` means a PR check failed, `CLOSED` means the PR closed without merging, and `UNKNOWN` means unclassified. `MERGE` means awaiting merge and does not count toward the number of items needing attention or the longest wait, `OLDEST`. A `-` marks a breakdown that an older Worker cannot report. To investigate a specific run, use `reveil attention` on that Worker.

`doctor` checks the SSH connection, CLI, daemon, and Worker ID in that order. It also reports `FAIL` if the CLI and daemon versions differ. A one-time diagnostic exits with code 1 if any check reports `FAIL`. `doctor --watch` tracks the last successful response and the reconnect count only while the command is running. If it connects to the wrong machine or authentication fails, first compare the `id` in `fleet.json` with the SSH target.

## Forecast load per Worker

`reveil fleet schedule --next 12h` calculates the same forecast as [`schedule --group-by hour --estimate-load`](cli/analytics.md#analyze-run-history-and-schedules) for each Worker and orders the results using the monitoring machine's time zone. `--next` defaults to `24h` and accepts durations from 1 second to 366 days, in whole seconds. Update the CLI and daemon on each Worker before using it.

`Use` is the estimated slot utilization, `Queue` is the average number of runs waiting during that time window, and `Wait` is their cumulative wait time. `At limit` identifies time windows when slots or resources reach their limits. `No estimate` marks scheduled occurrences that could not be estimated. Spare capacity on another Worker does not reduce wait times. Fleet does not move tasks, and the forecast assumes that every run executes on the Worker that schedules it, even if the task names [other workers](delegation.md).
