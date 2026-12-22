# Installation

Build reveil from source and install it at `~/.local/bin/reveil`.

## Requirements

- macOS, developer tools, and Rust 1.95 or later. The steps below use [mise](https://mise.jdx.dev/) to install the Rust version pinned in [mise.toml](../mise.toml).
- A running instance of Tern. reveil looks for `tern` on `PATH`, then falls back to `/Applications/Tern.app/Contents/MacOS/tern`. It never starts or stops Tern itself.
- A login shell where the user running reveil has authenticated `omp` and can run `git fetch` in the target repository.
- Worktrunk (`wt`) with worktree locations and hooks configured. If you use project hooks, review them in the target repository and approve them with `wt config approvals add`.

The daemon runs `wt` without a terminal and does not pass `--yes`. It sets `REVEIL_RUN=1` for `wt`, so hooks can skip actions meant only for interactive use, such as opening an editor.

## Build from source

Add `~/.local/bin` to `PATH`, then run these commands from the root of the reveil repository:

```sh
mise trust
mise install
mise exec -- cargo build --locked --release
install -d "$HOME/.local/bin"
install -m 755 target/release/reveil "$HOME/.local/bin/reveil"
reveil --version
```

Installing reveil does not start the daemon. If you're upgrading, see [Storage paths and data compatibility](directories.md) and [Update the installed service](daemon.md#update-the-installed-service).

## Next steps

- Try a manual run with the [Quickstart](getting-started.md).
- Set up [shell completion](shell-setup.md).
- [Run the daemon with launchd](daemon.md) to start it automatically at login.
