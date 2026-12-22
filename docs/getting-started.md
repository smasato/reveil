# クイックスタート

README のセットアップ手順を要約するタスクを手動で 1 回だけ試します。定期実行は最後に有効にします。事前に[インストール](installing.md)を済ませ、Tern を起動しておいてください。

## 1. タスクを作る

`README.md` がある**対象リポジトリのルート**で実行します。`origin/main` 以外を使う場合は `--base-remote` と `--base-branch` を変更してください。

```sh
reveil config init
```

`~/.config/reveil/config.toml` が既にある場合は `init` を省きます。`task add` は定期実行を無効にした状態で、このファイルにタスクを追加します。

```sh
reveil task add readme-check \
  --repo "$PWD" --base-remote origin --base-branch main \
  --timezone Asia/Tokyo --rrule "FREQ=DAILY" --dtstart "2026-01-01T09:00:00" \
  --timeout 10m \
  --prompt "README.md だけを読み、セットアップ手順を日本語で短く要約してください。
ファイルの変更、スクリプトの実行、インストール、コミット、push はしないでください。
確認できたら no_changes で報告し、summary に要約を入れてください。
確認できなければ成功扱いにせず、理由を報告してください。"

reveil config check
reveil task show readme-check
```

`config check` は設定全体を検証します。リモートへの接続、`wt` のフック、omp の起動は手動実行で確認します。

## 2. デーモンを起動する

別のターミナルで次のコマンドを実行し、起動したままにします。既に常駐している場合は次に進んでください。同じ設定ファイルまたは状態ディレクトリを使うデーモンは多重起動できません。

```sh
reveil daemon run
```

## 3. 手動で実行して結果を見る

元のターミナルで実行します。

```sh
reveil daemon status
reveil run readme-check
```

`run` は実行をキューに追加し、完了を待たずに戻ります。表示された `id` で次の `RUN_ID` を置き換えてください。

```sh
reveil wait RUN_ID
reveil show RUN_ID
```

`status` が `no_changes` で、`summary` に要約があれば成功です。タブが閉じた後も `reveil history readme-check` で履歴を確認できます。進まない場合は[結果・復旧・片付け](runs/recovery.md)を参照してください。

## 4. 定期実行を有効にする（任意）

試すだけなら `reveil daemon stop` で手順 2 のデーモンを終了します。毎朝 9 時（日本時間）に実行するには、次のコマンドで予定を有効にします。

```sh
reveil task enable readme-check
reveil task list
```

`NEXT RUN` は端末の現地時刻です。ログイン時にデーモンを自動起動するには、[launchd による常駐](daemon.md)に進んでください。

定期実行だけを止めるには `reveil task disable readme-check` を使います。既に始まった作業は止まりません。

## 次のステップ

- 複数ファイルの分割や共通スニペットの使い方は、[設定](configuration.md)と[タスクファイルとスニペット](configuration/tasks-and-snippets.md)を参照してください。
- 日々の確認や操作は、[Tern のダッシュボード](dashboard.md)と[CLI リファレンス](cli/index.md)を参照してください。
- 変更がない回を省く方法は、[起動前チェックと差分判定](scheduling/preflight.md)を参照してください。
