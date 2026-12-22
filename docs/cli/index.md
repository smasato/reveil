# CLI リファレンス

`TASK` は設定のタスクキー、`RUN_ID` は 1 回の実行の ID です。同じタスクでも実行ごとに ID が変わります。`resume` は同じ ID のまま作業を続けます。全サブコマンドとオプションは `reveil --help` または `reveil COMMAND --help` で確認できます。

スクリプトからの条件付き操作や絞り込みは[スクリプト実行と条件付き操作](automation.md)、集計・予測・レポートは[実績分析・予測・レポート](analytics.md)、シェル補完は[シェル補完](../shell-setup.md)を参照してください。

## よく使うコマンド

| コマンド | 目的 |
| --- | --- |
| `reveil task list` | タスクを次回の実行時刻順に見る |
| `reveil task show TASK` | 設定、展開後のプロンプト、次回の予定、[最後に確認できた時刻](../scheduling/index.md#タスクの最終確認)、直近 10 件の履歴を見る |
| `reveil run TASK --dry-run` | 起動せずにキューに追加できるか調べ、[確認した設定で実行する](automation.md#実行前の確認と条件付き操作)ための情報を得る |
| `reveil run TASK` | 定期実行の有効・無効を問わず 1 回実行する |
| `reveil run TASK --model MODEL --thinking LEVEL` | [モデルと推論レベルをその実行だけ変える](automation.md#モデルと推論レベルを一時的に変える)。片方だけでもよい |
| `reveil status` | 実行枠、キュー、追跡中の実行、設定エラーを調べる |
| `reveil attention` | 人の対応が必要な実行と、可能な操作を見る |
| `reveil history [TASK] [--limit N]` | 新しい順に履歴を見る。既定は 20 件 |
| `reveil show RUN_ID` | 結果、作業場所、成果物、時系列のイベントを見る |
| `reveil interrupt RUN_ID` | 未開始なら取り消し、開始後なら中断する |
| `reveil resume RUN_ID` | 同じ worktree と会話で作業を再開する。`--message TEXT` で[追加の指示](../runs/recovery.md#続けるか次の実行を許可するか)を渡せる |
| `reveil clear RUN_ID` | 作業を再開せず、同じタスクの次の実行を許可する |
| `reveil ui` | [Tern のダッシュボード](../dashboard.md)を開く |
| `reveil fleet dashboard` | [複数の Worker の状況](../fleet.md#cli-で-fleet-を監視する)をターミナルで監視する |
| `reveil doctor` | 設定、常駐環境、ツール、Tern への接続を[診断する](../troubleshooting.md) |
| `reveil doctor --test-notification` | 稼働中のデーモンから macOS に[テスト通知](../notifications.md)を 1 件送る |
| `reveil cleanup list` | [残った worktree](../runs/recovery.md#残った-worktree-を調べる) の場所、経過時間、理由、関連 PR を見る |

## 設定・予定・引き継ぎ・集計・デーモン操作

| コマンド | 目的 |
| --- | --- |
| `reveil config edit` | 設定ファイルを `$VISUAL`、未設定なら `$EDITOR` で開く |
| `reveil task show TASK --explain` | 設定値の継承元とプロンプトの組み立て順を調べる |
| `reveil task enable TASK` / `reveil task disable TASK` | 定期実行を有効・無効にする |
| `reveil task reschedule TASK --after 2h` | [次回だけ予定を変える](../scheduling/index.md#次回実行の変更) |
| `reveil task memory show TASK` | [次の実行への引き継ぎ](../scheduling/continuity.md)を見る |
| `reveil task memory clear TASK` | 実行履歴を残して引き継ぎを削除する。[確認した世代だけを削除](../scheduling/continuity.md#次の実行に判断を残す)するには `--if-source` と `--if-revision` を併用 |
| `reveil task hold show TASK` | [保留中の PR](../scheduling/continuity.md#保留中の-pr-を引き継ぐ) の URL、コミット、理由を見る |
| `reveil task follow-up list TASK` | 予約済みの追加確認のキーと予約 ID を見る |
| `reveil task follow-up cancel TASK KEY --if-reservation ID` | [一覧で確認した予約だけを取り消す](../scheduling/continuity.md#追加確認を予約する) |
| `reveil wait RUN_ID --timeout 30m` | 実行が完了するか、人の対応待ちになるまで待つ |
| `reveil insights --days 7 --compare previous` | 直近 7 日間の実績と費用を前の 7 日間と比べる |
| `reveil schedule --next 24h --group-by hour --estimate-load` | 今後 24 時間の予定と時間帯ごとの負荷を見る |
| `reveil simulate --against ./candidate/config.toml --next 7d` | 設定を変えずに[起動数、混雑、費用を比較する](analytics.md#設定変更の影響を見積もる) |
| `reveil report daily` / `reveil report weekly` | [日次・週次レポート](analytics.md#日次週次レポート)を Markdown または JSON で出す |
| `reveil daemon status` | デーモンの稼働を確認する。停止中は終了コード 1 |
| `reveil daemon stop` | デーモンを正常終了する。実行中の omp は止めない |
| `reveil daemon resume` | 起動失敗による全体停止を解除する。タスク単位なら `--task TASK`、リポジトリ単位なら `--repo PATH` を指定する |
| `reveil cleanup inspect RUN_ID` | worktree を残した理由と再試行の可否を調べる |
| `reveil cleanup retry RUN_ID` | デーモンに安全確認と片付けの再試行を依頼する |

CLI はデーモンを暗黙に起動しません。停止中も設定の確認・編集、保存済みの履歴、`schedule`、`simulate`、`insights`、`report`、`task memory show`、`task hold show`、`task follow-up list` を使えます。実行操作、`run --dry-run`、`status`、次回の変更、引き継ぎの削除、追加確認の取り消し、名前付きロックの操作にはデーモンが必要です。`history` と `show` の取得方法が変わったため、CLI の更新時には[常駐版も更新](../daemon.md#常駐版の更新)してください。

## テキストと JSON 出力

Tern では `task list`、`task show`、`status`、`history`、`show` を表やカードで表示し、すぐにシェルへ戻ります。通常の端末やパイプではテキストになります。Tern でテキストに固定するには `TERN_TSP=0 reveil task list` を使います。

スクリプトでは `--json` を指定します。表で省略された実行 ID や、時刻の表示形式に依存せず参照できます。

| コマンド | 主なフィールド |
| --- | --- |
| `reveil --json config show` | `settings`、タスクキーを添字にした `tasks`。各タスクの `source` は定義元 |
| `reveil --json task list` | タスクキーごとの設定。次回を変更したタスクには `next_run_override` が付く |
| `reveil --json task show TASK` | `task.prompt`、`next_run.at`、`next_run.override`、[`freshness`](../scheduling/index.md#タスクの最終確認)、`memory`、`hold`、`follow_ups`、`history`。履歴の取得失敗時は `history_error` |
| `reveil --json task memory show TASK` | 引き継ぎの内容と `source_run`、`revision`、`updated_at`。[実行内容の変更前](../scheduling/continuity.md#次の実行に判断を残す)に書かれた場合は `task_changed: true` が付く。未保存なら `null` |
| `reveil --json task follow-up list TASK` | `key`、予約 ID の `reservation`、`due_at`、`expires_at`、`attempt`、`reason`、`ref`、`source_run` などを含む配列。予約がなければ `[]` |
| `reveil --json task show TASK --explain` | `task` はタスクキー。`fields.<設定名>.value` と `source`、順序付きの `prompt_parts`。時間の値は秒単位 |
| `reveil --json doctor` | `checks` の各項目に `name`、`status`、`message`。必要に応じて `path`、`hint` |
| `reveil --json run TASK --dry-run` | `would_enqueue`、実行先やモデル、実行枠の使用状況、[設定を照合する `guard`](automation.md#実行前の確認と条件付き操作) |
| `reveil --json status` | `worker_id`、`worker_name`、`runs`、`occupied_slots`、`max_concurrent`、`occupied_preflight_slots`、`max_preflight_concurrent`、`resources`、`overrides`、[`follow_ups`](../scheduling/continuity.md#追加確認を予約する)、[`freshness`](../scheduling/index.md#タスクの最終確認)、`usage`、`budgets`、[`outbox`](../notifications.md)、`config_error`、`task_config_errors`、`dispatch_suspensions`、`dispatch_suspended`、`backend_uncertain`、`observing_since`、`last_observed_at` |
| `reveil --json status --worker` | [Worker](../fleet.md) の識別情報、実行枠、件数、異常の有無。`--watch` を付けると、初回と以後 5 秒ごとに JSON を 1 行ずつ出力 |
| `reveil --json fleet status` | `summary` に応答した Worker の合計、`workers` に設定順の各端末の状態。取得できなかった端末は `online: false` と `problem` を返す |
| `reveil --json fleet doctor` | 各 Worker の `checks` に診断項目 `name`、判定 `result`、詳細 `detail` |
| `reveil --json fleet schedule --next 12h` | `workers` に端末別の予測。各端末の `hours` に時間帯ごとの枠使用率、待ち時間、推定できなかった件数 |
| `reveil --json show RUN_ID` | `run.status`、`run.summary`、`run.approval`、`run.pr_check`、`run.artifacts`、`run.cleanup`、`run.rescheduled`、`events` |
| `reveil --json cleanup list` | 残った worktree ごとの `id`、`task_id`、`worktree`、`branch`、`age_seconds`、`reason`、`pull_requests`、`retryable` など。該当なしなら `[]` |

実行の理由を集計するには、表示文の `events[].reason` ではなく `events[].version` と `events[].kind` を使います。バージョン `1` では、たとえば `usage_pulled_forward` に先取りの判断に使った `window`、残量の百分率 `remaining`、リセット時刻 `resets_at` が付きます。次回の変更が使用量による先送りかどうかは `next_run.override.usage_deferred` で判別できます。

[マージ後の自動解除](../runs/recovery.md#マージ後の自動解除)を使う場合、デーモン稼働中の `status`、`history`、`show` では、マージ待ちの実行に `auto_clear_candidate: true` が付きます。未マージで閉じたことを確認すると `auto_clear_candidate` は `false` になり、`pr_closed_unmerged: true` が付きます。`show` の `events[].kind` には、閉じたときに `pr_closed`、再オープンを確認したときに `pr_reopened` を記録します。

## JSON のエラーと保存結果

`--json` で操作に失敗した場合は、標準出力の `error.code` で原因を判別できます。たとえばタスクがロックされている場合は `blocking_run_id` で先行する実行を調べられます。

```json
{"error":{"code":"task_locked","message":"daemon rejected run: task review is locked by run r1 (Failed); inspect or explicitly clear it","blocking_run_id":"r1","retryable":false}}
```

ほかに `task_not_found`、`run_not_found`、`daemon_unavailable`、`config_invalid`、`resource_exhausted` などがあります。引数の解析エラーは終了コード 2、通常の操作エラーは 1 です。`retryable` は同じ要求を後で再試行できるかを示します。

設定を保存するコマンドでは、`saved: true` とデーモンへの反映結果を別々に確認してください。`reload` は `reloaded`（反映済み）、`not_running`（次の起動時に反映）、`not_requested`（再読み込みを要求せず）、`failed`（反映失敗）のいずれかです。保存後の再読み込みに失敗しても保存は取り消されず、終了コードは 0 です。`reload_error` を確認し、同じ変更を繰り返さずに原因を調べてください。
