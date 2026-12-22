# スクリプト実行と条件付き操作

スクリプトやエージェントから reveil を安全に参照・操作するための絞り込み、ページング、条件付き実行、待機方法です。基本のコマンドと `--json` のエラー形式は[CLI リファレンス](index.md)を参照してください。

## 対応が必要な実行を調べる

```sh
reveil --json attention
reveil --json show RUN_ID --events-only
reveil --json task list --summary
reveil --json task list --fields id,enabled,model,next_run
```

`attention` は Tern の **Needs action** と同じ基準で実行を選びます。各行の `run_id`、`task_id`、`status`、`segment`、`summary`、`artifacts` に加えて、`blocks_task` で次の実行を妨げているか、`available_actions` で操作候補を確認できます。デーモン停止中は保存済みの状態を使い、操作候補は空になります。

`category` は `needs_reply`（返答や判断待ち）、`needs_recovery`（失敗などからの復旧待ち）、`check_unavailable`（PR の確認に連続失敗）、`manual_review`（PR の手動確認が必要）、`pr_closed`（未マージで終了）、`unclassified`（返答待ちかマージ待ちか未確認）のいずれかです。`attention --all` は追跡中の `waiting_for_merge`（マージ待ち）と `released`（解除済み）も含めます。

ツールの承認待ちも `needs_reply` です。詳細を取得できた場合、`reveil --json attention` の行と `status`、`show` の実行に `approval` が付きます。`tool` はツール名、`target` は判別できた操作、`requested_at` は拡張が要求を受けた時刻、`pending` は未回答の件数です。複数あるときは最も古い要求を表示します。

承認の詳細には、あらかじめ許可したツール名と Git・GitHub の操作名だけを使います。判別できない項目は `null` です。コマンド全文、引数、承認画面の本文は転記しません。古い拡張などで詳細を取得できない場合は、対象の Tern タブで確認してください。

`task list --summary` はタスクキーごとに `id`、`enabled`、`model`、`next_run`、`last_status`、`source` を返し、プロンプトを省きます。`--fields` で必要な項目だけを選べます。

## 実行のイベントを絞り込む

`show RUN_ID` は実行と全イベントを返します。イベントの合計がデーモンの 1 応答の上限（4 MiB）を超えても、CLI が分けて読み込みます。実行のスナップショットが不要なら、`--events-only` に `--fields` を付けると取得量を減らせます。

```sh
reveil --json show RUN_ID --events-only --fields at,kind,reason,status
reveil --json show RUN_ID --events-only --page --limit 50 --fields at,kind,reason
reveil --json show RUN_ID --events-only --cursor CURSOR --limit 50 --fields at,kind,reason
```

- `--events-only` は古い順のイベント配列を返します。`--limit N` で先頭から N 件に絞れます。N は 1 以上です。
- `--page` または `--cursor` を付けると `{"events": [...], "next_cursor": ...}` を返します。既定は 20 件です。`next_cursor` が `null` になるまで、同じ実行 ID に対して続きを取得できます。
- `--fields` にはイベント直下の `version`、`kind`、`at`、`status`、`reason`、`run`、`window`、`remaining`、`resets_at`、`follow_up`、`fingerprint`、`due_at`、`source_run`、`base_sha`、`data` を指定できます。そのイベントにない項目は `null` です。
- `show` で `--limit`、`--page`、`--cursor`、`--fields` を使うには `--events-only` が必要です。

## 履歴を絞り込む

```sh
reveil --json history --since 7d --status failed,timed_out --all --fields id,task_id,status,summary
reveil --json history TASK --time-field first_result_at --since 2026-11-01T00:00:00Z --until 2026-12-01T00:00:00Z
reveil --json history --reason preflight_unchanged --all
reveil --json history --needs-action --agent-started
```

