# Storage paths and data compatibility

reveil uses `XDG_CONFIG_HOME` for configuration and `XDG_STATE_HOME` for state. Override the configuration file with `--config` or `REVEIL_CONFIG`, and the state directory with `--state-dir` or `REVEIL_STATE_DIR`. Use the same paths for the CLI and daemon.

## State directory layout

The default state directory is `~/.local/state/reveil/`.

| Relative path | Contents |
| --- | --- |
| `state.sqlite3` | Run state, details of pending approvals, history, events, conversation references, task memory, held PRs and their watch state, scheduled follow-ups, queued notifications and notification diagnostics, budget notification records, schedule progress, startup failures and the scope of suspensions, next-run overrides, named locks, retry keys for manual runs, and runs lent to or taken from [other machines](delegation.md) |
| `daemon.sock` | Unix socket between the CLI and daemon |
| `daemon.log` | LaunchAgent standard output and standard error |
| `runs/RUN_ID/initial-prompt.txt` | Full initial instructions, including where to work and how to report results |
| `runs/RUN_ID/memory.json` | Copy of the task memory passed to preflight checks. reveil creates this file only if there are checks and the memory was written for the current task definition |
| `runs/RUN_ID/candidates.json` | Candidate list written by preflight checks |
| `runs/RUN_ID/pending-candidates.json` | Candidate list passed to omp, excluding candidates already investigated |
| `runs/RUN_ID/*.log` | `probe.log`, `preflight.log`, `setup.log`, `worktree-preflight.log`, and `cleanup.log` |
| `runs/RUN_ID/result.json` | Report for the initial run. After `resume`, the report is in `segment-N/result.json` |
| `runs/RUN_ID/sessions/` | Run conversation files saved by omp. SQLite stores references to them |
| `runs/RUN_ID/origin.json` | How the agent of a run taken from another machine reaches that machine |
| `runs/RUN_ID/launches/` | Per-launch records, `state.json` reported by the extension, and `refusals.jsonl` for rejected restarts |

## Database compatibility

This version reads and writes only SQLite schema **v8**. If it encounters an unsupported database, reveil returns an error and leaves the database untouched. It does not automatically migrate or initialize it. reveil does not automatically delete history, results, or conversations.

Existing v8 history works as is. reveil still uses older events without `kind` for recovery and reporting. If a history entry lacks enough information to match the previous run's task definition, however, reveil does not use that entry to skip launches based on keys or `sources`.
