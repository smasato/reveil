# Run the daemon with launchd

Register reveil as a LaunchAgent for the logged-in user. You don't need `sudo`. If `daemon run` is running in the foreground, shut it down cleanly with `reveil daemon stop` first.

## Install and manage the service

```sh
"$HOME/.local/bin/reveil" service install
reveil service status
reveil daemon status
```

`service install` registers the absolute path of the binary you run. It creates the plist, registers the service with launchd, starts it, and checks that it responds. Don't install the service from a binary in the build directory.

| Command | Behavior |
| --- | --- |
| `reveil service install` | Register or update the service. Start it if stopped. Leave a healthy service running if the registration hasn't changed. |
| `reveil service status` | Show the plist, registration status, managed daemon status and PID, and log locations. |
| `reveil service restart` | Update the registration and explicitly restart the registered daemon. |
| `reveil service uninstall` | Stop the managed daemon and remove only its registration and the plist it owns. |

The daemon starts at login. launchd restarts it only after an abnormal exit, not immediately after a clean `daemon stop`. Use `service install` or `service restart` to start it again.

**Stopping, restarting, or uninstalling the daemon does not stop running omp processes.** While the daemon is down, it cannot interrupt runs that time out. To stop the work itself, run `reveil interrupt RUN_ID` first and confirm that the run has stopped. Uninstalling the service leaves your configuration, history, conversations, and worktrees intact.

### Restart during a launch

If the daemon stops during the first launch and reveil can confirm that it never sent the prompt to omp, the next daemon marks the run `cancelled` and cleans up its tab and worktree. Before starting over, reveil checks whether the original trigger still applies. For example, if you removed the schedule but kept polling, reveil won't retry a scheduled run as a poll.

A replacement run keeps the original trigger. Manual runs keep their reviewed settings, including `--model`, `--thinking`, and `--worker`. Retrying a poll doesn't count as another detection. A valid follow-up goes back on its timer instead of joining the regular queue. A [run pulled forward](scheduling/budgets-and-usage.md#pull-runs-forward) can only cover its original occurrence. If reveil queues a replacement, `reveil show RUN_ID` on the old run lists the new run ID.

If the tab holds a pane that reveil did not start, or the conversation already has messages, reveil keeps everything and marks the run `interrupted`. Use `reveil resume RUN_ID` to send the prompt. An interrupted `resume` ends the same way. Once reveil may have sent the prompt, it never sends it again on its own.

## Update the installed service

After replacing the binary at the same path, run `reveil service restart`. In this repository, `mise run deploy` builds the release binary, installs it at `~/.local/bin/reveil`, and runs `service restart`. It cannot register the service for the first time.

## Registration details and conflicts

- Each user can register one service. reveil manages `~/Library/LaunchAgents/com.github.smasato.reveil.plist`. Don't distribute a separate copy through your dotfiles or another tool.
- Registration saves the current `PATH` and the absolute paths of the configuration file and state directory. It does not copy the entire shell environment or credentials. If you use nondefault paths, specify the same paths for subsequent commands. Set `REVEIL_CONFIG` and `REVEIL_STATE_DIR` for `mise run deploy`.
- reveil won't overwrite a registration that points to another program, configuration file, or state directory. To switch, run `service uninstall` with the old paths, then `service install` with the new paths. reveil also rejects symlinks and other plists that aren't regular files.
- When taking over an existing registration, reveil preserves `KeepAlive.SuccessfulExit=false` and a positive `ThrottleInterval`. New registrations use a `ThrottleInterval` of 10 seconds. reveil won't overwrite a different restart policy.
