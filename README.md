<h1 align="center">
  <img src="docs/public/reveil.svg" alt="reveil logo" width="160" height="160">
  <br>
  reveil
</h1>

<p align="center">
  <a href="docs/installing.md#requirements"><img alt="macOS" src="https://img.shields.io/badge/platform-macOS-416B78?style=for-the-badge"></a>
  <a href="Cargo.toml"><img alt="Rust 1.95 or later" src="https://img.shields.io/badge/Rust-1.95%2B-A44C30?style=for-the-badge"></a>
</p>

<p align="center"><strong>A CLI for scheduling omp runs on your Mac</strong></p>

<p align="center">
  <a href="docs/installing.md">Installation</a> ·
  <a href="docs/getting-started.md">Quickstart</a> ·
  <a href="docs/cli/index.md">CLI</a> ·
  <a href="docs/dashboard.md">Dashboard</a> ·
  <a href="docs/README.md">Documentation</a>
</p>

> [!CAUTION]
> **I built reveil for my own use.**
> It's tailored to my development environment and workflow and isn't intended for general use.

## What is reveil?

reveil sends repository-specific prompts to omp on a schedule.
For example, add this task to `~/.config/reveil/config.toml` to compare the Rust requirements in the README and `Cargo.toml` every weekday at 9:00 a.m.:

```toml
[tasks.rust-version]
repo = "~/src/example"
base_branch = "main"
enabled = true
timezone = "Asia/Tokyo"
rrule = "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"
dtstart = "2026-01-05T09:00:00"
sources = ["Cargo.toml", "README.md"]
prompt = """
Compare the Rust version requirements in Cargo.toml and README.md.
If they differ, report both values and their locations. Do not modify any files.
"""
```

- [Poll for work](docs/scheduling/index.md#poll-for-work). Set `poll_interval` to check for work between scheduled runs or instead of a fixed schedule.
- [Run only when files change](docs/scheduling/preflight.md#run-only-when-matching-files-change). With `sources` set, reveil skips starting omp if neither the files nor the task definition have changed since the last check.
- [Work in a dedicated worktree](docs/runs/index.md#worktree-and-branch). In this example, reveil fetches `origin/main` and starts from the fetched commit. Your local uncommitted changes stay out of the run.
- [Review results in Tern](docs/dashboard.md). reveil opens a tab for each run and saves the result and conversation. If omp needs approval or a reply, reveil leaves the tab open and sends a macOS notification.

You can also prompt omp to update dependencies or open a pull request. reveil has no dedicated PR or CI workflow and no web UI.

## Quickstart

You'll need macOS, a running instance of Tern, an authenticated `omp` installation, and Worktrunk (`wt`). See [Installation](docs/installing.md) for the full requirements.

### 1. Build from source

Add `~/.local/bin` to `PATH`, then run these commands from the root of this repository:

```sh
mise trust
mise install
mise exec -- cargo build --locked --release
install -d "$HOME/.local/bin"
install -m 755 target/release/reveil "$HOME/.local/bin/reveil"
reveil --version
```

### 2. Create a task

Run these commands from the root of a target repository that contains `README.md`. Skip `init` if `~/.config/reveil/config.toml` already exists.

```sh
reveil config init
reveil task add readme-check \
  --repo "$PWD" --base-remote origin --base-branch main \
  --timezone Asia/Tokyo --rrule "FREQ=DAILY" --dtstart "2026-01-01T09:00:00" \
  --timeout 10m \
  --prompt "Read only README.md and briefly summarize the setup instructions in Japanese.
Do not modify files, run scripts, install anything, commit, or push.
If you can verify the instructions, report no_changes and use the summary field for your response.
Otherwise, explain why you could not verify them instead of reporting success."
reveil config check
```

### 3. Start the daemon and run the task once

In a second terminal, start `reveil daemon run` and leave it running. Back in the original terminal, run the task and replace `RUN_ID` with the `id` it prints.

```sh
reveil run readme-check
reveil wait RUN_ID
reveil show RUN_ID
```

### 4. Enable scheduled runs (optional)

```sh
reveil task enable readme-check
reveil task list
```

See the [Quickstart](docs/getting-started.md) for a walkthrough. To start the daemon automatically at login, see [Run the daemon with launchd](docs/daemon.md).

## Common commands

| Command | Purpose |
| --- | --- |
| `reveil task list` | List tasks in order of their next scheduled run. |
| `reveil task show TASK` | Show the configuration, expanded prompt, upcoming runs, last check, and 10 most recent runs. |
| `reveil run TASK --dry-run` | Check whether the run can be queued and get a `guard` without starting it. |
| `reveil run TASK` | Queue a manual run even if scheduling is disabled. |
| `reveil status` | Inspect run slots, the queue, tracked runs, and configuration errors. |
| `reveil attention` | List runs that need human input and the actions available for each. |
| `reveil history [TASK] [--limit N]` | List runs newest first. The default limit is 20. |
| `reveil show RUN_ID` | Inspect the result, working directory, artifacts, and event timeline. |
| `reveil interrupt RUN_ID` | Cancel a queued run or interrupt one already in progress. |
| `reveil resume RUN_ID` | Resume work in the same worktree and conversation. |
| `reveil clear RUN_ID` | Allow the next run of the same task without resuming this one. |
| `reveil ui` | Open the [Tern dashboard](docs/dashboard.md). |
| `reveil fleet dashboard` | [Monitor multiple machines](docs/fleet.md#monitor-fleet-from-the-cli) in the terminal. |
| `reveil doctor` | [Diagnose problems](docs/troubleshooting.md) with the configuration, service environment, tools, and Tern connection. |
| `reveil cleanup list` | Inspect [remaining worktrees](docs/runs/recovery.md#inspect-leftover-worktrees), their age, why they remain, and related PRs. |

See the [CLI reference](docs/cli/index.md) for common commands, daemon requirements, and `--json` output. Use `reveil --help` or `reveil COMMAND --help` for the full list of subcommands and options.

## Documentation

| Topic | Guides |
| --- | --- |
| Getting started | [Installation](docs/installing.md) · [Quickstart](docs/getting-started.md) · [Shell completion](docs/shell-setup.md) |
| Configuration | [Configuration](docs/configuration.md) · [Configuration reference](docs/configuration/reference.md) · [Task files and snippets](docs/configuration/tasks-and-snippets.md) |
| Scheduling and run controls | [Scheduling](docs/scheduling/index.md) · [Preflight checks and change detection](docs/scheduling/preflight.md) · [Task memory and follow-ups](docs/scheduling/continuity.md) · [Concurrency and locks](docs/scheduling/concurrency.md) · [Cost budgets and usage adjustments](docs/scheduling/budgets-and-usage.md) · [Run tasks on another machine](docs/delegation.md) |
| Runs and recovery | [Running tasks in Tern](docs/runs/index.md) · [Results, recovery, and cleanup](docs/runs/recovery.md) |
| Dashboard and Fleet | [Tern dashboard](docs/dashboard.md) · [Tern widgets and Fleet](docs/fleet.md) |
| CLI and automation | [CLI reference](docs/cli/index.md) · [Scripting and conditional operations](docs/cli/automation.md) · [Run analytics, forecasts, and reports](docs/cli/analytics.md) |
| Operations and support | [Run the daemon with launchd](docs/daemon.md) · [Storage paths and data compatibility](docs/directories.md) · [Notifications](docs/notifications.md) · [Troubleshooting](docs/troubleshooting.md) |
| Development | [Development](docs/development.md) · [Documentation index](docs/README.md) |
