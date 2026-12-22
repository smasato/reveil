# トラブルシューティング

異常や停止の原因を調べるときは、まず `reveil doctor` と `reveil status` で環境と稼働状況を確認します。

## 環境を診断する

`reveil doctor` で設定、SQLite、LaunchAgent、デーモンとの通信、ツール、Tern への接続を確認します。タスクの実行、fetch、worktree の作成、omp の起動は行いません。

```sh
reveil doctor
reveil --json doctor
reveil doctor --login-shell
reveil doctor --test-notification
```

- `ok` は正常、`notice` は環境の違いなどの注意点、`problem` は異常、`unchecked` は未確認です。`problem` が 1 件でもあれば終了コード 1、なければ 0 です。**未確認は正常を意味しません。**
- デーモン停止中は、デーモン側のツールと Tern の接続を確認できません。起動中なら、そのプロセスから `git`、`wt`、Tern を調べます。PR のマージ後に自動解除するタスクがある場合は `gh` も調べます。
- LaunchAgent に登録した `PATH` と、稼働中のデーモンの `PATH` は別に調べます。手元で使える `wt` が登録先で見つからない場合は、意図した `PATH` のシェルから `reveil service restart` で登録を更新してください。
- `--login-shell` を付けたときだけ、CLI のログインシェルで `command -v omp` を実行します。シェルの起動ファイルも実行されます。Tern 内の認証やモデルへの接続は検査しません。
- `--test-notification` を付けたときだけ、指定した設定と状態ディレクトリのデーモンからテスト通知を 1 件送ります。デーモンを確認できないときは送信しません。`--json` では `notification_test` の `status` と、送信失敗時の `kind` を確認できます。

## 症状別の確認と対処

キューと停止理由は `reveil status`、個別の実行は `reveil show RUN_ID` で確認します。

| 症状 | 確認と対処 |
| --- | --- |
| `config_error` がある | `reveil config check` で対象ファイルを特定して修正します。正常な設定を読み込むと新規実行を再開します。 |
| `queued` のまま、`backend_uncertain` が `true` | Tern に接続できないか、追跡中の実行を確認できません。Tern の起動と `tern` のパスを確認します。復旧前に[開始期限](scheduling/index.md#キューの開始期限)に達した予定は見送ります。 |
| 手動実行が `state_changed` または開始前に `cancelled` | [実行時の設定](cli/automation.md#実行前の確認と条件付き操作)が変わっていないか、エラーまたは `summary` にある項目を `reveil task show TASK --explain` で確認します。 |
| `task_config_errors` がある | 該当タスクの設定を直し、`reveil config check` で確認します。ほかのタスクは動作を続けます。 |
| `dispatch_suspensions` に停止理由がある | 対象のタスク、リポジトリ、共通環境のどこで起動が失敗したか確認し、原因を直して[該当範囲だけ再開](#起動失敗による停止を解除する)します。 |
| fetch や `wt` の準備で `failed` | `setup.log` でリモート、ブランチ、認証、フックの承認を確認します。タブも worktree も作る前の失敗なら `clear` は不要です。 |
| 指示の送信に失敗した | 自動で再送しません。omp が待機中で会話にメッセージがなく、安全にタブを閉じられた場合は `failed` として片付け、ロックを解除します。送信の有無が不明なら、会話とイベントを確認してから復旧します。 |
| Tern 再起動後に `interrupted` になった | Tern の自動復元では omp を再起動しません。元の会話と worktree を確認し、`reveil resume RUN_ID` を使います。 |
| `Unix socket path is too long` | `daemon.sock` を含むパスを 104 バイト未満にします。CLI とデーモンの両方で短い `--state-dir` を指定してください。 |

## 起動失敗による停止を解除する

同じ範囲で起動が 3 回連続で失敗すると、その範囲の未開始のキューを取り消します。停止中の定期実行は `skipped` になり、手動の `run` も受け付けません。既に進行中の作業は中断しません。`reveil --json status` の `dispatch_suspensions` に範囲 `scope`、対象 `key`、理由 `reason`、停止時刻 `since`、失敗回数 `failures` が出ます。

| 失敗した箇所 | 停止範囲 | 原因を直した後の操作 |
| --- | --- | --- |
| タスク固有の起動前チェックを実行できない | `task` | `reveil daemon resume --task TASK` |
| 起点を fetch できない | `repo` | `reveil daemon resume --repo PATH`。`key` に表示されたリポジトリのパスを指定 |
| Tern や omp の共通障害、原因を特定できない起動失敗 | `global` | `reveil daemon resume`。全体停止の理由は `dispatch_suspended` にも表示 |

起動前チェック自体が実行でき、終了コードで失敗を報告した場合は、その回だけ見送ります。起動に成功すると、そのタスクとリポジトリ、共通環境の停止前の失敗回数をリセットします。別のリポジトリでの成功は、そのリポジトリ以外の fetch 失敗回数に影響しません。

停止状態と失敗回数は再起動後も残ります。複数の停止がある場合はそれぞれを解除してください。引数なしの `daemon resume` は全体停止だけを解除します。見送った予定は再実行しません。
