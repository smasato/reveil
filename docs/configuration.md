# 設定

既定の設定ファイルは `~/.config/reveil/config.toml` です。リポジトリ内の設定は自動探索しません。設定を分ける場合も、ファイルの基準は `config.toml` のあるディレクトリです。保存先の変更方法は[保存先とデータ互換性](directories.md)を参照してください。

## ファイル構成と優先順位

| ファイル | 書ける内容 |
| --- | --- |
| `config.toml` | 全体の `[settings]`、`[usage]`、共通の `[defaults]`、各タスクの `[tasks.<キー>]` |
| `tasks/*.toml` | ファイル内の `[defaults]`、共通の `[prompt]`、各タスクの `[tasks.<キー>]` |
| `snippets/*.md` | 複数のプロンプトから取り込む文章 |

同じキーは **タスク個別の値、タスクファイルの既定値、メイン設定の既定値、組み込みの既定値** の順で優先します。配列は結合せず、配列ごと置き換えます。継承した配列を空にするには `[]` を指定します。

全項目の仕様は[設定項目リファレンス](configuration/reference.md)、複数ファイル分割とスニペットの使い方は[タスクファイルとスニペット](configuration/tasks-and-snippets.md)を参照してください。

## 検証と編集

```sh
reveil config check
reveil config show
reveil --json config show
reveil config set settings max_concurrent 4
reveil task set readme-check timeout 15m
reveil task set readme-check rrule "FREQ=WEEKLY;BYDAY=MO" dtstart "2026-01-05T10:00:00"
```

`config show` はメイン設定、タスクファイル、スニペットの原文を表示します。`--json config show` と `task show TASK` では、既定値とスニペットを反映した内容を確認できます。

### 変更前に影響を確認する

書き込む前に、変更後の実効値や予定への影響を確認できます。次の 3 コマンドは設定を書き換えず、デーモンの再読み込みも行いません。

```sh
reveil --json task set docs-review timeout 15m --dry-run
reveil --json config diff --against ./candidate/config.toml
reveil --json config affected --snippet read-only
```

`task set` には `FIELD VALUE` の組を続けて指定できます。全項目をまとめて検証し、1 回で保存します。1 つでも誤りがあれば何も変更しません。`--json` の結果は、1 項目なら `field` と `value`、複数なら `changes` に並びます。`-` で始まる値を渡すときは、`--dry-run` などのフラグを先に書き、タスクキーの前に `--` を置いてください。

`task set --dry-run` は実際の編集と同じ検証を行います。`file_changed` はファイルの内容が変わるか、`changed` は実効値が変わるかを示します。`config diff` は現在の設定を `before`、比較先を `after` として、それぞれの設定ファイルの隣にある `tasks/` と `snippets/` も読みます。

両コマンドとも `settings` と `tasks` に差分、`next_runs` に次回予定の変更、`lost_overrides` に取り消される保存済みの次回指定とその理由を返します。変更時刻を過ぎた指定も、設定の変更で破棄される場合は `lost_overrides` に残ります。

`lost_context` には、引き継ぎ、追加確認、保留中の PR の記録を失うタスクだけが並びます。たとえば次の結果では、`docs-review` を無効にすると `pr-123-ci` の予約は取り消されますが、引き継ぎは残ります。

```json
{"lost_context": [{"task": "docs-review", "memory": false, "follow_up_keys": ["pr-123-ci"], "held_pr": null}]}
```

`memory` はタスクの削除で引き継ぎを破棄するかどうかを示し、本文は表示しません。`held_pr` はタスクの削除で記録を失う PR の URL です。PR 自体は閉じません。JSON の `lost_context` は破棄対象がなければ `[]`、保存状態を読み取れなければ `null` です。通常の出力では読み取り失敗を `unavailable` と表示します。

`config affected` の使い方は[タスクファイルとスニペット](configuration/tasks-and-snippets.md#参照中のタスクを調べる)を参照してください。起動数や費用への影響を見積もるには [`reveil simulate`](cli/analytics.md#設定変更の影響を見積もる) を使います。

### 継承元とプロンプトの組み立てを調べる

意図した設定が反映されないときは、`--explain` で各項目の実効値と採用元を確認します。たとえば[タスクファイルとスニペット](configuration/tasks-and-snippets.md)の例では、`timeout` は `tasks/review.toml` の `[defaults]`、`sources` はタスク自身の値です。

```sh
reveil task show docs-review --explain
reveil --json task show docs-review --explain
```

`SOURCE` にはファイル名、行番号、設定の範囲を表示します。ファイルに指定がなければ `built-in` または `omp defaults` です。表に続いて `header`、本文、`footer` と各 `include` の参照先を順に示し、最後に展開後のプロンプトを表示します。デーモンや履歴は不要です。

### タスクの追加・更新・削除

次は対象リポジトリのルートで、無効なタスクを `tasks/checks.toml` に追加する例です。`--file` を省くとメイン設定に追加します。

```sh
reveil task add weekly-check --file checks \
  --repo "$PWD" --base-branch main \
  --prompt "README.md に記載されたテスト手順を要約してください。" \
  --rrule "FREQ=WEEKLY;BYDAY=FR" --dtstart "2026-01-02T17:00:00"
```

`task set`、`task enable`、`task disable`、`task remove` は定義元のファイルを更新します。`reveil task remove TASK` は確認後に設定だけを削除し、履歴は残します。非対話で削除する場合は `--yes` が必要です。

`config set` と `task set` はコメントを保持し、全ファイルを合わせて検証してから書き込みます。`model`、`thinking`、`max_start_delay`、`max_unchecked` は値に `""` を渡すと個別指定を外せます。継承元に値があればその値に戻ります。`[usage]`、`resource_limits`、`resources`、`advisor_model`、`fallback_chains`、各段階の起動前チェック、`sources`、`inputs`、`budget`、`usage_defer`、`pull`、`auto_clear_merged_pr` は TOML を直接編集してください。

## 再読み込みとエラーの扱い

デーモンはファイルの追加・削除も含めて設定を再読み込みします。`[tasks.TASK]` の中の誤字、値の型違い、無効な予定などは、そのタスクだけを停止します。`status` の `task_config_errors` にタスク名と理由が出ます。設定を直すと再読み込みで復帰します。修正中は、保存済みの引き継ぎや追加確認をタスク削除として破棄しません。

TOML の構文エラー、タスクキーの重複、共通設定の誤りなどは設定全体のエラーです。起動時には設定を受け付けず、稼働中は `config_error` に理由を表示して新規実行を止めます。`config check` と書き込み前の検証は、個別のタスクの誤りもエラーにします。`config edit` は保存後に検証するため、修正後に再度 `config check` を実行してください。chezmoi などで配布する場合は、配布先ではなく管理元を編集します。
