# 設定項目リファレンス

`config.toml` と `tasks/*.toml` で指定できる全項目の一覧です。ファイルの構成と優先順位は[設定](../configuration.md)を参照してください。

## `[settings]`

`config.toml` に書き、全タスクに適用します。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `tern_session` | `"reveil"` | 実行タブを置く Tern セッション。なければ作成 |
| `worker_id` | なし | [Worker](../fleet.md) の識別子。英小文字で始まり、英小文字・数字・`-` で 32 文字以内。`status` と `fleet` は予約済み |
| `worker_name` | なし | Widget Bar の表示名。空白のみ・制御文字を除き 64 文字以内。省略時は `worker_id`、両方なければ `Reveil` |
| `max_concurrent` | `2` | 全体の同時実行数。1 以上 |
| `max_preflight_concurrent` | `2` | 実行枠とは別に先行して起動前チェックを走らせる同時実行数。0 以上（`0` で無効） |
| `resource_limits` | `{}` | [リソースごとの同時実行数](../scheduling/concurrency.md)。各値は 1 以上 |

## `[tasks.<キー>]` 専用の項目

次の項目は `[tasks.<キー>]` にだけ書きます。タスクキーは全ファイルで一意にし、ASCII 英数字と `.`、`_`、`-` を使います。ドットを含むキーは `[tasks."deps.api"]` のように引用してください。改名すると別タスクになります。`description` だけを変えても履歴は分かれません。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `prompt` | 必須 | 空でない指示文。複数行の TOML 文字列も使用可 |
| `rrule` | 必須 | `RRULE:` を付けない単一の繰り返し規則 |
| `dtstart` | 必須 | `timezone` 内の基準日時。`YYYY-MM-DDTHH:MM:SS` |
| `enabled` | `false` | 定期実行を有効にするかどうか |
| `description` | 空文字列 | 一覧や補完に表示する説明 |

## `[defaults]` と `[tasks.<キー>]` で共通の項目

次の項目は `[defaults]` と `[tasks.<キー>]` のどちらにも書けます。時間は `"10m"`、`"2h"` などの文字列か正の整数秒で指定します。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `repo` | 必須 | リポジトリの絶対パスまたは `~/` で始まるパス |
| `base_branch` | 必須 | 作業の起点にするブランチ。`main` などを推測しない |
| `base_remote` | `"origin"` | fetch するリモート |
| `timezone` | `"Asia/Tokyo"` | [スケジュール](../scheduling/index.md)に使う IANA タイムゾーン |
| `max_start_delay` | なし | 定期実行と次回変更の予定時刻から、[キューで開始を待てる時間](../scheduling/index.md#キューの開始期限) |
| `timeout` | `"2h"` | 実行枠を確保してからの[制限時間](../runs/index.md#タイムアウト)。準備を含む |
| `max_unchecked` | なし | [最後にタスクを確認できてから](../scheduling/index.md#タスクの最終確認)通知するまでの時間 |
| `model` | omp の設定 | メインのモデル。使用量を判断する場合は `provider/model` 形式で指定 |
| `thinking` | omp の設定 | `off`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`、`auto` |
| `advisor_model` | omp の設定 | advisor のモデル。`provider/model:high` のように推論レベルも指定可 |
| `fallback_chains` | omp の設定 | omp のフォールバック先をモデルやワイルドカードごとに指定するマップ（例: `{ "openai-codex/*" = ["anthropic/claude-opus-5-5:high"] }`） |
| `resources` | `[]` | 実行中に各 1 枠を使うリソース名の配列 |
| `probe` | `[]` | 実行枠と `resources` の確保前の[起動前チェック](../scheduling/preflight.md) |
| `preflight` | `[]` | worktree 作成前の起動前チェック（`resources` なしのタスクは先行枠、`resources` ありのタスクは確保後に実行） |
| `worktree_preflight` | `[]` | worktree 作成後の起動前チェック |
| `sources` | `[]` | [変更を調べるファイル](../scheduling/preflight.md#対象ファイルに変更があるときだけ実行する)の glob 配列。空なら判定しない |
| `inputs` | `[]` | [再判定の対象にする外部ファイル](../scheduling/preflight.md#外部ファイルの変更で再判定する)のパスの配列 |
| `budget` | なし | [タスクごとの費用予算](../scheduling/budgets-and-usage.md#タスクごとの費用予算)。`daily_usd`、`weekly_usd` の一方または両方 |
| `reschedule` | `false` | omp に[次回実行の変更](../scheduling/index.md#omp-に次回を指定させる)を許可 |
| `reschedule_min` / `reschedule_max` | `"15m"` / `"7d"` | omp が指定できる次回までの時間の下限と上限 |
| `follow_up` | `false` | 通常の予定を変えずに omp が[追加確認を予約](../scheduling/continuity.md#追加確認を予約する)することを許可 |
| `usage_defer` / `pull` | どちらも `true` | `[usage]` による[先送りと先取り](../scheduling/budgets-and-usage.md#使用量に合わせた先送りと先取り)を個別に許可 |
| `auto_clear_merged_pr` | `false` | [PR のマージ後にタスクのロックを解除](../runs/recovery.md#マージ後の自動解除) |

## `[usage]`

`config.toml` に `[usage]` と `[usage.windows."<provider>/<windowId>"]` を書くと、`omp usage --json` に応じて先送りと先取りを行います。全項目の詳細は[使用量に合わせた先送りと先取り](../scheduling/budgets-and-usage.md#使用量に合わせた先送りと先取り)を参照してください。

## 非対応の項目と注意点

`prompt_file`、cron、任意の omp 引数、認証プロファイルの切り替え、承認を回避する設定には対応しません。プロンプトは実行記録に残るため、認証情報を含めないでください。
