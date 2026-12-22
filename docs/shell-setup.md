# シェル補完

`reveil completion SHELL` で補完スクリプトを出力します。対応シェルは `bash`、`elvish`、`fish`、`nu`、`powershell`、`zsh` です。

## zsh での設定例

たとえば次のように補完ファイルを作ります。

```sh
mkdir -p "$HOME/.zfunc"
reveil completion zsh > "$HOME/.zfunc/_reveil"
```

`~/.zshrc` で `compinit` より前に `fpath` を設定し、新しいシェルを開きます。既に `compinit` を呼んでいる場合は 1 行目だけ追加します。

```zsh
fpath=("$HOME/.zfunc" $fpath)
autoload -Uz compinit
compinit
```

## 動的補完の動作

補完は設定と SQLite を直接読みます。デーモンは不要です。`--config` / `--state-dir` を使う場合は、補完したい引数より前に指定してください。

- `task enable` は無効なタスク、`task disable` は有効なタスクを候補にします。`run` は両方、`history` は設定から削除したタスクも対象です。
- `task reschedule --clear` の後では、現在も有効な変更があるタスクだけを候補にします。
- `task follow-up cancel TASK` の後では予約中のキーを、`TASK KEY --if-reservation` の後ではその予約 ID を補完します。
- `resume`、`interrupt`、`clear` は操作に応じて実行 ID を絞ります。`lock release NAME --run` ではそのロックの保持者を補完します。
- `config set` / `task set` は編集できるキーと、真偽値や `thinking` の候補を表示します。`run --thinking` も推論レベルを補完します。`task add --file` は既存のタスクファイル名を補完します。`repo` に相対パスを入力して補完すると、設定に保存できる絶対パスを提示します。
