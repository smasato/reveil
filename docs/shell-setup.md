# Shell completion

`reveil completion SHELL` prints a completion script for `bash`, `elvish`, `fish`, `nu`, `powershell`, or `zsh`.

## Set up zsh

Create a completion file:

```sh
mkdir -p "$HOME/.zfunc"
reveil completion zsh > "$HOME/.zfunc/_reveil"
```

Set `fpath` before `compinit` in `~/.zshrc`, then open a new shell. If you already call `compinit`, add only the first line.

```zsh
fpath=("$HOME/.zfunc" $fpath)
autoload -Uz compinit
compinit
```

## How dynamic completion works

Completion reads the configuration and SQLite database directly. It doesn't need a running daemon. If you use `--config` or `--state-dir`, put them before the argument you want to complete.

- `task enable` suggests disabled tasks, and `task disable` suggests enabled tasks. `run` suggests both. `history` also includes tasks removed from the configuration.
- After `task reschedule --clear`, completion lists only tasks with an active schedule override.
- After `task follow-up cancel TASK`, completion suggests keys for pending follow-ups. After `TASK KEY --if-reservation`, it suggests the matching reservation ID.
- `resume`, `interrupt`, and `clear` suggest only run IDs eligible for that action. `lock release NAME --run` suggests the run that holds the lock.
- `config set` and `task set` suggest editable keys and values for booleans and `thinking`. `run --thinking` also suggests reasoning levels. `task add --file` suggests existing task filenames. If you enter a relative path for `repo`, completion suggests an absolute path you can save in the configuration.
