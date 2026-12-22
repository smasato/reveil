<h1 align="center">
  <img src="docs/public/reveil.svg" alt="reveil のロゴ" width="160" height="160">
  <br>
  reveil
</h1>

<p align="center">
  <a href="#必要なもの"><img alt="macOS" src="https://img.shields.io/badge/platform-macOS-416B78?style=for-the-badge"></a>
  <a href="Cargo.toml"><img alt="Rust 1.95 以上" src="https://img.shields.io/badge/Rust-1.95%2B-A44C30?style=for-the-badge"></a>
</p>

<p align="center"><strong>手元の Mac で omp の定期実行を管理する CLI</strong></p>

<p align="center">
  <a href="#インストール">インストール</a> ·
  <a href="#クイックスタート">クイックスタート</a> ·
  <a href="#操作コマンド">操作コマンド</a> ·
  <a href="#tern-のダッシュボード">ダッシュボード</a> ·
  <a href="#リファレンス">リファレンス</a>
</p>

## reveil とは

reveil は、指定した時刻にリポジトリごとのプロンプトを omp に渡すスケジューラです。
たとえば、平日の朝 9 時に README と `Cargo.toml` の Rust 要件を照合するタスクを、`~/.config/reveil/config.toml` にこう書けます。

```toml
[tasks.rust-version]
repo = "~/src/example"
base_branch = "main"
enabled = true
timezone = "Asia/Tokyo"
rrule = "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"
dtstart = "2026-01-05T09:00:00"
sources = ["Cargo.toml", "README.md"]
prompt = """
Cargo.toml の rust-version と README.md の Rust 要件を比べてください。
異なる場合は両方の値と該当箇所を報告してください。ファイルは変更しないでください。
"""
```

