# reveil documentation

The guides under `docs/` are organized by topic.

## Contents

### Getting started

- [Installation](installing.md): Requirements, building from source, and what to check before upgrading.
- [Quickstart](getting-started.md): Create a task, start the daemon, try a manual run, and enable the schedule.
- [Shell completion](shell-setup.md): Set up `reveil completion` and see how dynamic suggestions work.

### Configuration

- [Configuration](configuration.md): File layout, precedence, validation, editing, and how the daemon reloads changes.
- [Configuration reference](configuration/reference.md): All fields in `[settings]`, `[tasks.<key>]`, and `[defaults]`.
- [Task files and snippets](configuration/tasks-and-snippets.md): Use `tasks/*.toml`, `[prompt]`, and `{{include}}` with `snippets/*.md`.

### Scheduling and run controls

- [Scheduling](scheduling/index.md): RRULE, `dtstart`, start deadlines, last checks, schedule overrides, and how omp can set the next run.
- [Preflight checks and change detection](scheduling/preflight.md): `probe`, `preflight`, `worktree_preflight`, screening slots, per-candidate records, key comparisons, `inputs`, and `sources`.
- [Task memory and follow-ups](scheduling/continuity.md): How to use `memory`, `hold`, and `follow_up`.
- [Concurrency and locks](scheduling/concurrency.md): Overall concurrency limits, `resource_limits`, and named locks.
- [Cost budgets and usage adjustments](scheduling/budgets-and-usage.md): Daily and weekly budgets per task and how `[usage]` defers runs or pulls them forward.
- [Run tasks on another machine](delegation.md): Lend runs to a worker with `workers` and `[worker]`, choose the machine for a manual run, and what happens when a worker goes offline.

### Runs and recovery

- [Running tasks in Tern](runs/index.md): Worktrees and branches, conversations and tabs, and timeouts.
- [Results, recovery, and cleanup](runs/recovery.md): Run states, resuming and clearing runs, reports, automatic cleanup, inspecting remaining worktrees, and clearing runs after a PR merges.

### Dashboard and Fleet

- [Tern dashboard](dashboard.md): `reveil ui` tabs, Insights, Timeline, pending approvals, and keyboard shortcuts.
- [Tern workers and Fleet](fleet.md): Individual worker widgets, aggregation with `fleet.json`, CLI monitoring, and load forecasts.

### CLI and automation

- [CLI reference](cli/index.md): Commands, output formats, key `--json` fields, errors, and saved results.
- [Scripting and conditional operations](cli/automation.md): `attention`, event and history filters, `--if-guard`, `--idempotency-key`, temporary model overrides, and `wait`.
- [Run analytics, forecasts, and reports](cli/analytics.md): `insights`, `schedule --estimate-load`, `simulate`, and daily and weekly reports.

### Operations and support

- [Run the daemon with launchd](daemon.md): Install, update, or remove the LaunchAgent and resolve registration conflicts.
- [Storage paths and data compatibility](directories.md): XDG settings, state directory layout, and SQLite schema compatibility.
- [Notifications](notifications.md): Which events trigger macOS notifications, how the outbox retries or discards them, test notifications, and `status.outbox`.
- [Troubleshooting](troubleshooting.md): `reveil doctor`, checks and fixes by symptom, and how to lift a suspension after startup failures.

### Development

- [Development](development.md): Rust 2024, `mise.toml` tasks, `hk`, and building with the macOS SDK.

## Where to document changes

- Keep the overview, short quickstart, common commands table, and links to all guides in the root [README.md](../README.md).
- Document each detailed specification or setting once, on the relevant feature page. Link to it from other pages with relative `.md` links.
- When adding or moving a page, update the links here and in the root [README.md](../README.md).
