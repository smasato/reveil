# Quickstart

Run a task once by hand to summarize the setup instructions in a README. You'll enable the schedule at the end. [Install reveil](installing.md) and start Tern first.

## 1. Create a task

Run these commands from **the root of the target repository**, which must contain `README.md`. If you use a base other than `origin/main`, adjust `--base-remote` and `--base-branch`.

```sh
reveil config init
```

Skip `init` if `~/.config/reveil/config.toml` already exists. `task add` adds the task to this file with scheduling disabled.

```sh
reveil task add readme-check \
  --repo "$PWD" --base-remote origin --base-branch main \
  --timezone Asia/Tokyo --rrule "FREQ=DAILY" --dtstart "2026-01-01T09:00:00" \
  --timeout 10m \
  --prompt "Read only README.md and briefly summarize the setup instructions in Japanese.
Do not modify files, run scripts, install anything, commit, or push.
If you can verify the instructions, report no_changes and use the summary field for your response.
Otherwise, explain why you could not verify them instead of reporting success."

reveil config check
reveil task show readme-check
```

`config check` validates the entire configuration. A manual run tests access to the remote, `wt` hooks, and whether omp starts.

## 2. Start the daemon

Run the following command in a second terminal and leave it running. Skip this step if the daemon is already running. Two daemons cannot share a configuration file or state directory.

```sh
reveil daemon run
```

## 3. Run the task and inspect the result

In the original terminal, run:

```sh
reveil daemon status
reveil run readme-check
```

`run` queues the run and returns immediately. Replace `RUN_ID` below with the `id` it prints.

```sh
reveil wait RUN_ID
reveil show RUN_ID
```

The run succeeded if `status` is `no_changes` and `summary` contains the requested summary. You can still view the history with `reveil history readme-check` after the tab closes. If the run stalls, see [Results, recovery, and cleanup](runs/recovery.md).

## 4. Enable scheduled runs (optional)

If you only wanted to try a manual run, stop the daemon you started in step 2 with `reveil daemon stop`. To run the task every morning at 9:00 Japan time, enable its schedule:

```sh
reveil task enable readme-check
reveil task list
```

`NEXT RUN` uses your terminal's local time. To start the daemon automatically at login, see [Run the daemon with launchd](daemon.md).

Use `reveil task disable readme-check` to stop future scheduled runs. This does not interrupt work already in progress.

## Next steps

- To split your configuration across files and reuse snippets, see [Configuration](configuration.md) and [Task files and snippets](configuration/tasks-and-snippets.md).
- For everyday monitoring and controls, see the [Tern dashboard](dashboard.md) and [CLI reference](cli/index.md).
- To skip runs when nothing has changed, see [Preflight checks and change detection](scheduling/preflight.md).