- [変更があるときだけ実行する](#対象ファイルに変更があるときだけ実行する)。前回の確認後に対象ファイルもタスクの内容も変わっていなければ、`sources` の指定により omp の起動を省きます。
- [専用の worktree で作業する](#作業場所とブランチ)。この例では `origin/main` を fetch し、取得したコミットから作業を始めます。手元の未コミットの変更は含みません。
- [Tern で結果を確認する](#tern-のダッシュボード)。reveil は実行ごとにタブを開き、結果と会話を保存します。承認や返答が必要なときはタブを残し、macOS に通知します。

依存関係の更新や PR の作成もプロンプトで指示できます。専用の PR・CI ワークフローや Web UI はありません。

## インストール

### 必要なもの

- macOS、開発ツール、Rust 1.95 以上。以下の手順では [mise](https://mise.jdx.dev/) で [mise.toml](mise.toml) に指定した Rust をインストールします。
- 起動済みの Tern。reveil は `PATH` 上の `tern`、なければ `/Applications/Tern.app/Contents/MacOS/tern` を使います。Tern 自体は起動・停止しません。
- 同じユーザーのログインシェルで認証済みの `omp` と、対象リポジトリで `git fetch` できる環境。
- worktree の配置とフックを設定した Worktrunk（`wt`）。プロジェクトフックを使う場合は、対象リポジトリで内容を確認し、`wt config approvals add` で承認してください。

デーモンは端末なしで `wt` を実行し、`--yes` は渡しません。エディタを開くなど、手動操作のときだけ必要なフックは、reveil が `wt` に渡す `REVEIL_RUN=1` で判別できます。

### ソースからビルドする

`~/.local/bin` を `PATH` に含め、reveil のリポジトリのルートで実行します。

```sh
mise trust
mise install
mise exec -- cargo build --locked --release
install -d "$HOME/.local/bin"
install -m 755 target/release/reveil "$HOME/.local/bin/reveil"
reveil --version
```

インストールだけではデーモンは起動しません。既存の環境を更新する場合は、[データベースの互換性](#保存先と通知)と[常駐版の更新](#常駐版の更新)も確認してください。

## クイックスタート

まず、README のセットアップ手順を要約するタスクを手動で 1 回だけ試します。定期実行は最後に有効にします。

### 1. タスクを作る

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

### 2. デーモンを起動する

別のターミナルで次のコマンドを実行し、起動したままにします。既に常駐している場合は次に進んでください。同じ設定ファイルまたは状態ディレクトリを使うデーモンは多重起動できません。

```sh
reveil daemon run
```

### 3. 手動で実行して結果を見る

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

`status` が `no_changes` で、`summary` に要約があれば成功です。タブが閉じた後も `reveil history readme-check` で履歴を確認できます。進まない場合は[結果と復旧](#結果と復旧)を参照してください。

### 4. 定期実行を有効にする（任意）

試すだけなら `reveil daemon stop` で手順 2 のデーモンを終了します。毎朝 9 時（日本時間）に実行するには、次のコマンドで予定を有効にします。

```sh
reveil task enable readme-check
reveil task list
```

`NEXT RUN` は端末の現地時刻です。ログイン時にデーモンを自動起動するには、[launchd による常駐](#launchd-による常駐)に進んでください。

定期実行だけを止めるには `reveil task disable readme-check` を使います。既に始まった作業は止まりません。

## 操作コマンド

`TASK` は設定のタスクキー、`RUN_ID` は 1 回の実行の ID です。同じタスクでも実行ごとに ID が変わります。`resume` は同じ ID のまま作業を続けます。

| コマンド | 目的 |
| --- | --- |
| `reveil task list` | タスクを次回の実行時刻順に見る |
| `reveil task show TASK` | 設定、展開後のプロンプト、次回の予定、[最後に確認できた時刻](#タスクの最終確認)、直近 10 件の履歴を見る |
| `reveil run TASK --dry-run` | 起動せずにキューに追加できるか調べ、[確認した設定で実行する](#実行前の確認と条件付き操作)ための情報を得る |
| `reveil run TASK` | 定期実行の有効・無効を問わず 1 回実行する |
| `reveil run TASK --model MODEL --thinking LEVEL` | [モデルと推論レベルをその実行だけ変える](#モデルと推論レベルを一時的に変える)。片方だけでもよい |
| `reveil status` | 実行枠、キュー、追跡中の実行、設定エラーを調べる |
| `reveil attention` | 人の対応が必要な実行と、可能な操作を見る |
| `reveil history [TASK] [--limit N]` | 新しい順に履歴を見る。既定は 20 件 |
| `reveil show RUN_ID` | 結果、作業場所、成果物、時系列のイベントを見る |
| `reveil interrupt RUN_ID` | 未開始なら取り消し、開始後なら中断する |
| `reveil resume RUN_ID` | 同じ worktree と会話で作業を再開する。`--message TEXT` で[追加の指示](#続けるか次の実行を許可するか)を渡せる |
| `reveil clear RUN_ID` | 作業を再開せず、同じタスクの次の実行を許可する |
| `reveil ui` | [Tern のダッシュボード](#tern-のダッシュボード)を開く |
| `reveil fleet dashboard` | [複数の Worker の状況](#cli-で-fleet-を監視する)をターミナルで監視する |
| `reveil doctor` | 設定、常駐環境、ツール、Tern への接続を[診断する](#トラブルシューティング) |
| `reveil doctor --test-notification` | 稼働中のデーモンから macOS に[テスト通知](#通知)を 1 件送る |
| `reveil cleanup list` | [残った worktree](#残った-worktree-を調べる) の場所、経過時間、理由、関連 PR を見る |

<details>
<summary>設定の編集、予定の変更、引き継ぎ、集計、デーモンの操作</summary>

| コマンド | 目的 |
| --- | --- |
| `reveil config edit` | 設定ファイルを `$VISUAL`、未設定なら `$EDITOR` で開く |
| `reveil task show TASK --explain` | 設定値の継承元とプロンプトの組み立て順を調べる |
| `reveil task enable TASK` / `reveil task disable TASK` | 定期実行を有効・無効にする |
| `reveil task reschedule TASK --after 2h` | [次回だけ予定を変える](#次回実行の変更) |
| `reveil task memory show TASK` | [次の実行への引き継ぎ](#引き継ぎと追加確認)を見る |
| `reveil task memory clear TASK` | 実行履歴を残して引き継ぎを削除する。[確認した世代だけを削除](#次の実行に判断を残す)するには `--if-source` と `--if-revision` を併用 |
| `reveil task hold show TASK` | [保留中の PR](#保留中の-pr-を引き継ぐ) の URL、コミット、理由を見る |
| `reveil task follow-up list TASK` | 予約済みの追加確認のキーと予約 ID を見る |
| `reveil task follow-up cancel TASK KEY --if-reservation ID` | [一覧で確認した予約だけを取り消す](#追加確認を予約する) |
| `reveil wait RUN_ID --timeout 30m` | 実行が完了するか、人の対応待ちになるまで待つ |
| `reveil insights --days 7 --compare previous` | 直近 7 日間の実績と費用を前の 7 日間と比べる |
| `reveil schedule --next 24h --group-by hour --estimate-load` | 今後 24 時間の予定と時間帯ごとの負荷を見る |
| `reveil simulate --against ./candidate/config.toml --next 7d` | 設定を変えずに[起動数、混雑、費用を比較する](#設定変更の影響を見積もる) |
| `reveil report daily` / `reveil report weekly` | [日次・週次レポート](#日次週次レポート)を Markdown または JSON で出す |
| `reveil daemon status` | デーモンの稼働を確認する。停止中は終了コード 1 |
| `reveil daemon stop` | デーモンを正常終了する。実行中の omp は止めない |
| `reveil daemon resume` | 起動失敗による全体停止を解除する。タスク単位なら `--task TASK`、リポジトリ単位なら `--repo PATH` を指定する |
| `reveil cleanup inspect RUN_ID` | worktree を残した理由と再試行の可否を調べる |
| `reveil cleanup retry RUN_ID` | デーモンに安全確認と片付けの再試行を依頼する |

</details>

CLI はデーモンを暗黙に起動しません。停止中も設定の確認・編集、保存済みの履歴、`schedule`、`simulate`、`insights`、`report`、`task memory show`、`task hold show`、`task follow-up list` を使えます。実行操作、`run --dry-run`、`status`、次回の変更、引き継ぎの削除、追加確認の取り消し、名前付きロックの操作にはデーモンが必要です。`history` と `show` の取得方法が変わったため、CLI の更新時には[常駐版も更新](#常駐版の更新)してください。

## リファレンス

| 目的 | 関連する項目 |
| --- | --- |
| 日々の作業を確認する | [Tern のダッシュボード](#tern-のダッシュボード) · [対応待ち](#対応が必要な実行を調べる) · [履歴の絞り込み](#履歴を絞り込む) · [実績と予定の分析](#実績と予定を分析する) |
| 複数の端末を監視する | [Tern の Worker と Fleet](#tern-の-worker-と-fleet) |
| タスクを書く | [設定](#設定) · [設定項目](#設定項目) · [タスクファイルとスニペット](#タスクファイルとスニペット) · [検証と編集](#検証と編集) |
| 実行時刻を決める | [スケジュール](#スケジュール) · [開始期限](#キューの開始期限) · [最終確認](#タスクの最終確認) · [次回だけの変更](#次回実行の変更) · [引き継ぎと追加確認](#引き継ぎと追加確認) |
| 実行回数や負荷を抑える | [起動前チェック](#起動前チェック) · [同時実行とロック](#同時実行とロック) · [タスクごとの費用予算](#タスクごとの費用予算) · [使用量に合わせた先送りと先取り](#使用量に合わせた先送りと先取り) |
| 実行を追跡・復旧する | [Tern での実行](#tern-での実行) · [結果と復旧](#結果と復旧) · [マージ後の自動解除](#マージ後の自動解除) · [トラブルシューティング](#トラブルシューティング) |
| CLI をスクリプトから使う | [テキストと JSON](#テキストと-json) · [条件付き操作](#実行前の確認と条件付き操作) · [エラーと保存結果](#json-のエラーと保存結果) |
| 環境を整える | [シェル補完](#シェル補完) · [launchd による常駐](#launchd-による常駐) · [保存先と通知](#保存先と通知) · [開発](#開発) |

## テキストと JSON

Tern では `task list`、`task show`、`status`、`history`、`show` を表やカードで表示し、すぐにシェルへ戻ります。通常の端末やパイプではテキストになります。Tern でテキストに固定するには `TERN_TSP=0 reveil task list` を使います。

スクリプトでは `--json` を指定します。表で省略された実行 ID や、時刻の表示形式に依存せず参照できます。

| コマンド | 主なフィールド |
| --- | --- |
| `reveil --json config show` | `settings`、タスクキーを添字にした `tasks`。各タスクの `source` は定義元 |
| `reveil --json task list` | タスクキーごとの設定。次回を変更したタスクには `next_run_override` が付く |
| `reveil --json task show TASK` | `task.prompt`、`next_run.at`、`next_run.override`、[`freshness`](#タスクの最終確認)、`memory`、`hold`、`follow_ups`、`history`。履歴の取得失敗時は `history_error` |
| `reveil --json task memory show TASK` | 引き継ぎの内容と `source_run`、`revision`、`updated_at`。[実行内容の変更前](#次の実行に判断を残す)に書かれた場合は `task_changed: true` が付く。未保存なら `null` |
| `reveil --json task follow-up list TASK` | `key`、予約 ID の `reservation`、`due_at`、`expires_at`、`attempt`、`reason`、`ref`、`source_run` などを含む配列。予約がなければ `[]` |
| `reveil --json task show TASK --explain` | `task` はタスクキー。`fields.<設定名>.value` と `source`、順序付きの `prompt_parts`。時間の値は秒単位 |
| `reveil --json doctor` | `checks` の各項目に `name`、`status`、`message`。必要に応じて `path`、`hint` |
| `reveil --json run TASK --dry-run` | `would_enqueue`、実行先やモデル、実行枠の使用状況、[設定を照合する `guard`](#実行前の確認と条件付き操作) |
| `reveil --json status` | `worker_id`、`worker_name`、`runs`、`occupied_slots`、`max_concurrent`、`occupied_preflight_slots`、`max_preflight_concurrent`、`resources`、`overrides`、[`follow_ups`](#追加確認を予約する)、[`freshness`](#タスクの最終確認)、`usage`、`budgets`、[`outbox`](#通知)、`config_error`、`task_config_errors`、`dispatch_suspensions`、`dispatch_suspended`、`backend_uncertain`、`observing_since`、`last_observed_at` |
| `reveil --json status --worker` | [Worker](#tern-の-worker-と-fleet) の識別情報、実行枠、件数、異常の有無。`--watch` を付けると、初回と以後 5 秒ごとに JSON を 1 行ずつ出力 |
| `reveil --json fleet status` | `summary` に応答した Worker の合計、`workers` に設定順の各端末の状態。取得できなかった端末は `online: false` と `problem` を返す |
| `reveil --json fleet doctor` | 各 Worker の `checks` に診断項目 `name`、判定 `result`、詳細 `detail` |
| `reveil --json fleet schedule --next 12h` | `workers` に端末別の予測。各端末の `hours` に時間帯ごとの枠使用率、待ち時間、推定できなかった件数 |
| `reveil --json show RUN_ID` | `run.status`、`run.summary`、`run.approval`、`run.pr_check`、`run.artifacts`、`run.cleanup`、`run.rescheduled`、`events` |
| `reveil --json cleanup list` | 残った worktree ごとの `id`、`task_id`、`worktree`、`branch`、`age_seconds`、`reason`、`pull_requests`、`retryable` など。該当なしなら `[]` |

実行の理由を集計するには、表示文の `events[].reason` ではなく `events[].version` と `events[].kind` を使います。バージョン `1` では、たとえば `usage_pulled_forward` に先取りの判断に使った `window`、残量の百分率 `remaining`、リセット時刻 `resets_at` が付きます。次回の変更が使用量による先送りかどうかは `next_run.override.usage_deferred` で判別できます。

[マージ後の自動解除](#マージ後の自動解除)を使う場合、デーモン稼働中の `status`、`history`、`show` では、マージ待ちの実行に `auto_clear_candidate: true` が付きます。未マージで閉じたことを確認すると `auto_clear_candidate` は `false` になり、`pr_closed_unmerged: true` が付きます。`show` の `events[].kind` には、閉じたときに `pr_closed`、再オープンを確認したときに `pr_reopened` を記録します。

### 対応が必要な実行を調べる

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

### 実行のイベントを絞り込む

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

### 履歴を絞り込む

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
- `--fields` を指定すると、必要な項目だけを取得します。実行の各項目に加え `first_result_at`、[`start_deadline`](#キューの開始期限)、`auto_clear_candidate`、`pr_closed_unmerged`、`pr_check` を指定できます。デーモン停止中は開始期限と PR 監視の 3 項目が `null` です。列名が空または不明なら、該当する実行がなくても `invalid_arguments` です。

大量の履歴を少しずつ取得する場合は、`--all` の代わりに `--page` を使います。次の例は最後のページです。

```sh
reveil --json history --page --limit 100 --fields id,status
```

```json
{"runs":[{"id":"01KEXAMPLE","status":"success"}],"next_cursor":null}
```

`next_cursor` が文字列なら、同じ条件に `--cursor` とその値を付けて続きを取得します。取得中に対象期間を動かしたくない場合は、`--since` と `--until` に絶対時刻を指定してください。

### 実績と予定を分析する

```sh
reveil --json insights --days 14 --group-by task --compare previous
reveil --json insights --days 30 --group-by model
reveil --json schedule --next 24h
reveil --json schedule --next 7d --group-by hour --estimate-load
```

`insights` は実行の作成時刻で集計します。`--days` は 1〜365 日、既定は 7 日です。`runs` は記録した総数、`overall` は実行数、成功数、失敗率、対応待ちの割合、平均秒数、費用など、`reasons` は変更なしや見送りの理由別件数です。`--compare previous` は直前の同じ日数を `previous` に返します。

内訳は `tasks`（タスク別）、`models`（モデル別）、`roles`（`main`、`advisor`、`subagent`、`utility`）です。`--group-by task` はタスク別だけ、`--group-by model` はモデル別と役割別だけを残します。割合は 0〜1 です。会話を読めない場合や単価が不明な場合、`partial: true` の `cost_usd` は確認できた分の下限です。金額や割合が分からない場合は `null` になります。

`schedule` は有効なタスクの予定を `occurrences` に返します。`--next` は 1 秒〜366 日、既定は `24h` です。`kind` は `regular`（通常）、`manual`（手動変更）、`agent`（omp の指定）、`usage`（使用量による先送り）です。`--group-by hour` または `day` を付けると、一覧の代わりに端末の現地時刻で集計した `buckets` を返します。予定を計算できなかったタスクは集計から除き、`errors` に載せます。

`--estimate-load` は過去 30 日間の各タスクの直近最大 50 件から、起動率と平均実行時間を求めます。再開した実行では各区間の稼働時間を合算し、人の対応待ちは含めません。根拠は `load.tasks`、通常の予定とは別に集計した予約済みの追加確認は `follow_ups.pending` にあります。

予定が集中する時間と、実際に枠が埋まりそうな時間は区別してください。

- `expected_secs` は、その時間帯に予定した実行が枠を使う合計秒数です。`slot_use` は利用可能な枠に対する割合です。`unestimated` があれば推定できた分だけを集計し、全件が推定不能なら `null` です。
- `expected_preparation_secs` は `expected_secs` のうち、omp の起動前に使う秒数です。チェックだけで終了する回も含みます。`max_preflight_concurrent` が 1 以上のとき、先行チェックは実行枠ではなく専用の先行枠（`forecast.preflight`）を使い、実行枠と名前付きリソースは消費しません。`max_preflight_concurrent = 0` のときは実行枠に含めます。
- `buckets[].forecast.slots.use` は、実行中の作業、キュー、追加確認、時間帯をまたぐ作業を反映した枠の使用率です。たとえば 9:50 開始で 30 分かかる実行は、9 時台に 10 分、10 時台に 20 分を計上します。10 時台に新しい予定がなくても枠を使います。
- `forecast.preflight` と `forecast.resources` は先行チェック枠およびリソース別の稼働秒数、最大同時使用数、満杯の時間などを示します。`forecast.waits.longest` には待ち時間が長い順に最大 5 件、`forecast.beyond` には期間内に終わらない作業を載せます。

起動前の負荷があるタスクでは、`load.tasks` に `expected_probe_secs`（先行チェック段階）、`expected_stopped_secs`（実行枠確保後に omp を起動せず終了した回）、`expected_worktree_secs`（worktree の準備段階）も表示します。これらは範囲が重なります。合計には `expected_secs` を使ってください。実行枠やリソースを待つ時間は使用時間に含めません。

起動率を使った予測であり、開始時刻の保証ではありません。推定から除いた件数は `forecast.unknown`、今後の使用量や人によるロック解除など予測に織り込めない条件は `forecast.not_projected` で確認します。

### 設定変更の影響を見積もる

```sh
reveil --json simulate --against ./candidate/config.toml --next 7d
```

`simulate` は同じ時刻と履歴を使い、現在の設定 `current` と候補 `candidate` を比較します。候補の隣の `tasks/` と `snippets/` も読みます。ファイルや予約を変更せず、タスクも起動しません。`--next` は 1 秒〜366 日、既定は `7d` です。

`delta` は候補から現在の値を引いた差です。`expected_launches`、`expected_usd`、`waiting_secs` で起動数、費用、待ち時間を比べられます。`tasks` にはタスク別の差分と推定の根拠、`unknown` には実績や単価が不足したタスクなどを返します。

`simulate` も起動前の負荷を含めます。チェックを `preflight` から `probe` に移す場合、`expected_preparation_secs` とリソースの使用時間は別に見てください。新しい段階の所要時間は、その段階の実績がたまるまで予測に反映されません。

費用は直近の起動最大 20 件の実績を使います。`null` は不明、`unestimated` や `unpriced_launches` があれば合計は推定できた分だけです。`budget_usd` は期間にかかる暦日・週の予算額で、すでに使った分を引いた残額ではありません。`over_budget` は目安です。予算による停止を仮定して起動数や費用を切り下げることはありません。

### 日次・週次レポート

```sh
reveil report daily
reveil report weekly
reveil --json report daily --since 2026-12-01T00:00:00+09:00 --until 2026-12-02T00:00:00+09:00
reveil --json report weekly | jq '.cost.roles, .increased, .forecast.busiest'
```

既定は端末の現地時刻で書いた Markdown です。`--json` では UTC の時刻を返します。期間は RFC 3339 の `--since` 以上、`--until` 未満で、最長 31 日です。終了は既定で現在、開始は終了の 24 時間前または 7 日前です。

- `daily` は最初の結果が出た時刻で 1 回だけ数えます。前の期間に結果を出し、今回の期間に再開して終了した実行は `resumed` に分けます。費用は期間内のリクエストだけを集計します。
- `weekly` は予定時刻で実行を選び、各会話の費用全体を集計します。直前の同じ長さの期間との差、費用が増えたタスク、変更なしで終えた実行の費用、対応待ち時間、今後 7 日間の混雑を確認できます。
- `attention` と `active` は過去の期間を指定しても現在の状態です。予測も現在から計算します。PR や CI の最新状態は外部に問い合わせません。`cost.partial` が `true` なら金額は判明した分の下限です。

### 実行前の確認と条件付き操作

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

### モデルと推論レベルを一時的に変える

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

### 実行の終了を待つ

`wait` は停止処理が終わるまで待ち、実行レコードを返します。終了コードは `success` / `no_changes` なら 0、`attention` なら 4、その他の結果は 1 です。制限時間（既定 30 分）を超えると `wait_timeout` で 124 を返します。待つのをやめるだけで、実行は中断しません。

### JSON のエラーと保存結果

`--json` で操作に失敗した場合は、標準出力の `error.code` で原因を判別できます。たとえばタスクがロックされている場合は `blocking_run_id` で先行する実行を調べられます。

```json
{"error":{"code":"task_locked","message":"daemon rejected run: task review is locked by run r1 (Failed); inspect or explicitly clear it","blocking_run_id":"r1","retryable":false}}
```

ほかに `task_not_found`、`run_not_found`、`daemon_unavailable`、`config_invalid`、`resource_exhausted` などがあります。引数の解析エラーは終了コード 2、通常の操作エラーは 1 です。`retryable` は同じ要求を後で再試行できるかを示します。

設定を保存するコマンドでは、`saved: true` とデーモンへの反映結果を別々に確認してください。`reload` は `reloaded`（反映済み）、`not_running`（次の起動時に反映）、`not_requested`（再読み込みを要求せず）、`failed`（反映失敗）のいずれかです。保存後の再読み込みに失敗しても保存は取り消されず、終了コードは 0 です。`reload_error` を確認し、同じ変更を繰り返さずに原因を調べてください。

### シェル補完

`reveil completion SHELL` で補完スクリプトを出力します。対応シェルは `bash`、`elvish`、`fish`、`nu`、`powershell`、`zsh` です。

zsh では、たとえば次のように補完ファイルを作ります。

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

補完は設定と SQLite を直接読みます。デーモンは不要です。`--config` / `--state-dir` を使う場合は、補完したい引数より前に指定してください。

- `task enable` は無効なタスク、`task disable` は有効なタスクを候補にします。`run` は両方、`history` は設定から削除したタスクも対象です。
- `task reschedule --clear` の後では、現在も有効な変更があるタスクだけを候補にします。
- `task follow-up cancel TASK` の後では予約中のキーを、`TASK KEY --if-reservation` の後ではその予約 ID を補完します。
- `resume`、`interrupt`、`clear` は操作に応じて実行 ID を絞ります。`lock release NAME --run` ではそのロックの保持者を補完します。
- `config set` / `task set` は編集できるキーと、真偽値や `thinking` の候補を表示します。`run --thinking` も推論レベルを補完します。`task add --file` は既存のタスクファイル名を補完します。`repo` に相対パスを入力して補完すると、設定に保存できる絶対パスを提示します。

## Tern のダッシュボード

`reveil ui` は Overview、`reveil task list -i` は Tasks から始まります。`reveil history readme-check --limit 50 -i` なら、指定タスクの最新 50 件を読み込んで History を開きます。`-i` は `--interactive` の短縮形です。`--json` と併用すると JSON が優先されます。`ui` 自体は `--json` に対応しません。

| タブ | 確認できること | 行を開くと |
| --- | --- | --- |
| Overview | 対応が必要な実行、確認が滞ったタスク、追加確認の待機理由、稼働状況、直近の予定 | 実行またはタスクの詳細 |
| Tasks | 有効・無効、次回の予定、最終確認と直近の実行、モデルと推論レベル、説明、リポジトリ。列見出しで並べ替え、状態とリポジトリで絞り込み | タスクの設定、プロンプト、最近の実行 |
| Schedule | 有効なタスク全体で次の 20 件の予定。現地時刻で通常の予定と変更済みの予定を区別 | 選んだ予定の日時とタスクの詳細 |
| Runs | 実行枠、待機中・実行中の件数、タスクのブロック、設定や使用量のエラー | 実行の詳細とイベント |
| History | 読み込んだ履歴の結果、開始時刻、所要時間、ブランチ | 実行の詳細とイベント |
| Cleanup | 残った worktree、理由、経過時間、ブランチ、関連 PR | 実行の詳細と[片付けの再試行](#残った-worktree-を調べる) |
| Locks | 保持中の名前付きロック、保持者、取得時刻 | ロックを保持している実行 |
| Insights | 選択期間の実行数、起動を省いた割合、結果の内訳、費用、待ち時間、改善提案 | 選んだタスクの履歴 |

Insights では過去 7・14・30 日を切り替えられます。`no_changes` のうち、omp が判断した件数と、omp を起動せずに終えた件数を区別できます。

| 理由 | イベントの `kind` | 結果 |
| --- | --- | --- |
| omp が変更不要と報告 | `agent_no_changes` | `no_changes` |
| 起動前チェックが終了コード 10 を返した、または[未調査の候補](#候補ごとに調査結果を記録する)がない | `preflight_empty` | `no_changes` |
| 起動前チェックのキーと実行内容が前回と同じ | `preflight_unchanged` | `no_changes` |
| `sources` に該当する変更なし | `sources_unchanged` | `no_changes` |
| 使用量が少ないため先送り | `usage_deferred` | `skipped` |
| 先取り済みのため通常予定を見送り | `early_covered` | `skipped` |
| 同じタスクがロック中のため見送り | `task_locked` | `skipped` |
| タスクの費用が日次または週次の予算に到達 | `budget_exceeded` | `skipped` |
| キューで[開始期限](#キューの開始期限)に到達 | `start_deadline_exceeded` | `skipped` |

Insights の **Task outcomes and waits** では、タスクごとに次の値を確認できます。

- **Agent no-change streak** は直近から連続した `agent_no_changes` の回数です。**No-change cost** は連続した分だけでなく、期間中の `agent_no_changes` 全件の費用です。費用の一部しか分からない場合は `≥` で下限を示し、不明な費用を 0 ドルとはみなしません。
- **Human wait** と **Merge wait** は、人の対応待ちと PR のマージ待ちのうち、選択期間に重なる時間の合計です。進行中の待ち時間も含めます。古い履歴で区別できない PR の待ち時間はどちらにも加えません。
- **Lock skips** は同じタスクのロックで見送った回数です。**Follow-up resolved** は終了した[追加確認](#引き継ぎと追加確認)のうち、omp が次の追加確認を求めずに `success` / `no_changes` を報告した割合です。

変更不要の報告が 3 回以上続くと、**Recommendations** に起動前チェックの導入を勧めるメッセージが出ます。対応待ちや失敗などで 24 時間以上ブロックされ、その間に同じタスクの実行を見送った場合は、確認すべき実行 ID を示します。設定の変更やロックの解除は行いません。

Schedule は RRULE と次回の変更から計算した予定です。変更時刻を過ぎた指定は今後の予定に数えません。追加確認の予約はタスク詳細の **Pending follow-ups** に表示し、定期実行の起動率や平均実行時間の計算には含めません。

キューに入った実行は Runs で確認します。実行詳細の **Execution details** を開くと、**Trigger** で定期実行と先取り、追加確認などを区別できます。Runs と History で **Needs action** を選ぶと、対応が必要な実行だけを表示します。

Overview と Runs では、Tern の応答待ち、起動を停止した範囲と理由、設定に問題があるタスク、通知の送信状況を確認できます。停止を解除するときは、対象のタスクやリポジトリを確認してから再開します。

実行詳細の **Timeline** では、元の実行とそこから予約した[追加確認](#追加確認を予約する)を一つの案件として追えます。途中の実行から開いても、元の実行までさかのぼれます。

ツールの承認待ちだけを探すには、Runs または History の **Action** で **Needs approval** を選びます。実行詳細の **Tool approval pending** で操作と待ち時間を確認し、**Open Tern tab** で元のタブを開いて回答します。**Needs reply** フィルターには通常の返答待ちと承認待ちの両方が含まれます。`reveil ui` から承認を代行することはありません。

- `Tab` / `Shift+Tab` またはクリックでタブを切り替えます。`/` で検索し、`Ctrl+U` で検索欄を空にします。`Enter` または `Esc` で検索欄から一覧に戻ります。検索条件はタブごとに保持します。
- `↑` / `↓` で選び、`Enter` で詳細を開きます。Overview の **Pending follow-ups** では予約元の実行、**Tasks needing a check** では対象タスクを開きます。横幅が広いときは、行をクリックすると右側に詳細のプレビューが出ます。
- `Esc` は手前の画面を閉じるか、前の画面に戻ります。一覧では終了しません。終了は `q` または **Quit** です。検索や理由などの入力中は `q` も文字として扱います。
- `?` は現在の画面のショートカット、`Ctrl+K` は **Quick open**、`Ctrl+R` は **Refresh**、`p` は自動更新の一時停止・再開です。
- タスク詳細では **Run now**（`r`）、**Enable** / **Disable**（`e`）を使えます。**Disable** の確認画面には取り消す追加確認のキーが表示されます。引き継ぎは残ります。有効なタスクの[次回だけを変更](#次回実行の変更)するには **Schedule** または **More actions** を開きます。
- 実行詳細では、状態に応じて **Cancel run** / **Interrupt**（`x`）、**Resume**（`r`）、**Unblock task**（`u`、CLI の `clear`）を選べます。`o` は実行元の Tern タブを開きます。

確認画面では自動更新が止まります。操作名のボタンまたは `Ctrl+Enter` で確定します。例えば追加確認を残すなら **Keep follow-up** または `Esc`、取り消すなら **Cancel follow-up** です。確定後の **In progress** 表示中も画面を移動できます。移動しても処理は止まりません。完了までは別の変更を送信できません。

**State changed** は、確認後に予定や実行の状態などが変わり、操作を見送ったことを示します。**Reviewed** と **Latest** を比べ、同じ操作がまだ可能なら **Review latest** または `Enter` で確認画面を開き直せます。改めて確定するまで実行しません。例えばキューから取り消そうとした実行がすでに始まっていても、自動で中断に切り替わることはありません。

通常の一覧は 5 秒ごとに更新します。**Refreshing…** の間も、検索、スクロール、タブの切り替え、終了ができます。**Updated** は最後に取得した時刻です。**Stale** と出ているときは前回の情報が残っているため、現在の状態は接続が戻ってから確認してください。

デーモンの停止中も Tasks、Schedule、保存済みの History、Timeline、Cleanup を参照でき、定期実行の有効・無効を変更できます。Runs と Locks のライブ情報は取得できません。切断前の情報が残っていても、デーモンが必要な操作はできません。

## Tern の Worker と Fleet

タスクを実行する端末を **Worker** と呼びます。端末ごとに確認するなら個別ウィジェット、複数台の実行枠や復旧待ちをまとめて確認するなら **Reveil Fleet** を使います。Fleet は監視専用です。各 Worker が独立してスケジュールとロックを管理します。

### 個別の Worker を表示する

各 Worker で reveil の CLI と常駐版を更新します。複数台を使う場合は、各端末の `config.toml` の `[settings]` に異なる ID を設定してください。

```toml
[settings]
worker_id = "studio"
worker_name = "Studio"
```

設定を反映したら、`reveil --json status --worker` で `online` が `true`、`worker_id` が指定した値になっていることを確認します。個別表示する Worker で、リポジトリのルートから次を実行します。

```sh
tern plugin install ./plugins/reveil
```

Tern の Widget Bar の編集画面で **Studio**（`reveil/studio`）を追加します。1 台だけなら ID と名前を省略し、**Reveil**（`reveil/status`）を選べます。Tern Remote で接続しているウィンドウにも表示できます。個別表示だけなら SSH は不要です。

### Fleet で集計する

集計端末に同じプラグインをインストールします。Tern デーモンが読む `~/.config/reveil/fleet.json`（`XDG_CONFIG_HOME` 設定時はその下の `reveil/fleet.json`）に、監視対象を 1〜27 台指定します。

```json
[
  { "id": "mini", "local": true },
  { "id": "studio", "ssh": "smasato-studio" }
]
```

この例では集計端末自身も `worker_id = "mini"` の Worker です。監視だけに使う端末では `local` の行を除きます。各 `id` は接続先の `worker_id` と一致させ、ID と接続先を重複させないでください。

Fleet は Tern Remote とは別に各リモート Worker へ SSH 接続を維持します。事前にホスト鍵を照合して登録し、Tern デーモンの実行ユーザーが対話なしで接続できることを確認してください。

```sh
ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes smasato-studio \
  '"$HOME/.local/bin/reveil" --json status --worker'
```

リモートの実行ファイルが別の場所にある場合は、該当する行に `"binary": "/opt/homebrew/bin/reveil"` のように絶対パスを指定します。集計用の JSON にプロンプト、会話、承認内容、エラーの詳細は含みません。

`fleet.json` を作成・変更したら `tern plugin reload reveil` を実行し、Widget Bar に **Reveil Fleet**（`reveil/fleet`）を追加します。集計端末のプラグインは Fleet だけを提供します。個別表示に戻すには `fleet.json` を別の場所へ移し、再読み込みします。

`Fleet 2/2 online · 1/6` は、2 台とも接続中で、合計 6 枠のうち 1 枠を使用中という意味です。ポインターを重ねると、対応待ちの内訳、最長待ち時間、マージ待ち、キューと各端末の状態を確認できます。復旧待ちのある端末を先頭に表示します。マージを待つだけの実行は警告に含めません。

macOS の集計端末では、リモート Worker で新たに対応が必要になると通知します。初回の取得では通知しません。切断後も同じ対応待ちは再通知しません。ローカルの通知は従来どおり各端末のデーモンが担当します。新着を区別するため、`status --worker` は実行 ID の代わりにハッシュ化した識別子 `action_tokens` を返します。旧版の Worker では新着通知を利用できません。

待ち時間は Worker が報告または失敗を記録した時刻から数えます。実行中の承認待ちは依頼時刻を使います。PR の確認に失敗した場合も、失敗を検出した時刻ではなく実行の報告時刻が起点です。

- **Daemon offline**：CLI は応答していますが、reveil デーモンが停止しています。
- **Worker ID mismatch**：接続先の ID が設定と異なります。SSH の接続先と両端末の設定を確認します。
- **Disconnected** / **Stale**：SSH 接続が切れたか、15 秒を超えて更新がありません。プラグインが再接続を試みます。

これらの端末は、正常な応答が戻るまで実行枠と件数の合計から除外します。

### CLI で Fleet を監視する

集計端末では Tern を開かずに同じ `fleet.json` を使えます。CLI は `config.toml` の隣を探します。`--config` または `REVEIL_CONFIG` で設定ファイルを変えた場合も、その隣に置きます。監視だけなら集計端末で reveil デーモンを動かす必要はありません。

```sh
reveil fleet status
reveil fleet dashboard
reveil fleet attention
reveil fleet doctor
reveil fleet schedule --next 12h
```

`status` は実行枠、キュー、対応待ちの内訳と最終応答を一度表示します。`dashboard` と `status --watch` は同じ画面を 5 秒ごとに更新します。終了は Ctrl-C です。`attention` と `doctor` も `--watch` を使えます。`--json` と組み合わせると、更新ごとに JSON を 1 行出力します。

`attention` の `REPLY` は返答待ち、`RECOVERY` は復旧待ち、`REVIEW` は手動確認です。`CHECK` は PR の確認失敗、`CLOSED` は未マージでの終了、`UNKNOWN` は未分類です。`MERGE` はマージ待ちで、対応件数と最長待ち時間 `OLDEST` には含めません。旧版の Worker が返せない内訳は `-` で表示します。個別の実行を調べるには、その Worker で `reveil attention` を実行してください。

`doctor` は SSH 接続、CLI、デーモン、Worker ID を順に確認します。CLI とデーモンのバージョンが違う場合も `FAIL` です。単発の診断で `FAIL` があれば終了コードは 1 です。`doctor --watch` の最終正常応答と再接続回数は、そのコマンドの起動中だけ記録します。別の端末に接続した場合や認証に失敗した場合は、まず `fleet.json` の `id` と SSH の接続先を照合してください。

### Worker ごとの混雑を予測する

`reveil fleet schedule --next 12h` は各 Worker で `schedule --group-by hour --estimate-load` と同じ予測を計算し、集計端末の時刻で並べます。`--next` は既定で `24h`、1 秒から 366 日までの秒単位です。各 Worker の CLI と常駐版を更新してから使ってください。

`Use` は枠の予測使用率、`Queue` はその時間帯に待つ実行の平均件数、`Wait` は延べ待ち時間です。`At limit` で枠やリソースが上限に達する時間帯を確認できます。`No estimate` は見積もれなかった予定です。別の Worker に空きがあっても待ち時間は減りません。Fleet はタスクを移動しません。

## 設定

既定の設定ファイルは `~/.config/reveil/config.toml` です。リポジトリ内の設定は自動探索しません。設定を分ける場合も、ファイルの基準は `config.toml` のあるディレクトリです。

| ファイル | 書ける内容 |
| --- | --- |
| `config.toml` | 全体の `[settings]`、`[usage]`、共通の `[defaults]`、各タスクの `[tasks.<キー>]` |
| `tasks/*.toml` | ファイル内の `[defaults]`、共通の `[prompt]`、各タスクの `[tasks.<キー>]` |
| `snippets/*.md` | 複数のプロンプトから取り込む文章 |

同じキーは **タスク個別の値、タスクファイルの既定値、メイン設定の既定値、組み込みの既定値** の順で優先します。配列は結合せず、配列ごと置き換えます。継承した配列を空にするには `[]` を指定します。

### 設定項目

`[settings]` は全タスクに適用します。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `tern_session` | `"reveil"` | 実行タブを置く Tern セッション。なければ作成 |
| `worker_id` | なし | [Worker](#tern-の-worker-と-fleet) の識別子。英小文字で始まり、英小文字・数字・`-` で 32 文字以内。`status` と `fleet` は予約済み |
| `worker_name` | なし | Widget Bar の表示名。空白のみ・制御文字を除き 64 文字以内。省略時は `worker_id`、両方なければ `Reveil` |
| `max_concurrent` | `2` | 全体の同時実行数。1 以上 |
| `max_preflight_concurrent` | `2` | 実行枠とは別に先行して起動前チェックを走らせる同時実行数。0 以上（`0` で無効） |
| `resource_limits` | `{}` | [リソースごとの同時実行数](#同時実行とロック)。各値は 1 以上 |

次の項目は `[tasks.<キー>]` にだけ書きます。タスクキーは全ファイルで一意にし、ASCII 英数字と `.`、`_`、`-` を使います。ドットを含むキーは `[tasks."deps.api"]` のように引用してください。改名すると別タスクになります。`description` だけを変えても履歴は分かれません。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `prompt` | 必須 | 空でない指示文。複数行の TOML 文字列も使用可 |
| `rrule` | 必須 | `RRULE:` を付けない単一の繰り返し規則 |
| `dtstart` | 必須 | `timezone` 内の基準日時。`YYYY-MM-DDTHH:MM:SS` |
| `enabled` | `false` | 定期実行を有効にするかどうか |
| `description` | 空文字列 | 一覧や補完に表示する説明 |

次の項目は `[defaults]` と `[tasks.<キー>]` のどちらにも書けます。時間は `"10m"`、`"2h"` などの文字列か正の整数秒で指定します。

| キー | 既定値 | 意味 |
| --- | --- | --- |
| `repo` | 必須 | リポジトリの絶対パスまたは `~/` で始まるパス |
| `base_branch` | 必須 | 作業の起点にするブランチ。`main` などを推測しない |
| `base_remote` | `"origin"` | fetch するリモート |
| `timezone` | `"Asia/Tokyo"` | [スケジュール](#スケジュール)に使う IANA タイムゾーン |
| `max_start_delay` | なし | 定期実行と次回変更の予定時刻から、[キューで開始を待てる時間](#キューの開始期限) |
| `timeout` | `"2h"` | 実行枠を確保してからの[制限時間](#タイムアウト)。準備を含む |
| `max_unchecked` | なし | [最後にタスクを確認できてから](#タスクの最終確認)通知するまでの時間 |
| `model` | omp の設定 | メインのモデル。使用量を判断する場合は `provider/model` 形式で指定 |
| `thinking` | omp の設定 | `off`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max`、`auto` |
| `advisor_model` | omp の設定 | advisor のモデル。`provider/model:high` のように推論レベルも指定可 |
| `resources` | `[]` | 実行中に各 1 枠を使うリソース名の配列 |
| `probe` | `[]` | 実行枠と `resources` の確保前の[起動前チェック](#起動前チェック) |
| `preflight` | `[]` | worktree 作成前の起動前チェック（`resources` なしのタスクは先行枠、`resources` ありのタスクは確保後に実行） |
| `worktree_preflight` | `[]` | worktree 作成後の起動前チェック |
| `sources` | `[]` | [変更を調べるファイル](#対象ファイルに変更があるときだけ実行する)の glob 配列。空なら判定しない |
| `inputs` | `[]` | [再判定の対象にする外部ファイル](#外部ファイルの変更で再判定する)のパスの配列 |
| `budget` | なし | [タスクごとの費用予算](#タスクごとの費用予算)。`daily_usd`、`weekly_usd` の一方または両方 |
| `reschedule` | `false` | omp に[次回実行の変更](#次回実行の変更)を許可 |
| `reschedule_min` / `reschedule_max` | `"15m"` / `"7d"` | omp が指定できる次回までの時間の下限と上限 |
| `follow_up` | `false` | 通常の予定を変えずに omp が[追加確認を予約](#引き継ぎと追加確認)することを許可 |
| `usage_defer` / `pull` | どちらも `true` | `[usage]` による[先送りと先取り](#使用量に合わせた先送りと先取り)を個別に許可 |
| `auto_clear_merged_pr` | `false` | [PR のマージ後にタスクのロックを解除](#マージ後の自動解除) |

`prompt_file`、cron、任意の omp 引数、認証プロファイルの切り替え、承認を回避する設定には対応しません。プロンプトは実行記録に残るため、認証情報を含めないでください。

### タスクファイルとスニペット

たとえば、次の文章を `~/.config/reveil/snippets/read-only.md` に保存します。

```markdown
リポジトリを変更せず、調べたファイルと判断の根拠を summary に書いてください。
```

`~/.config/reveil/tasks/review.toml` から取り込む例です。

```toml
[defaults]
repo = "~/src/example"
base_branch = "main"
timeout = "30m"

[prompt]
header = "日本語で報告してください。"
footer = "{{include read-only}}"

[tasks.docs-review]
description = "手順書とビルド設定の差を調べる"
sources = ["README.md", "mise.toml"]
prompt = "README.md のビルド手順と mise.toml のタスクを比較してください。"
rrule = "FREQ=WEEKLY;BYDAY=MO"
dtstart = "2026-01-05T09:00:00"
```

- `tasks/` 直下にある `.toml` ファイルを名前順に読みます。`.` で始まるファイルは除外します。
- `[prompt]` はそのファイルの各タスクにだけ適用します。`header`、タスクの `prompt`、`footer` を空行で区切って結合します。
- `{{include 名前}}` は `prompt`、`header`、`footer` の独立した行に書きます。前後の空白を無視し、行全体をスニペットの内容に置き換えます。名前に使えるのは ASCII 英数字と `-`、`_` です。
- 参照先がない、空、別の `{{include` を含む、または指示の途中に `{{include` を書いた場合は設定エラーです。スニペットの入れ子は使えません。

### 検証と編集

```sh
reveil config check
reveil config show
reveil --json config show
reveil config set settings max_concurrent 4
reveil task set readme-check timeout 15m
reveil task set readme-check rrule "FREQ=WEEKLY;BYDAY=MO" dtstart "2026-01-05T10:00:00"
```

`config show` はメイン設定、タスクファイル、スニペットの原文を表示します。`--json config show` と `task show TASK` では、既定値とスニペットを反映した内容を確認できます。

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

`config affected` には拡張子を除いたスニペット名を指定します。無効なタスクも含め、参照しているタスクの定義元 `source` と、取り込み箇所 `parts`（`header`、`body`、`footer`）を確認できます。

意図した設定が反映されないときは、`--explain` で各項目の実効値と採用元を確認します。たとえば上の例では、`timeout` は `tasks/review.toml` の `[defaults]`、`sources` はタスク自身の値です。

```sh
reveil task show docs-review --explain
reveil --json task show docs-review --explain
```

`SOURCE` にはファイル名、行番号、設定の範囲を表示します。ファイルに指定がなければ `built-in` または `omp defaults` です。表に続いて `header`、本文、`footer` と各 `include` の参照先を順に示し、最後に展開後のプロンプトを表示します。デーモンや履歴は不要です。

次は対象リポジトリのルートで、無効なタスクを `tasks/checks.toml` に追加する例です。`--file` を省くとメイン設定に追加します。

```sh
reveil task add weekly-check --file checks \
  --repo "$PWD" --base-branch main \
  --prompt "README.md に記載されたテスト手順を要約してください。" \
  --rrule "FREQ=WEEKLY;BYDAY=FR" --dtstart "2026-01-02T17:00:00"
```

`task set`、`task enable`、`task disable`、`task remove` は定義元のファイルを更新します。`reveil task remove TASK` は確認後に設定だけを削除し、履歴は残します。非対話で削除する場合は `--yes` が必要です。

`config set` と `task set` はコメントを保持し、全ファイルを合わせて検証してから書き込みます。`model`、`thinking`、`max_start_delay`、`max_unchecked` は値に `""` を渡すと個別指定を外せます。継承元に値があればその値に戻ります。`[usage]`、`resource_limits`、`resources`、`advisor_model`、各段階の起動前チェック、`sources`、`usage_defer`、`pull`、`auto_clear_merged_pr` は TOML を直接編集してください。

デーモンはファイルの追加・削除も含めて設定を再読み込みします。`[tasks.TASK]` の中の誤字、値の型違い、無効な予定などは、そのタスクだけを停止します。`status` の `task_config_errors` にタスク名と理由が出ます。設定を直すと再読み込みで復帰します。修正中は、保存済みの引き継ぎや追加確認をタスク削除として破棄しません。

TOML の構文エラー、タスクキーの重複、共通設定の誤りなどは設定全体のエラーです。起動時には設定を受け付けず、稼働中は `config_error` に理由を表示して新規実行を止めます。`config check` と書き込み前の検証は、個別のタスクの誤りもエラーにします。`config edit` は保存後に検証するため、修正後に再度 `config check` を実行してください。chezmoi などで配布する場合は、配布先ではなく管理元を編集します。

## スケジュール

`dtstart` は起動時刻ではなく、繰り返しの基準日時です。`Z` や UTC オフセットは付けません。秒は丸めず、`timezone` と組み合わせて解釈します。

| 実行したい時刻 | `rrule` | `dtstart` の指定例 |
| --- | --- | --- |
| 毎日 09:00:17 | `FREQ=DAILY` | `2026-01-01T09:00:17` |
| 平日 09:00 | `FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR` | `2026-01-05T09:00:00` |
| 2 週間ごとの月曜 10:00 | `FREQ=WEEKLY;INTERVAL=2;BYDAY=MO` | `2026-01-05T10:00:00` |
| 一度だけ | `FREQ=DAILY;COUNT=1` | 実行したい未来の日時 |

`task list` は次回の予定が近い順に並び、予定がないタスクは末尾に置きます。テキストの `NEXT RUN` は `TZ`、未設定ならシステムのタイムゾーンを使い、UTC オフセットを付けます。RRULE の探索上限に達した場合は、途中までの計算を完全な予定として扱わずエラーにします。

Tern の応答待ちでも、デーモンは予定時刻に実行条件を判定し、対象をキューに保存します。`status`、`history`、`show`、`lock list`、`cleanup list` で状況を調べられます。`status` の `observing_since` は問い合わせの開始時刻、`last_observed_at` は直近の確認成功時刻です。応答待ちが 5 秒以上続くと、ダッシュボードに **Tern observation pending** が表示されます。

デーモンの停止中や Mac のスリープ中に過ぎた予定は、後からまとめて実行しません。見逃した期間を `missed` として記録します。再起動時は未開始のキューを取り消し、既存の実行と Tern の状態を照合してから新しい作業を始めます。

### キューの開始期限

たとえば毎朝 9:00 の確認を、9:30 までに始められなければ見送るには、対象タスクに `max_start_delay` を設定します。

```sh
reveil task set readme-check max_start_delay 30m
reveil --json history readme-check --status queued --fields id,scheduled_at,start_deadline
reveil --json history readme-check --reason start_deadline_exceeded --since 7d --all
```

期限は予定時刻に `max_start_delay` を足した時刻です。次回だけ時刻を変えた場合は変更後の予定から数えます。実行枠、リソース、Tern の接続を待ったまま期限に達すると、omp を起動せず `skipped` にし、タスクのロックを解放します。後から実行し直すことはありません。

`reveil ui` の Runs には **Start deadline** と残り時間、Insights には見送りの件数が出ます。たとえば 9:25 に実行枠を確保できたら、9:30 を過ぎても作業を続けます。実行枠の確保後は別の制限時間 [`timeout`](#タイムアウト) を使います。

未設定ならキューでの待ち時間に上限はありません。手動の `run` と `resume` には適用しません。[追加確認](#追加確認を予約する)には予約ごとの失効期限があります。

### タスクの最終確認

毎日の確認が 2 日間滞ったら通知する例です。週末に実行しないタスクでは、通常の予定間隔より長く設定してください。

```sh
reveil task set readme-check max_unchecked 48h
reveil task show readme-check
reveil --json task list --fields id,freshness
```

`task show` とタスク詳細では、予定が来たこと、omp が起動したこと、タスクを確認できたことを区別します。`--json task show TASK` の `freshness` と `--json status` の `freshness` 内のタスク別の値は次のとおりです。

| フィールド | 意味 |
| --- | --- |
| `last_due_at` | 直近に到来した予定時刻。スリープ中に複数回見逃した場合も、復帰時刻ではなく最後の予定時刻 |
| `last_checked_at` | 追加確認を除き、最後に `success` または `no_changes` で終わった時刻。手動実行や、`sources`・起動前チェックで変更なしと判断した場合も含む |
| `last_omp_at` | 最後に omp の起動を確認した時刻。実行枠を確保しただけでは更新しない |
| `last_success_at` | 追加確認を含め、最後に `success` で終わった時刻。`no_changes` は含めない |
| `not_checked` | 最終確認後に確認できなかった実行の `run_id`、`status`、`reason`。新しいものから表示 |

`max_unchecked` は最終確認から、一度も確認できていない場合は履歴に残る最初の予定時刻から数えます。有効なタスクで上限に達すると `overdue` が `true` になり、確認が滞っている間に 1 回通知します。失敗や見送り、追加確認の成功では起算時刻を更新しません。未設定でも確認日時は記録します。

`reveil ui` では Tasks の **Last check** と Overview の **Tasks needing a check** を確認します。**Overdue** は上限に達したタスクです。**Unfulfilled** は、単発の予定を見逃すなど、最後の予定を確認できないまま次の予定がなくなったタスクです。後者は `max_unchecked` を設定しなくても検出します。必要なら `reveil run TASK` で手動実行してください。

### 次回実行の変更

次回だけ別の時刻に置き換えられます。変更先までの通常の予定は飛ばし、指定時刻の 1 回が過ぎたら元の RRULE に戻ります。定期実行を有効にしたタスクで、次のいずれかを使います。

| 操作 | コマンド |
| --- | --- |
| 今から 2 日後に変更 | `reveil task reschedule TASK --after 2d --reason "リリース待ち"` |
| 未来の日時を RFC 3339 で指定 | `reveil task reschedule TASK --at 2027-01-15T09:00:00+09:00` |
| 変更を取り消す | `reveil task reschedule TASK --clear` |

適用前に影響を確認するには `--dry-run` を付けます。予定は変わりません。確認した内容だけを適用するには、結果の `guard` を `--if-guard` に渡します。

```sh
preview=$(reveil --json task reschedule TASK --after 2d --dry-run) && printf '%s\n' "$preview"
reveil --json task reschedule TASK \
  --at "$(printf '%s\n' "$preview" | jq -r '.proposed_at')" \
  --if-guard "$(printf '%s\n' "$preview" | jq -r '.guard')"
```

- `current_at` は現在の次回、`proposed_at` は変更後の次回、`skipped` は飛ばす通常予定の先頭 3 件です。続きがあれば `more_skipped` が `true` になります。
- `--after` は実行のたびに時刻が変わるため、`--if-guard` とは併用できません。`proposed_at` を `--at` に渡してください。取り消しを確認した場合は `--clear` に `guard` を付けます。
- 確認後に予定や次回の指定が変わっていれば、操作せず `state_changed` を返します。`--dry-run` からやり直してください。
- 取り消す指定がなければ、`--clear --dry-run` は `invalid_arguments` です。

`--after` と `--at` には任意で `--reason` を付けられます。人が指定する場合は `reschedule` の許可も時間の上下限も不要です。`task list` に変更理由が表示されます。

`reveil ui` の **In 30m**、**In 1h**、**In 1d** は現在の予定に時間を足す操作ではありません。確認画面を開く時点からそれぞれ 30 分後、1 時間後、24 時間後に設定します。例えば 10:00 に **In 30m** を選ぶと、18:00 の予定は 10:30 に早まります。確定まで待っても指定時刻はずれません。

変更前後の日時、どれだけ早まるか・遅くなるか、飛ばす通常予定の先頭 3 件と続きの有無を確認できます。必要なら **Reason** に理由を入力し、**Set next run** で確定します。**Keep schedule** は変更せずに閉じます。**Restore schedule** は次回だけの指定を取り消し、通常の予定に戻します。

手動で指定した予定が残っている間は、実行中の omp が後から `next_run` を報告しても、手動の予定を優先します。実行結果はそのまま保存し、`reveil show RUN_ID` のイベントに `next_run` を採用しなかった理由を残します。

タスクを無効化・削除したり、`timezone`、`dtstart`、`rrule` を変えたりすると変更は取り消されます。デーモンの停止中に変更時刻を過ぎた場合は、再起動時にその予定を `missed` として記録してから、新しい `next_run` を受け付けます。過ぎた分は実行しません。

### omp に次回を指定させる

`reschedule = true` にし、「公開から 24 時間未満の版だけが残ったら、条件を満たす時刻に再確認する」など、いつ変更するかを `prompt` に書きます。reveil がレポートの書き方を補います。

```json
{
  "outcome": "no_changes",
  "summary": "更新候補の公開から 18 時間のため、今回は見送りました。",
  "artifacts": [],
  "next_run": {"after": "6h", "reason": "公開から 24 時間後に再確認"}
}
```

`after` はレポートを読んだ時点からの時間です。範囲外なら `reschedule_min` または `reschedule_max` に合わせます。対象は有効なタスクの `success` / `no_changes` だけです。不正な指定や[先取り](#先取り)した実行の指定は結果を変えずに無視し、理由を `show RUN_ID` のイベントに残します。

指定元の実行が後から対応待ちや失敗に変わった場合、`reschedule` を無効にした場合、指定済みの時間が新しい `reschedule_max` を超える場合も、omp による変更を取り消します。

## 引き継ぎと追加確認

omp は `success` / `no_changes` の[レポート](#レポートと片付け)に、次の実行への引き継ぎを `memory` として残せます。別の時刻に追加で確認したい場合は `follow_up` を使います。[`next_run`](#omp-に次回を指定させる) と違い、通常の予定を置き換えません。

たとえば PR の作成がゴールなら、作成を報告し、2 時間後に CI だけを確認できます。定期実行が有効なタスクに `reveil task set TASK follow_up true` で予約を許可し、何を再確認するかを `prompt` に書きます。CI の通過までが今回の完了条件なら、結果待ちのまま成功とは報告しません。

```json
{
  "outcome": "success",
  "summary": "依存関係を更新する PR #123 を作成しました。",
  "artifacts": ["https://github.com/OWNER/REPO/pull/123"],
  "memory": {
    "decision": "互換性のため v2 系に限定しました。",
    "watch": ["https://github.com/OWNER/REPO/pull/123"],
    "next_check": "v3 への移行条件が変わったか確認する"
  },
  "follow_up": {
    "after": "2h",
    "key": "pr-123-ci",
    "reason": "PR #123 の CI 結果を確認する",
    "ref": "https://github.com/OWNER/REPO/pull/123"
  }
}
```

### 次の実行に判断を残す

`memory` は設定を変えずに使えます。判断と理由を `decision`、参照先の絶対 HTTP(S) URL の配列を `watch`、次に確認する点を `next_check` に書きます。少なくとも 1 項目に内容が必要で、`memory` 全体で 4 KiB までです。`next_check` だけでは実行を予約しません。

タスクごとに 1 件を保存します。`memory` を省略すれば前の内容が残ります。新規実行では omp に参考情報として渡し、現在の状態を確認するよう指示します。指示や承認としては扱いません。`resume` は元の会話を使います。

プロンプトやモデルなどの[実行内容](#前回と同じ状態なら-omp-を起動しない)を変更しても、引き継ぎは残ります。引き継ぎを書いた実行の開始時と現在の実行内容が違えば、`task_changed: true` を付けて omp に渡し、現在の指示を優先するよう伝えます。変更前の判断を根拠に omp の起動を省かないよう、起動前チェックには渡しません。タスクの目的やリポジトリを変えて前の判断が不要になった場合は、`reveil task memory clear TASK` で削除してください。タスクを削除すると引き継ぎも消え、同じ ID で作り直しても戻りません。

引き継ぎを更新できるのは、現在の内容を残した実行と、その保存後に新しく開始した実行です。たとえば、実行 B が引き継ぎを保存した後で、それより古い実行 A を再開しても、A の `memory` は B の内容を上書きしません。`reveil task memory clear TASK` で削除すると、削除前からある会話は元の書き手も含めて引き継ぎを復活させられません。

この場合も実行結果は保存し、`follow_up` や `hold` はそれぞれの条件で判断します。`reveil ui` の実行詳細では **Events** に **Task memory protected** と表示します。`reveil --json show RUN_ID` では該当イベントの `data.memory_ignored` が `stale` になります。

同じ会話で作業を続けても、その実行が残した引き継ぎと未開始の追加確認は、作業中や承認待ちには消えません。再開後に失敗、結果不明、`needs_attention` の報告で終わった場合は破棄します。中断や時間切れの場合は、デーモンが停止を確認するまで保持します。

確認した引き継ぎだけを削除するには、次の 1 行目が返した `source_run` と `revision` を、それぞれ `RUN_ID` と `REVISION` に指定します。

```sh
reveil --json task memory show TASK
reveil --json task memory clear TASK --if-source RUN_ID --if-revision REVISION
```

2 つの条件は必ず一緒に指定します。同じ会話が内容を更新した場合も `revision` が変わります。確認後に更新または削除されていれば、操作せず `state_changed` を返します。最新の内容を読み直してください。両方の条件を省くと、削除時点の引き継ぎが対象になります。

`reveil ui` ではタスク詳細の **Context** で **Task memory** を確認し、**Clear memory** を選びます。確認画面の実行 ID と世代が一致する場合だけ削除します。古い履歴で世代を取得できない場合は、デーモンを更新してから読み直してください。予約済みの追加確認、過去のレポート、指示全文、会話は消えません。認証情報や秘密は書かないでください。

### 保留中の PR を引き継ぐ

リリース待ちなどで後日同じ PR の作業を続ける場合、`success` または `no_changes` の `result.json` に `hold` を付けます。`summary` から URL やコミットを読み取る必要はありません。

```json
{
  "outcome": "no_changes",
  "summary": "リリース後に既存の PR を更新します。",
  "artifacts": [],
  "hold": {
    "pr": "https://github.com/OWNER/REPO/pull/123",
    "head": "0123456789abcdef0123456789abcdef01234567",
    "reason": "リリース PR #456 のマージ待ち"
  }
}
```

`pr` は認証情報、クエリ、フラグメントを含まない PR の HTTP(S) URL で、最大 2048 バイトです。`head` は 40 桁または 64 桁の完全なコミット ID、`reason` は空でない 1 行、240 文字以内です。

`reveil --json task hold show TASK` は記録に `source_run` と `updated_at` を加えて返します。記録がなければ `null` です。Tern のタスク詳細では **Held pull request** に表示します。

タスクごとに 1 件を保存します。省略すれば前の記録を保持します。解決後は `"hold": {"resolved": "https://github.com/OWNER/REPO/pull/123"}` のように同じ URL を指定します。古い会話を再開しても、その後の実行が更新・解決した情報を上書きできません。

プロンプトの変更やタスクの無効化では消えません。タスクを削除した場合や、記録した実行の成功が取り消された場合は破棄します。保留は作業の許可でもロックでもなく、次回の実行時刻も変えません。作業を続ける前に、PR が開いていること、対象リポジトリと HEAD が記録に合うことを確認してください。

### 追加確認を予約する

レポート 1 件につき `follow_up` を 1 件指定できます。`reschedule = true` は不要です。

| 項目 | 指定方法 |
| --- | --- |
| `after` | レポートを読んでからの時間。`15m` 以上 `7d` 未満。範囲外は予約しない |
| `key` | 同じ確認に使い続けるキー。先頭は ASCII 英数字、以降は ASCII 英数字と `-`、`_`、`.`、`:`。最大 128 バイト |
| `reason` | 確認する内容と理由を 1 行、240 文字以内で指定 |
| `ref` | 任意。参照先の絶対 HTTP(S) URL。最大 2048 バイト |

同じタスクで同じキーの有効な予約が残っていれば、先の予約を維持します。追加確認から再予約できるのは同じキーだけです。初回を含めて最大 3 回で、最初の依頼から 7 日で失効します。失効後は通常の実行から同じキーで新しく予約できます。追加確認から `next_run` は変更できません。[先取り](#先取り)した実行からの予約も受け付けません。

追加確認は新しい実行です。デーモンの停止中に予定時刻を過ぎても、未開始の予約は期限内なら再起動後に実行できます。人が指定した次回の予定が残っている間や、同じタスクのロック、実行枠、使用量の制限で開始できない間は、期限まで待ちます。承認待ちの作業を自動で再開することはありません。

`reveil ui` の Overview とタスク詳細の **Schedule** では、**Pending follow-ups** で依頼理由（**Requested because**）と現在の待機理由（**Current wait**）を分けて表示します。失効までの残り時間を確認し、予約元や開始を妨げている実行を開けます。タスク詳細では、最新の状態と予約 ID が一致しなければ待機理由を表示しません。

取り消すには **Schedule** の **Cancel follow-up** を選ぶか、CLI で一覧の **Reservation ID** を指定します。

```sh
reveil task follow-up list TASK
reveil task follow-up cancel TASK KEY --if-reservation ID
```

キーは再利用できますが、予約 ID は予約ごとに変わります。UI と `--if-reservation` 付きの CLI は、確認した予約が失効・終了したり、別の予約に置き換わったりすると `state_changed` を返し、新しい予約を残します。`--if-reservation` を省くと、操作時点でそのキーに該当する予約を取り消します。古いデータに予約 ID がない場合は、更新後のデーモンを起動して一覧を読み直してください。

`reveil --json status` の `follow_ups` は失効が近い順です。`reason` は依頼理由、`wait.kind` と `wait.reason` は現在の状態と理由、`remaining_seconds` は失効までの秒数です。たとえば `wait.kind` が `task_lock` なら `wait.blockers` にロックを保持する実行 ID が入ります。

予定時刻を過ぎても開始できず、失効まで 24 時間以内になった予約には 1 回だけ予告します。まだ予定時刻が来ていない予約や、起動直前に Tern の状態を照会しているだけの予約は対象外です。開始できないまま失効したら、予告とは別に[通知](#通知)します。

実行詳細の **Timeline** は予約元の実行 ID で関連付けます。後日同じキーを使っても別の案件です。各実行の結果と成果物、現在の待機理由、次回予定と失効期限、累計費用、実行時間、人の対応待ち時間を確認できます。会話を読めない場合や単価が不明な場合は、判明した分の下限と不明な分を区別します。

**Human wait** には通常のマージ待ちを含めません。[PR の監視](#マージ後の自動解除)で確認不能や要手動確認になった場合は、異常を検知してから正常なマージ待ちに戻るか、人の対応待ちが終わるまでを計上します。

タスクを無効にしたり、プロンプトや `follow_up` などの[実行内容](#前回と同じ状態なら-omp-を起動しない)を変更したりすると、未開始の予約を取り消します。引き継ぎは残ります。タスクを削除すると、予約と引き継ぎの両方を破棄します。

失効や取り消しの理由は **Timeline** と予約元の `show RUN_ID` に残ります。イベントの `data.follow_up_end` で、期限切れ（`expired`）、手動取消（`manual_cancel`）、タスクの変更・無効化・削除（`task_changed`、`task_disabled`、`task_removed`）、追加確認の無効化（`follow_ups_disabled`）、予約元の結果の撤回（`source_withdrawn`）を区別できます。

実行開始時とレポートを読む時点でタスクの実行内容が違う場合、古い実行の `next_run`、`follow_up`、`candidates` は反映しません。`memory` は[実行内容の変更前](#次の実行に判断を残す)に書かれたものとして保存します。実行結果は保存し、採用しなかった理由を `reveil show RUN_ID` のイベントに残します。

## 同時実行とロック

同じタスクは重ねて実行しません。キュー待ち、実行中、人の対応待ち、未解除の失敗などがあると、次の定期実行は `skipped` になり、手動の `run` も受け付けません。別のタスクとの競合には、必要な期間に応じて次のどちらかを使います。

### 実行全体の上限

`config.toml` の既存の `[settings]` を編集します。次の例では全体で 4 件、テストを実行するタスクは 2 件、計測は 1 件までです。

```toml
[settings]
max_concurrent = 4

[settings.resource_limits]
tests = 2
measurement = 1
```

テストだけなら `resources = ["tests"]`、計測も行うタスクなら `resources = ["tests", "measurement"]` を指定します。名前は ASCII 英数字と `._-` で付けます。未定義の名前や配列内の重複は設定エラーです。

- 全体と必要なリソースの両方に空きがあるタスクから、予定時刻順に起動します。特定のリソースを待つ間も、ほかのタスクは先に進めます。`max_preflight_concurrent` が 1 以上のときは、[`probe` や `resources` なしの `preflight`、`sources` 比較](#起動前チェック)を全体の枠が埋まっている間も専用の先行枠で先に実行し、不要な実行をキューから消化します。
- `run` は空きを待ちます。`resume` は空きがなければエラーになるため、後で再開してください。
- 人の対応待ちは全体とリソースの枠を解放しますが、同じタスクのロックは保持します。人がタブで作業を続けると再び実行数に含め、上限に達している間は新しい自動実行を始めません。

### 名前付きロック

共有ブラウザを使う間だけ排他制御したい場合などは、実行中の omp に次の操作を指示します。`RUN_ID` は reveil が指示に含める実行 ID です。ロック名は事前宣言不要で、同じ名前を保持できる実行は 1 件です。

```sh
reveil lock acquire ui-verify --run RUN_ID --wait 30m
```

取得に成功したときだけ共有資源を使い、作業後に `reveil lock release ui-verify --run RUN_ID` で解放します。保持者は `reveil lock list` で確認できます。

`acquire` は `starting` / `working` の実行だけが使えます。取得済みの同じ実行が再度取得しても成功します。`--wait` を省くと 1 回だけ試し、指定すると 5 秒ごとに再試行します。成功は終了コード 0、ほかの実行が保持したまま待ち時間が切れると 3 です。取得順は保証しません。

終了、対応待ち、中断などで実行枠を手放すとロックも自動で解放します。再起動時も実行中でない保持者のロックを解除します。保持者以外が強制解除する場合は、共有資源を使用中でないことを確認して `reveil lock release NAME --force` を使ってください。これはタスク自体のブロックを解除する `clear` とは別の操作です。

## 起動前チェック

omp に依頼する前に、実行できる状態か、作業対象があるかをシェルコマンドで判定できます。

| 設定 | 実行場所とタイミング | 1 コマンドの上限 | 実行ディレクトリ内のログ |
| --- | --- | --- | --- |
| `probe` | `repo`。実行枠と `resources` の確保前に先行枠で実行 | 60 秒 | `probe.log` |
| `preflight` | `repo`。`resources` が空なら先行枠、`resources` ありなら確保後に実行 | 60 秒 | `preflight.log` |
| `worktree_preflight` | 新しい worktree。`wt` のフック完了後、タブ作成前 | 5 分 | `worktree-preflight.log` |

`settings.max_preflight_concurrent`（既定値 `2`）が 1 以上のとき、対象となるチェック（`probe`、`resources` を宣言していないタスクの `preflight`、および後続チェックがないタスクの `sources` 比較）は、実行枠（`max_concurrent`）が空いているかどうかにかかわらず専用の先行枠で先に実行されます。`max_preflight_concurrent = 0` にすると先行枠を使わず、実行枠と `resources` の確保後にまとめて実行します。

たとえば、更新候補があるときだけ共有ブラウザを使う場合は、候補を探す処理とブラウザの確認を分けます。

```toml
resources = ["browser"]
probe = ["$HOME/.config/reveil/bin/find-updates"]
preflight = ["$HOME/.config/reveil/bin/check-browser"]
```

`find-updates` が `10` を返せば実行枠もブラウザも確保せずに終了します。通過した実行はキューに残って全体枠と `browser` の空きを待ち、本起動時に `check-browser` を実行します。

- **待機中の鮮度**: 先行枠で実行した `probe` や `resources` なしの `preflight` は、通過後にキューで長く待った場合でも本起動時に再実行しません。そのため、チェック結果は待機中に古くなることがあります。共有リソースを使う操作や作業直前に再確認したい条件は、`resources` を宣言したタスクの `preflight` または `worktree_preflight` に置いてください。
- **`sources` の先行比較と再取得**: `sources` を先行枠で比較して通過した場合、fetch した起点コミットは 60 秒以内であれば本起動に再利用し、それを超えた場合は本起動時に再 fetch します。いずれの場合も、実際に worktree を作成する起点コミットに対して候補選択と `sources` 判定を確定します。
- **リポジトリ排他と時間切れ**: 同じリポジトリの `probe`、`preflight`、reveil の fetch は同時に実行しません。先行枠はリポジトリロックを非待機で取得し、ほかの実行がロック中のリポジトリは飛ばして空いているリポジトリを先に処理します。先行チェック全体が `timeout` や開始期限を超えた場合はタスクをロックせず `skipped` にします。

`probe` と `preflight` は元のチェックアウトで動きます。最新のリモートの内容で判断するには、たとえば `worktree_preflight = ["test -f README.md || exit 10"]` とします。

各コマンドはデーモンの環境で `/bin/sh -c` により順に実行します。`worktree_preflight` にはリポジトリ排他がないため、その中で起点のブランチを fetch しないでください。

| 終了コード | その回の扱い |
| --- | --- |
| `0` | 次のチェックへ進む |
| `10` | 作業対象なし。残りのチェックと omp を実行せず `no_changes`。通知なし |
| `11` | 判定不能。残りのチェックを続け、すべて通ればキーや `sources` が同じでも omp を起動 |
| その他・時間切れ | 残りのチェックと omp を実行せず `skipped`。失敗したコマンドと出力末尾を `summary` に残して通知 |

チェックで終了しても同じタスクはブロックしません。作成済みの worktree は片付けます。定期実行、手動の `run`、追加確認でチェックしますが、`resume` やタブでの続行時には実行しません。

外部 API から対象を取得できず、omp に判断を任せたい場合は `exit 11` を使います。後続のチェックが `10` やエラーを返した場合は、その結果で止まります。以前 `11` をエラーとして使っていたチェックは、停止させるなら `1` などに変更してください。

どの段階のチェックでも次の環境変数を使えます。該当する情報がない変数は未設定です。

| 環境変数 | 内容 |
| --- | --- |
| `REVEIL_RUN_ID` / `REVEIL_TASK_ID` | 今回の実行 ID とタスクキー |
| `REVEIL_TRIGGER` | `regular`、`manual`、`rescheduled`、`pulled_forward`、`follow_up` のいずれか |
| `REVEIL_FOLLOW_UP_KEY` / `REVEIL_FOLLOW_UP_REF` | 追加確認のキーと、指定があれば参照先 |
| `REVEIL_MEMORY_PATH` | 引き継ぎがある場合に、起動時点の `task memory show` の内容を JSON で保存したファイル。[実行内容の変更前](#次の実行に判断を残す)に書かれた引き継ぎは渡さない |
| `REVEIL_PREFLIGHT_KEY` | チェックが比較用のキーを書き込むファイルのパス |
| `REVEIL_CANDIDATES` | チェックが個別に調べる候補の JSON 配列を書き込むファイルのパス |

### 候補ごとに調査結果を記録する

一覧から毎回一部だけ調べる場合は、一覧全体を 1 つのキーにせず、候補ごとに識別子 `key` と、再調査が必要な変化を表す `fingerprint` を渡します。次の例では、チェックが `$REVEIL_CANDIDATES` に 2 件を書き、`0` で終了します。

```json
[
  {"key":"src/a.ts","fingerprint":"v3"},
  {"key":"src/b.ts","fingerprint":"v1"}
]
```

配列は UTF-8 で 64 KiB、512 件まで。`key` は一覧内で一意にします。両方の文字列は各 1〜256 バイトで、前後の空白と制御文字は使えません。たとえばファイルの内容と CI の結果に基づいて判断するなら、両方を `fingerprint` に含めてください。

reveil は未調査の候補だけを元の順序で `pending-candidates.json` に書き、ファイルの場所を omp に伝えます。チェックのログには調査済みの候補も含まれます。omp は `success` または `no_changes` の `result.json` に、判断が済んだ分だけを報告します。

```json
{
  "outcome": "no_changes",
  "summary": "a.ts は修正不要。b.ts は未調査。",
  "artifacts": [],
  "candidates": [
    {"key":"src/a.ts","decision":"入力の上限は呼び出し側で検証済み","recheck_after":"7d"}
  ]
}
```

この例では次回も `b.ts` が残ります。`a.ts` は内容が変わるか 7 日経つと再び対象になります。`decision` は理由を含む 1 行（1〜1,024 バイト）、`recheck_after` は `1s`〜`30d` です。重複や今回の一覧にないキーなどの誤りがあると、`candidates` 全体を採用せず、実行結果は保存します。

- `[]` または全件が調査済みなら、omp を起動せず `no_changes` になります。`probe` だけを設定し `sources` を使わない場合、リソース確保前に比較できます。後続のチェックがあれば、それらが通った後に比較します。
- 一覧を書かなければ従来のキーや `sources` で比較します。一覧があれば全体のキーより優先します。読めない一覧や不正な形式は「対象なし」ではなく判定不能です。
- 実行内容や `inputs` が変わると再評価します。`sources` も指定した場合は、作業の起点のコミットも比較に使います。手動実行と次回変更による実行では調査済みの候補も渡し、追加確認では一覧による絞り込みをしません。
- `reveil --json show RUN_ID --events-only` の `preflight candidates selected` という記録で、今回渡す候補 `data.pending_candidates` と再利用した件数 `data.reused` を確認できます。

### 前回と同じ状態なら omp を起動しない

たとえば依存関係の更新候補をチェックで列挙し、採用の可否だけを omp に判断させる場合、候補を表すキーを `REVEIL_PREFLIGHT_KEY` が指すファイルに書いて `0` で終了します。

```sh
printf '%s\n' 'pino 10.4.0>10.4.1' > "$REVEIL_PREFLIGHT_KEY"
```

すべてのチェックに通った後、同じタスクでキーを記録した直前の実行と比較します。前回が `no_changes` で、**キーと実行内容の両方が同じ**なら、omp を起動せず前回の結論を引き継ぎます。日数で採用条件が変わる場合は、その判定もキーに含めてください。

実行内容は展開後のプロンプト、モデルと推論レベル、advisor、リポジトリと起点、各段階の起動前チェック、`sources`、制限時間、omp に許可した次回変更の範囲、`follow_up` の設定から判定します。スニペットの内容を変えると再評価します。説明文や実行予定だけを変えても再評価しません。

最後に書かれた内容を使います。空または空白だけならキーなしです。UTF-8 として読めないキーや、改行を含めて 64 KiB（65,536 バイト）を超えるキーは、`sources` だけで判断せず判定不能として扱います。比較時の判定不能は `history --reason preflight_inconclusive` で確認できます。次の比較でも、それ以前の判断は使いません。

手動の `run`、次回変更による実行、追加確認ではキーが同じでも再確認します。先取りした実行では通常どおり比較します。

### 外部ファイルの変更で再判定する

チェックがリポジトリ外のスクリプトや設定ファイルを使う場合、`inputs` にそのパスを指定します。

```toml
preflight = ["$HOME/.config/reveil/bin/check-deps"]
inputs = ["~/.config/reveil/bin/check-deps", "~/.config/reveil/deps.toml"]
```

`inputs` は絶対パスまたは `~/` で始まるパスの配列です。glob は展開しません。パスや内容が変わると、キーや `sources` が前回と同じでも再判定します。ファイルの作成・削除も変更です。読めないファイル、ディレクトリ、チェック中に変わった内容は判定不能として扱います。

`inputs` だけでは起動を省きません。候補一覧、キー、`sources` のいずれかと組み合わせてください。`inputs` の変更で引き継ぎ、追加確認、次回指定は失われません。

### 対象ファイルに変更があるときだけ実行する

リポジトリの内容だけで判断できるタスクには、`[defaults]` または対象タスクに `sources` を指定します。たとえば、Rust のコード、依存関係の宣言、README のいずれかが変わったときだけ整合性を調べる設定です。

```toml
sources = ["src/**/*.rs", "Cargo.toml", "README.md"]
```

パスはリポジトリのルートから `/` 区切りで指定します。`*` はディレクトリをまたがず、`**/` は 0 階層以上に一致します。絶対パスや `./`、`../` は使えません。継承した指定を外すには `sources = []` とします。

`preflight` の後に fetch し、前回の起点と今回の起点を比較します。直前に準備を開始した実行が `success` または `no_changes` で、実行内容も対象ファイルも変わっていなければ、worktree とタブを作らず `no_changes` にします。追加・削除も変更です。改名では新旧どちらかのパスが一致すれば実行します。

- 初回、前回の失敗後、比較元のコミットが消えた場合など、変更なしと確認できなければ通常どおり実行します。今回の fetch 自体に失敗した場合は古い内容で実行しません。
- キーも使う場合は、前回が `no_changes` でキーも一致する必要があります。`worktree_preflight` を指定すると、最後に書かれたキーを確認するため、worktree を作りチェックを終えてから判定します。起動を省いた場合は worktree を片付けます。
- 手動の `run`、次回変更による実行、追加確認では、差分がなくても再確認します。チェック自体が終了コード 10 を返した場合は別です。
- 新版の公開、Issue の追加、時間の経過は Git の差分に現れません。こうしたタスクには、外部の状態を反映した起動前チェックのキーを使ってください。

## タスクごとの費用予算

`[defaults]` または対象タスクに、米ドルで正の金額を指定します。日次・週次の片方だけでも構いません。タスクに書いた `budget` は既定の `budget` 全体を置き換えます。

```toml
budget = { daily_usd = 5, weekly_usd = 20 }
```

予算の判定では、リクエストごとの費用を 0.000000001 米ドル単位に四捨五入してから合算します。たとえば 0.10 米ドルのリクエスト 10 件で 1 米ドルの上限に達します。集計はタスクの `timezone` に従い、日次は午前 0 時、週次は月曜の午前 0 時にリセットします。

どちらかの上限に達すると、その期間と上限ごとに 1 回通知します。両方が予算内になるまで、定期実行と次回指定は `skipped`、先取りは停止、追加確認は期限まで待機します。見送った定期実行は後でまとめて実行しません。

予算は新しい自動起動を止める設定です。進行中の実行は中断しません。手動の `run` と `resume` は可能で、その費用も含めます。会話の記録から確認できた金額を使うため、実際の請求額の上限は保証しません。

`reveil --json status` の `budgets.<タスクキー>` で `limits`、`spent`、`state` を確認できます。`checking` は集計待ち、`available` は予算内、`exceeded` は上限到達です。`spent.incomplete` が `true` の場合は単価不明や会話の欠落などがあり、金額は下限です。Tern では **Task budgets** に表示します。見送った実行は `reveil --json history --reason budget_exceeded` で調べられます。

## 使用量に合わせた先送りと先取り

`config.toml` に `[usage]` を追加すると、デーモンが `omp usage --json` の残量とリセット時刻を見て実行時刻を調整します。省略時は調整しません。

```toml
[usage]
command = ["omp", "usage", "--json"]
refresh = "5m"
defer_margin = "5m"
pull_lookahead = "5h"
advisor_provider = "openai-codex"

[usage.windows."anthropic/5h"]
defer_below = 15
pull_within = "2h"
pull_min_remaining = 30
pull_floor = 50

[usage.windows."anthropic/7d"]
defer_below = 10
pull_within = "24h"
pull_min_remaining = 30
```

`command`、`refresh`、`defer_margin`、`pull_lookahead` は上の値が既定です。`refresh` は 1 分以上です。`advisor_provider` は任意で、`advisor_model` 未指定時の判定にだけ使います。omp のモデル設定は変更しません。

`windows` には `<provider>/<scope.windowId>` を 1 件以上指定します。割合はすべて使用済みではなく**残りのパーセント**（0～100）です。`model` と `advisor_model` の `/` より前をプロバイダー名として照合します。メインの `model` が未指定なら、通常の omp 設定からプロバイダーを推測して先送りすることはありません。

設定にない枠、モデル固有の上限、リセット時刻がない上限は使いません。読み取りに失敗した場合や、結果が `refresh` の 3 倍より古い場合は、新たな先送り・先取りを行いません。エラーは `reveil --json status` の `usage.error` で確認できます。

### 先送り

予定の実行を始めるとき、メインモデルのどのアカウントにも `defer_below` 未満の枠があれば、その回を `skipped` にします。いずれかのアカウントで不足した枠がすべてリセットされる最も早い時刻に `defer_margin` を足し、[次回の予定](#次回実行の変更)に設定します。`task list` で `usage:` から始まる理由を確認でき、`task reschedule TASK --clear` で取り消せます。

キューで待っている間に `reveil task reschedule` で次回の時刻を指定した場合も、先送りの条件を満たせば待機中の回は `skipped` になります。ただし、手動で指定した次回の時刻は変更しません。

advisor の残量だけでは先送りしません。手動の `run` と `usage_defer = false` のタスクも先送りしません。

### 先取り

リセットまでが `pull_within` 以内で、残量が `pull_min_remaining` 以上の枠があるとき、次の予定が `pull_lookahead` 以内のタスクを早めに実行します。`pull_within` と `pull_min_remaining` は対で指定します。

- メインモデルと advisor のうち、レポートに載っているプロバイダーごとに、どの枠も `defer_below` を下回らず、すべての `pull_floor` を満たすアカウントが必要です。レポートにないプロバイダーは、`pull_floor` の指定がなければ判定から外し、指定があれば先取りしません。
- `pull_floor` を指定した枠がレポートにない場合も先取りしません。上の例では 7 日枠に余裕があっても、5 時間枠の残りが 50% 未満なら先取りしません。
- 有効なタスクを予定の近い順に選びます。実行中と待機中の分を除いて、全体と必要なリソースの両方に空きがある場合だけ起動します。同じ枠の同じリセットまでに先取りするのは 1 タスクにつき 1 回です。
- 開始前にメインモデルの残量が不足した場合は、先取り分だけを `skipped` にします。次回の予定は変更しません。

先取りで **omp への指示の送信段階まで進んだ場合**、`pull_lookahead` 内の最初の通常予定は `skipped` になります。イベントに `occurrence covered by an early run`、要約に先取りした実行の ID が残ります。起動前チェックで終了した場合は通常予定を残します。ただし準備中に予定が来た場合は、同じタスクの重複として扱います。

先取りは RRULE を変えず、変更済みの次回実行も置き換えません。先取りした実行がレポートで指定した `next_run` は無視します。omp が次回の時刻を決めるタスクや、予定より早く始めたくないタスクには `pull = false` を指定してください。

## Tern での実行

### 作業場所とブランチ

デーモンは `base_remote` から `base_branch` を fetch し、取得したコミットの SHA を `wt switch --create` の `--base` に渡します。差分判定の後に別の fetch でリモート追跡ブランチが動いても、判定したコミットから作業を始めます。元のチェックアウトの未コミット変更や未 push のコミットは取り込みません。プロジェクトの指示やスキルも新しい worktree から読み込みます。

同じリポジトリの fetch は準備・片付けを通して直列に実行します。準備時に失敗したら 10 秒後に 1 回だけ再試行し、再び失敗したら古い参照を使わず `failed` にします。

ブランチ名は `omp/<Unix 秒>-<slug>` です。`slug` はタスクキーの英数字・`-`・`_` 以外を `-` に変えた先頭 40 文字です。履歴、ローカル、リモートと重複する場合は `-2`、`-3` と末尾に番号を付けます。omp にはこのブランチで作業し、元のチェックアウトを変更しないよう指示します。

### 会話とタブ

`tern_session` に `reveil TASK` というタブを作り、worktree を作業ディレクトリにしてログインシェルから omp を起動します。新しい実行では自動再開を無効にし、advisor は標準のサービス階層を使います。承認への自動回答や権限の緩和は行いません。

初回の指示全文は `initial-prompt.txt` に保存し、そのファイルを読むよう伝える短い指示を 1 回だけ貼り付けます。omp が反応するまでは 3 秒おきに最長 30 秒、Enter だけを再送します。状態は画面の文字ではなく、同梱の [omp 拡張](src/launch/extension.ts) が書く `state.json` で確認します。拡張の起動を確認できなければ、指示を送りません。

実行タブで `/new`、`/resume`、`/branch` による会話の置き換えはできません。同じ会話内を移動する `/tree` は使えます。Tern の自動復元や `/fork` によるコマンドの再実行も起動ガードが拒否します。会話の切り替えや複数の会話ファイルを検出した場合は、別の会話に入力したりタブを閉じたりせず、進行中の実行を `interrupted` にします。

### タイムアウト

`timeout` は実行枠を確保してから数えます。起動前チェック、fetch、`wt` のフック、CI やツールの待ち時間を含みます。キュー待ちや人の対応待ちは含みません。デーモンを再起動しても期限は延びません。

初回と `resume` の指示には、現在の区間の開始時刻、締め切り、指示作成時点の残り時間を含めます。`timeout = "30m"` で準備に 8 分かかれば、残りは 22 分です。保存した初回の指示を再読しても期限は延びません。実行詳細では残り時間と期限超過を確認できます。

手動で続行すると新しい実行区間になり、その時点のタスクの `timeout` で期限を設定し直します。`show` の `first_started_at` は最初の開始時刻、`started_at` は現在の区間の開始時刻です。Tern の Started と Duration も現在の区間を表します。

## 結果と復旧

`reveil show RUN_ID` で `status`、`summary`、`released`、イベントを確認します。`released = true` なら、その実行は同じタスクの次回起動を妨げません。

| 状態 | 意味と次の操作 |
| --- | --- |
| `queued` | 開始待ち。実行枠、リソース、Tern の接続を `status` で確認。不要なら `interrupt` で取り消す |
| `starting` / `working` | 準備中または作業中。止める場合は `interrupt` |
| `success` / `no_changes` | 作業完了または変更不要。`summary` と `artifacts` を確認 |
| `attention` | 承認待ち、または omp が `needs_attention` と報告。実行タブと報告を確認 |
| `failed` / `timed_out` / `interrupted` | 失敗、時間切れ、中断。原因を調べ、作業を続けるかブロックを解除する |
| `unknown` | 送信や結果を確定できない。再実行の前に会話、変更、作成済みの PR などを確認 |
| `skipped` | 重複、起動前チェックの失敗、使用量の調整、自動実行の停止などで見送った予定。理由は `summary` に残る |
| `missed` | デーモンの停止などで実行時刻を過ぎた予定。自動では実行し直さない |
| `cancelled` | 開始前に取り消した実行 |

### 続けるか、次の実行を許可するか

- **承認や質問に答える**：対象の Tern タブで内容を確認して回答します。`resume` は回答を代行しません。実行中の `interrupt` は omp に `Esc` を送るため、承認画面では拒否になります。
- **同じ作業を続ける**：`reveil resume RUN_ID` を使います。元の omp が待機していればそのタブを使い、終了していれば保存した会話を新しいタブで開きます。再開指示は拡張経由で新しいメッセージとして渡し、入力欄の下書きには触れません。会話や worktree がなければ作り直さず、再開を拒否します。
  方針を伝えて再開するには `--message "方針 B で続けてください"` を付けます。長い指示は `--message-file PATH`、標準入力なら `--message-file -` で渡せます。最大 64 KiB で、再開指示の末尾に加わり、元のタスクの指示と矛盾する場合は優先されます。作業場所や報告方法の規則は変わりません。内容は会話に残るため、認証情報を含めないでください。ツールの承認待ちには使えません。
- **次の実行を許可する**：作業を続ける必要がなければ `reveil clear RUN_ID` でタスクのロックを解除します。タブ、会話、worktree、履歴は削除しません。キュー待ち、実行中、停止処理中は解除できません。中断後は `awaiting_stop` が `false` になってから操作してください。

`clear` 自体は再実行しません。新しい worktree で今すぐやり直す場合だけ、解除後に `reveil run TASK` を実行してください。

### レポートと片付け

omp が待機状態になっただけでは成功としません。reveil が指示に追加した保存先の `result.json` と会話の状態を照合します。レポートには `outcome`（`success`、`no_changes`、`needs_attention`、`failed`）、空でない `summary`、成果物の絶対 URL の配列 `artifacts` を記載します。成果物がなければ `[]` です。

レポートは作業の完了時に書きます。途中の報告を残すと、omp が止まった時点で最終結果として扱われます。再開や人の返信後にも新しい報告が必要です。報告の欠落、必須項目の不備、JSON の構文エラー、1 MiB を超えるレポートは `unknown` になります。報告済みの対応待ちに advisor の返答だけが続いた場合は、未解決の `attention` を維持します。

`success` / `no_changes` のときだけ、任意の [`next_run`](#omp-に次回を指定させる)、[`memory` と `follow_up`](#引き継ぎと追加確認)、[`candidates`](#候補ごとに調査結果を記録する)、[`hold`](#保留中の-pr-を引き継ぐ) を使えます。いずれかの値が不正でも、その項目だけを無視し、結果とほかの有効な項目を保存します。採用しなかった理由は `reveil show RUN_ID` のイベントで確認できます。

`success` / `no_changes` では結果と会話参照を保存し、実行タブを閉じて `wt remove` で worktree を片付けます。

- 人が追加したペインがある、または実行ペインがなく安全に閉じられない場合は、タブの残りと worktree を保持し、`cleanup` に `skipped` と記録します。
- 同じリポジトリの設定が残っていれば、起点のブランチを再度 fetch します。失敗しても削除は試み、`cleanup` とログに記録します。
- 強制削除はしません。未コミットの変更がある worktree や、`wt` がマージ済みと判定できないブランチは残ります。削除に失敗した場合は通知しますが、次の実行はブロックしません。

### 残った worktree を調べる

```sh
reveil cleanup list
reveil cleanup inspect RUN_ID
reveil cleanup retry RUN_ID
```

`list` と `inspect` はデーモン停止中も使えます。`inspect` は、既にパスがない実行も ID で調べられます。`reveil ui` では **Cleanup** で行を開き、パス、ブランチ、PR、残した理由を確認します。再試行するには **Retry cleanup** を選び、対象を確認します。

`retryable: true` は再試行の候補です。デーモンは実行時に、元のリポジトリ・worktree・ブランチと一致し、ほかの実行が使っていないことを確認します。タブを閉じる必要がある場合、元の会話が作業中だったり、別のペインがあったりすれば片付けません。復旧や再開が必要な作業も残します。

手動の再試行では、受付時と削除直前に Git の状態を確認します。未コミットの変更、未追跡ファイル、進行中の Git 操作があれば中止します。通常の自動片付けと異なり、`.gitignore` の対象も保護します。`.env` や除外ディレクトリ内のメモなど、必要なファイルは worktree の外へ退避してから再試行してください。

`cleanup: pending` は受け付けたという意味です。結果は `cleanup inspect RUN_ID` で確認します。処理中にデーモンが停止した場合、次回起動時に `interrupted` と記録し、自動で再試行しません。前の `wt remove` がまだ動いている間は、手動の再試行も受け付けません。

### マージ後の自動解除

人が PR をマージすれば次の実行に進めるタスクでは、`auto_clear_merged_pr = true` を指定できます。デーモンから認証済みの GitHub CLI（`gh`）を使えるようにし、omp には `needs_attention` の `artifacts` に `https://github.com/OWNER/REPO/pull/番号` を 1 件だけ記録するよう指示します。

デーモンは起動時と 5 分ごとに確認します。報告後に同じリポジトリの実行ブランチから `base_branch` にマージされ、PR の URL が一致し、同じ会話が待機したままのときだけ、`clear` と同様にロックを解除します。履歴は `attention` のままで、タブと worktree も残ります。

監視中の実行には、確認後に `pr_check` が付きます。実行詳細や `reveil --json show RUN_ID` で最終確認時刻 `checked_at`、最後に正常に確認できた時刻 `last_success_at`、連続失敗回数 `failures`、理由 `reason` を確認できます。

| 表示 | `pr_check.state` | 対処 |
| --- | --- | --- |
| Waiting for merge | `waiting` | 通常のマージ待ち。一時的な問い合わせ失敗は次の確認を待つ |
| Check unavailable | `unavailable` | 3 回連続で確認できない。`gh` の認証、通信、Tern を確認する |
| Manual review required | `manual` | URL やブランチの不一致、フォーク、報告前のマージなど。PR と実行内容を照合する |

通常のマージ待ちでは通知しません。確認不能または手動確認が必要な状態になるとロックを残して通知します。同じ異常が続く間は、再起動しても重複して通知を登録しません。正常に戻ると未送信の異常通知を取り消します。

PR が未マージのまま閉じたことを確認すると、ロックを残して[通知](#通知)を 1 件登録します。Tern の Overview では **Needs action** に移り、**PR closed** と表示します。PR が閉じたままなら、デーモンを再起動しても同じ通知を新たに登録しません。

`reveil show RUN_ID` で作業内容を確認し、続けるなら `reveil resume RUN_ID`、次の実行を許可するなら `reveil clear RUN_ID` を使います。PR を再オープンした場合は、デーモンが確認するとマージ待ちに戻ります。

フォークからの PR や成果物が複数ある実行は自動解除の対象外です。GitHub や Tern に確認できない場合や、確認中に作業を再開した場合も解除しません。

## launchd による常駐

ログイン中のユーザーの LaunchAgent として登録します。`sudo` は不要です。フォアグラウンドで `daemon run` を起動している場合は、先に `reveil daemon stop` で正常終了してください。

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

### 常駐版の更新

同じパスのバイナリを入れ替えた後は `reveil service restart` を使います。このリポジトリでは `mise run deploy` で release ビルド、`~/.local/bin/reveil` へのインストール、`service restart` をまとめて実行できます。初回登録には使えません。

### 登録内容と競合

- 登録はユーザーごとに 1 つです。plist は `~/Library/LaunchAgents/com.github.smasato.reveil.plist` です。reveil が管理するため、dotfiles などで別途配布しないでください。
- 登録時の `PATH` と設定ファイル・状態ディレクトリの絶対パスを保存します。シェルの環境全体や認証情報はコピーしません。既定以外の保存先を使う場合は、以後の操作でも同じパスを指定します。`mise run deploy` には `REVEIL_CONFIG` / `REVEIL_STATE_DIR` を使います。
- 別のプログラムや異なる設定・状態ディレクトリを指す登録は上書きしません。切り替える場合は元のパスで `service uninstall` を実行した後、新しいパスで `service install` を実行します。シンボリックリンクなど通常ファイルでない plist も拒否します。
- 既存の登録を引き継ぐ場合は `KeepAlive.SuccessfulExit=false` と正の `ThrottleInterval` を維持します。新規登録時の `ThrottleInterval` は 10 秒です。異なる再起動方針は上書きしません。

## トラブルシューティング

まず `reveil doctor` で設定、SQLite、LaunchAgent、デーモンとの通信、ツール、Tern への接続を確認します。タスクの実行、fetch、worktree の作成、omp の起動は行いません。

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

キューと停止理由は `reveil status`、個別の実行は `reveil show RUN_ID` で確認します。

| 症状 | 確認と対処 |
| --- | --- |
| `config_error` がある | `reveil config check` で対象ファイルを特定して修正します。正常な設定を読み込むと新規実行を再開します。 |
| `queued` のまま、`backend_uncertain` が `true` | Tern に接続できないか、追跡中の実行を確認できません。Tern の起動と `tern` のパスを確認します。復旧前に[開始期限](#キューの開始期限)に達した予定は見送ります。 |
| 手動実行が `state_changed` または開始前に `cancelled` | [実行時の設定](#実行前の確認と条件付き操作)が変わっていないか、エラーまたは `summary` にある項目を `reveil task show TASK --explain` で確認します。 |
| `task_config_errors` がある | 該当タスクの設定を直し、`reveil config check` で確認します。ほかのタスクは動作を続けます。 |
| `dispatch_suspensions` に停止理由がある | 対象のタスク、リポジトリ、共通環境のどこで起動が失敗したか確認し、原因を直して[該当範囲だけ再開](#起動失敗による停止を解除する)します。 |
| fetch や `wt` の準備で `failed` | `setup.log` でリモート、ブランチ、認証、フックの承認を確認します。タブも worktree も作る前の失敗なら `clear` は不要です。 |
| 指示の送信に失敗した | 自動で再送しません。omp が待機中で会話にメッセージがなく、安全にタブを閉じられた場合は `failed` として片付け、ロックを解除します。送信の有無が不明なら、会話とイベントを確認してから復旧します。 |
| Tern 再起動後に `interrupted` になった | Tern の自動復元では omp を再起動しません。元の会話と worktree を確認し、`reveil resume RUN_ID` を使います。 |
| `Unix socket path is too long` | `daemon.sock` を含むパスを 104 バイト未満にします。CLI とデーモンの両方で短い `--state-dir` を指定してください。 |

### 起動失敗による停止を解除する

同じ範囲で起動が 3 回連続で失敗すると、その範囲の未開始のキューを取り消します。停止中の定期実行は `skipped` になり、手動の `run` も受け付けません。既に進行中の作業は中断しません。`reveil --json status` の `dispatch_suspensions` に範囲 `scope`、対象 `key`、理由 `reason`、停止時刻 `since`、失敗回数 `failures` が出ます。

| 失敗した箇所 | 停止範囲 | 原因を直した後の操作 |
| --- | --- | --- |
| タスク固有の起動前チェックを実行できない | `task` | `reveil daemon resume --task TASK` |
| 起点を fetch できない | `repo` | `reveil daemon resume --repo PATH`。`key` に表示されたリポジトリのパスを指定 |
| Tern や omp の共通障害、原因を特定できない起動失敗 | `global` | `reveil daemon resume`。全体停止の理由は `dispatch_suspended` にも表示 |

起動前チェック自体が実行でき、終了コードで失敗を報告した場合は、その回だけ見送ります。起動に成功すると、そのタスクとリポジトリ、共通環境の停止前の失敗回数をリセットします。別のリポジトリでの成功は、そのリポジトリ以外の fetch 失敗回数に影響しません。

停止状態と失敗回数は再起動後も残ります。複数の停止がある場合はそれぞれを解除してください。引数なしの `daemon resume` は全体停止だけを解除します。見送った予定は再実行しません。

## 保存先と通知

設定は `XDG_CONFIG_HOME`、状態は `XDG_STATE_HOME` に従います。設定ファイルは `--config` / `REVEIL_CONFIG`、状態ディレクトリは `--state-dir` / `REVEIL_STATE_DIR` で個別に変更できます。CLI とデーモンには同じパスを指定します。

状態ディレクトリの既定は `~/.local/state/reveil/` です。

| 相対パス | 内容 |
| --- | --- |
| `state.sqlite3` | 実行状態、承認待ちの詳細、履歴、イベント、会話参照、引き継ぎ、PR の保留と監視状態、追加確認の予約、通知の送信待ちと診断記録、予算の通知記録、スケジュールの進捗、起動失敗と停止範囲、次回の変更、名前付きロック、手動実行の再試行用キー |
| `daemon.sock` | CLI とデーモン間の Unix ソケット |
| `daemon.log` | LaunchAgent の標準出力と標準エラー |
| `runs/RUN_ID/initial-prompt.txt` | 作業場所や報告方法を含む初回の指示全文 |
| `runs/RUN_ID/memory.json` | 起動前チェックに渡す引き継ぎの写し。現在の実行内容で書かれた引き継ぎと、チェックがある場合のみ作成 |
| `runs/RUN_ID/candidates.json` | 起動前チェックが書いた候補一覧 |
| `runs/RUN_ID/pending-candidates.json` | 調査済みの候補を除いて omp に渡した一覧 |
| `runs/RUN_ID/*.log` | `probe.log`、`preflight.log`、`setup.log`、`worktree-preflight.log`、`cleanup.log` |
| `runs/RUN_ID/result.json` | 初回の結果レポート。`resume` 後は `segment-N/result.json` |
| `runs/RUN_ID/sessions/` | omp が保存する実行の会話ファイル。SQLite には参照を保存 |
| `runs/RUN_ID/launches/` | 起動ごとの記録、拡張が報告する `state.json`、拒否した再起動の `refusals.jsonl` |

この版が読み書きする SQLite のスキーマは **v8 のみ**です。非対応のデータベースは自動移行・初期化せず、変更を加えずにエラーを返します。履歴、結果、会話は自動削除しません。

既存の v8 の履歴はそのまま使えます。`kind` がない旧イベントも復旧や集計に使います。ただし、以前の実行内容を照合できない履歴からは、キーや `sources` による起動の省略は行いません。

### 通知

対応待ち、失敗、中断、タイムアウト、結果不明、起動前チェックの失敗、予算への到達、自動実行の停止、Tern への接続待ちの開始、worktree の削除失敗を macOS に通知します。[自動解除を待っている PR](#マージ後の自動解除) が未マージのまま閉じたときも通知します。正常終了や作業対象なしでは通知しません。

[手動実行の設定変更による取消](#実行前の確認と条件付き操作)、[追加確認の失効予告と失効](#追加確認を予約する)、[`max_unchecked` による未確認の警告](#タスクの最終確認)も通知します。

デーモンは実行状態の変更と一緒に通知を SQLite の送信待ちキュー（Outbox）に保存します。送信中も次の予定や CLI からの要求を処理します。`osascript` に渡せなければ、失敗してから順に 5 秒後、30 秒後、5 分後に再送します。初回を含めて最大 4 回です。送信前に状態を確認し、回答済みの承認や解除済みのロック、取り消した予約の失効予告、確認が済んだタスクの警告は破棄します。

終了時は送信を最長 2 秒待ち、未送信分は次の起動時に引き継ぎます。送信成功は `osascript` が正常終了したという意味で、画面への表示や既読は確認できません。正常終了から送信記録の更新までにデーモンが停止すると、同じ通知が再送されることがあります。

`reveil ui` の Overview と Runs にある **Notification delivery** で、送信待ちと直近の送信結果を確認できます。**Test notification** を選び、確認画面で送信すると、`reveil doctor --test-notification` と同じテスト通知を 1 件送ります。テスト通知は自動で再送しません。診断記録には通知本文やコマンド引数を保存しません。`reveil --json status` の `outbox` でも確認できます。

| フィールド | 意味 |
| --- | --- |
| `pending` | 初回の送信を終えていない件数 |
| `retrying` | 再送待ちまたは再送中の件数 |
| `next_retry_at` | 次の再送予定時刻。再送待ちがなければ `null` |
| `failed` | 直近 24 時間に再送の上限に達した件数 |
| `last_success_at` | 最後に macOS への引き渡しに成功した時刻。未記録なら `null` |
| `last_failure_at` | 最後に引き渡しに失敗した時刻。成功後も残る |
| `last_failure_kind` | `environment_unavailable`（実行環境）、`missing_executable`（コマンドなし）、`permission_denied`（権限）、`spawn_failed`（起動不可）、`timeout`（時間切れ）、`nonzero_exit`（異常終了）。失敗記録がなければ `null` |

通知が表示されない場合は「スクリプトエディタ」の通知許可と集中モードを確認してください。常駐時のログは `tail -f "$HOME/.local/state/reveil/daemon.log"` で確認できます。

## 開発

Rust 2024 を使います。Rust、hk、pkl のバージョンは [mise.toml](mise.toml) に固定しています。一部のテストは omp 拡張を `bun` で実行するため、`bun` を `PATH` に含めてください。

| コマンド | 内容 |
| --- | --- |
| `mise run fmt` | Rust コードを整形 |
| `mise run check` | 全ターゲットを型チェック |
| `mise run clippy` | 警告をエラーとして Clippy を実行 |
| `mise run test` | テストを実行 |
| `mise run ci` | フォーマット確認、Clippy、テストを順に実行 |

`hk check` / `hk fix` も使えます。Git フックは自動インストールしません。`mise run deploy` は検証ではなく[常駐版の更新](#常駐版の更新)です。

macOS SDK 27 でリンクエラーになる環境では、次のパスに SDK 26.5 がインストールされている場合に限り、明示的に指定してビルドできます。

```sh
SDKROOT=/Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk \
  mise exec -- cargo build --locked --release
```