- `--since` は指定時刻を含み、`--until` は含みません。RFC 3339 の時刻か、現在からさかのぼる期間（`7d`、`90m` など）を指定します。
- `--time-field` は絞り込みと降順の並べ替えに使う時刻です。既定は `created_at`。`finished_at` は直近の区間の終了時刻、`first_result_at` は最初に終了を記録したイベントの時刻で、再開しても変わりません。指定した時刻のない実行は除きます。
- `--status` は列挙した状態のいずれか、`--reason` は指定した `kind` のイベントがある実行を選びます。たとえば `--reason pr_closed` は PR を再オープンした後も該当します。現在も対応が必要な実行には `--needs-action` を使います。`--agent-started` は omp を起動した実行だけを選びます。
- 既定では条件に合う最新 20 件を配列で返します。`--limit N` で件数を変えられます。`--all` は `--limit` を無視して全件を取得します。
- `--fields` を指定すると、必要な項目だけを取得します。実行の各項目に加え `first_result_at`、[`start_deadline`](../scheduling/index.md#キューの開始期限)、`auto_clear_candidate`、`pr_closed_unmerged`、`pr_check` を指定できます。デーモン停止中は開始期限と PR 監視の 3 項目が `null` です。列名が空または不明なら、該当する実行がなくても `invalid_arguments` です。

大量の履歴を少しずつ取得する場合は、`--all` の代わりに `--page` を使います。次の例は最後のページです。

```sh
reveil --json history --page --limit 100 --fields id,status
```

```json
{"runs":[{"id":"01KEXAMPLE","status":"success"}],"next_cursor":null}
```

`next_cursor` が文字列なら、同じ条件に `--cursor` とその値を付けて続きを取得します。取得中に対象期間を動かしたくない場合は、`--since` と `--until` に絶対時刻を指定してください。

## 実行前の確認と条件付き操作

`run --dry-run` は設定、実行停止の有無、タスクのロックを調べます。`would_enqueue: true` はキューに入れられるという意味で、すぐに実行できる保証ではありません。キューへの追加、起動前チェック、worktree の作成は行いません。

確認した設定でだけ実行したい場合は、まず結果を保存し、リポジトリ、起点のブランチ、モデルなどを確認します。

```sh
preview=$(reveil --json run readme-check --dry-run) && printf '%s\n' "$preview"
```

実行すると決めたら、同じシェルで保存済みの `guard` を渡します。この例では `jq` を使います。実行直前に `--dry-run` をやり直すと、確認後の変更を検知できません。

```sh
guard=$(printf '%s\n' "$preview" | jq -ce '.guard') &&
  reveil --json run readme-check --if-guard "$guard"
```

- 受付時に設定が違えば `state_changed` と変更項目を返し、キューに追加しません。`reveil ui` の **Run now** は確認画面を開いたときの設定を使って照合します。
- 受付後は `--if-guard` を省いた手動実行も起動前に照合します。待機中に設定が変われば `cancelled` にしてロックを解放し、通知します。`show RUN_ID` の `summary` で変更項目を確認してから実行し直してください。

照合するのは展開後のプロンプト、起動前チェック、起点のブランチ、`timeout`、リソース、Tern セッションなどの実効値です。説明文や実行枠の空き状況は含みません。ブランチの先端のコミットや `inputs` に指定したファイルの内容を固定する機能ではありません。

応答を受け取れなかった `run` を安全に再試行するには、最初の要求から `--idempotency-key` を付けます。

```sh
reveil --json run readme-check --idempotency-key deploy-20261222-1
```

- 同じキーの要求は、最初に作った実行を返します。実行が終わった後や、デーモンの再起動後、設定の変更後も新しい実行は作りません。`replayed` は、既存の実行を返したときに `true` です。`status` で現在の状態を確認してください。
- 同じキーでタスク、`--model`、`--thinking` を変えると `invalid_arguments` です。もう一度実行したいときは新しいキーを使います。キーに期限はありません。
- キーは全タスクで共通です。先頭は ASCII 英数字、以降は ASCII 英数字と `-`、`_`、`.`、`:` で、最大 128 バイトです。
- `--if-guard` と併用できます。要求が拒否されて実行を作らなかった場合、キーは使用済みになりません。`--dry-run` とは併用できません。

次の操作でも、待機と状態の確認を組み合わせられます。

```sh
reveil --json wait RUN_ID --timeout 30m
reveil --json clear RUN_ID --if-status failed --if-segment 1
```

`interrupt`、`clear`、`resume` は `--if-status` と `--if-segment` を単独でも併用でも指定できます。指定した値と操作時の状態が違えば、デーモンは操作せず `state_changed` を返します。たとえば `interrupt RUN_ID --if-status working` は、中断前の確認で承認待ちに変わっていれば `Esc` を送りません。`attention` や `show` で新しい状態を確認してから操作を選び直してください。

条件を省略しても、現在の状態で許されない操作はできません。たとえば、取り消した実行にもう一度 `interrupt` を指定しても、履歴は `cancelled` のままです。

## モデルと推論レベルを一時的に変える

`run` に `--model` と `--thinking` を付けると、その実行だけに使います。設定ファイルは変わらず、次の定期実行や追加確認はタスクの設定で動きます。

```sh
reveil run readme-check --thinking high --dry-run
reveil run readme-check --thinking high
```

- 省いた項目にはタスクの実効値を使います。`""` を渡した項目は指定を外し、omp の設定に任せます。
- `--dry-run` の `model` と `thinking` は一時指定を反映した値です。omp の設定に任せる項目は `omp default` と表示します。`--json` では `null` です。`guard` はタスクの設定だけを照合します。`--if-guard` で実行するときも、同じ `--model` と `--thinking` を付けてください。
- 結果は通常の手動実行と同じく、引き継ぎ、次回の予定、追加確認に反映されます。ただし `candidates` の判断は保存しません。
- タスクの `fallback_chains` は一時指定したモデルにも適用されます。omp が別のモデルに切り替える場合があります。
- `resume` は保存済みの会話を再開し、`--model` と `--thinking` を omp に渡し直しません。

`--model` の末尾に `:high` などを付けても、タスクに `thinking` があればその値も omp に渡します。推論レベルは `--thinking` で指定してください。

使った指定は `reveil --json show RUN_ID --events-only` の最初のイベントの `settings` で確認できます。タスクの設定と同じ値を指定した場合は、通常の手動実行として扱うため `settings` は付きません。

## 実行の終了を待つ

`wait` は停止処理が終わるまで待ち、実行レコードを返します。終了コードは `success` / `no_changes` なら 0、`attention` なら 4、その他の結果は 1 です。制限時間（既定 30 分）を超えると `wait_timeout` で 124 を返します。待つのをやめるだけで、実行は中断しません。
