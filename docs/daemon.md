# launchd による常駐

ログイン中のユーザーの LaunchAgent として登録します。`sudo` は不要です。フォアグラウンドで `daemon run` を起動している場合は、先に `reveil daemon stop` で正常終了してください。

## 登録と操作

```sh
"$HOME/.local/bin/reveil" service install
reveil service status
reveil daemon status
```

`service install` は実行したバイナリの絶対パスを登録し、plist の作成、launchd への登録、起動、応答確認まで行います。ビルドディレクトリのバイナリから登録しないでください。

| コマンド | 動作 |
| --- | --- |
| `reveil service install` | 新規登録または更新。停止中なら起動し、登録に変更がなく正常に動作中なら再起動しない |
| `reveil service status` | plist、登録状態、管理対象デーモンの稼働と PID、ログの場所を確認 |
| `reveil service restart` | 登録内容を更新し、登録済みのデーモンを明示的に再起動 |
| `reveil service uninstall` | 管理対象デーモンを停止し、登録と所有する plist だけを削除 |

ログイン時に起動し、異常終了時だけ再起動します。`daemon stop` で正常終了した直後には再起動しません。再び起動するには `service install` または `service restart` を実行します。

**デーモンの停止・再起動・登録解除では、実行中の omp は止まりません。** 停止中はタイムアウトによる割り込みもできません。作業自体を止める場合は、先に `reveil interrupt RUN_ID` を実行し、停止を確認してください。登録解除後も設定、履歴、会話、worktree は残ります。

## 常駐版の更新

同じパスのバイナリを入れ替えた後は `reveil service restart` を使います。このリポジトリでは `mise run deploy` で release ビルド、`~/.local/bin/reveil` へのインストール、`service restart` をまとめて実行できます。初回登録には使えません。

## 登録内容と競合

- 登録はユーザーごとに 1 つです。plist は `~/Library/LaunchAgents/com.github.smasato.reveil.plist` です。reveil が管理するため、dotfiles などで別途配布しないでください。
- 登録時の `PATH` と設定ファイル・状態ディレクトリの絶対パスを保存します。シェルの環境全体や認証情報はコピーしません。既定以外の保存先を使う場合は、以後の操作でも同じパスを指定します。`mise run deploy` には `REVEIL_CONFIG` / `REVEIL_STATE_DIR` を使います。
- 別のプログラムや異なる設定・状態ディレクトリを指す登録は上書きしません。切り替える場合は元のパスで `service uninstall` を実行した後、新しいパスで `service install` を実行します。シンボリックリンクなど通常ファイルでない plist も拒否します。
- 既存の登録を引き継ぐ場合は `KeepAlive.SuccessfulExit=false` と正の `ThrottleInterval` を維持します。新規登録時の `ThrottleInterval` は 10 秒です。異なる再起動方針は上書きしません。
