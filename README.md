<h1 align="center">
  <img src="docs/public/reveil.svg" alt="reveil のロゴ" width="160" height="160">
  <br>
  reveil
</h1>

<p align="center">
  <a href="docs/installing.md#必要なもの"><img alt="macOS" src="https://img.shields.io/badge/platform-macOS-416B78?style=for-the-badge"></a>
  <a href="Cargo.toml"><img alt="Rust 1.95 以上" src="https://img.shields.io/badge/Rust-1.95%2B-A44C30?style=for-the-badge"></a>
</p>

<p align="center"><strong>手元の Mac で omp の定期実行を管理する CLI</strong></p>

<p align="center">
  <a href="docs/installing.md">インストール</a> ·
  <a href="docs/getting-started.md">クイックスタート</a> ·
  <a href="docs/cli/index.md">CLI</a> ·
  <a href="docs/dashboard.md">ダッシュボード</a> ·
  <a href="docs/README.md">ドキュメント</a>
</p>

> [!CAUTION]
> **reveil は私が自分のために作っているツールです。**
> 私の開発環境や作業手順に合わせており、第三者の利用は想定していません。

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

- [変更があるときだけ実行する](docs/scheduling/preflight.md#対象ファイルに変更があるときだけ実行する)。前回の確認後に対象ファイルもタスクの内容も変わっていなければ、`sources` の指定により omp の起動を省きます。
- [専用の worktree で作業する](docs/runs/index.md#作業場所とブランチ)。この例では `origin/main` を fetch し、取得したコミットから作業を始めます。手元の未コミットの変更は含みません。
- [Tern で結果を確認する](docs/dashboard.md)。reveil は実行ごとにタブを開き、結果と会話を保存します。承認や返答が必要なときはタブを残し、macOS に通知します。

依存関係の更新や PR の作成もプロンプトで指示できます。専用の PR・CI ワークフローや Web UI はありません。

## クイックスタート

macOS、起動済みの Tern、認証済みの `omp`、Worktrunk（`wt`）が必要です。前提条件の詳細は[インストール](docs/installing.md)を参照してください。

### 1. ソースからビルドする

`~/.local/bin` を `PATH` に含め、このリポジトリのルートで実行します。

```sh
mise trust
mise install
mise exec -- cargo build --locked --release
install -d "$HOME/.local/bin"
install -m 755 target/release/reveil "$HOME/.local/bin/reveil"
reveil --version
```

### 2. タスクを作る

`README.md` がある対象リポジトリのルートで実行します。`~/.config/reveil/config.toml` が既にある場合は `init` を省きます。

```sh
reveil config init
reveil task add readme-check \
  --repo "$PWD" --base-remote origin --base-branch main \
  --timezone Asia/Tokyo --rrule "FREQ=DAILY" --dtstart "2026-01-01T09:00:00" \
  --timeout 10m \
  --prompt "README.md だけを読み、セットアップ手順を日本語で短く要約してください。
ファイルの変更、スクリプトの実行、インストール、コミット、push はしないでください。
確認できたら no_changes で報告し、summary に要約を入れてください。
確認できなければ成功扱いにせず、理由を報告してください。"
reveil config check
```

### 3. デーモンを起動して 1 回試す

別のターミナルで `reveil daemon run` を起動したままにし、元のターミナルで手動実行します。表示された `id` で `RUN_ID` を置き換えてください。

```sh
reveil run readme-check
reveil wait RUN_ID
reveil show RUN_ID
```

### 4. 定期実行を有効にする（任意）

```sh
reveil task enable readme-check
reveil task list
```

詳しい手順と解説は[クイックスタート](docs/getting-started.md)、ログイン時の自動起動は[launchd による常駐](docs/daemon.md)を参照してください。

## よく使うコマンド

| コマンド | 目的 |
| --- | --- |
| `reveil task list` | タスクを次回の実行時刻順に見る |
| `reveil task show TASK` | 設定、展開後のプロンプト、次回の予定、最終確認、直近 10 件の履歴を見る |
| `reveil run TASK --dry-run` | 起動せずにキューに追加できるか調べ、`guard` を得る |
| `reveil run TASK` | 定期実行の有効・無効を問わず 1 回実行する |
| `reveil status` | 実行枠、キュー、追跡中の実行、設定エラーを調べる |
| `reveil attention` | 人の対応が必要な実行と、可能な操作を見る |
| `reveil history [TASK] [--limit N]` | 新しい順に履歴を見る。既定は 20 件 |
| `reveil show RUN_ID` | 結果、作業場所、成果物、時系列のイベントを見る |
| `reveil interrupt RUN_ID` | 未開始なら取り消し、開始後なら中断する |
| `reveil resume RUN_ID` | 同じ worktree と会話で作業を再開する |
| `reveil clear RUN_ID` | 作業を再開せず、同じタスクの次の実行を許可する |
| `reveil ui` | [Tern のダッシュボード](docs/dashboard.md)を開く |
| `reveil fleet dashboard` | [複数の Worker の状況](docs/fleet.md#cli-で-fleet-を監視する)をターミナルで監視する |
| `reveil doctor` | 設定、常駐環境、ツール、Tern への接続を[診断する](docs/troubleshooting.md) |
| `reveil cleanup list` | [残った worktree](docs/runs/recovery.md#残った-worktree-を調べる) の場所、経過時間、理由、関連 PR を見る |

主なコマンド一覧、デーモン要否、`--json` 出力の仕様は[CLI リファレンス](docs/cli/index.md)を参照してください。全サブコマンドとオプションは `reveil --help` または `reveil COMMAND --help` で確認できます。

## ドキュメント

| 分類 | ガイド |
| --- | --- |
| はじめに | [インストール](docs/installing.md) · [クイックスタート](docs/getting-started.md) · [シェル補完](docs/shell-setup.md) |
| 設定 | [設定](docs/configuration.md) · [設定項目リファレンス](docs/configuration/reference.md) · [タスクファイルとスニペット](docs/configuration/tasks-and-snippets.md) |
| スケジュールと実行制御 | [スケジュール](docs/scheduling/index.md) · [起動前チェックと差分判定](docs/scheduling/preflight.md) · [引き継ぎと追加確認](docs/scheduling/continuity.md) · [同時実行とロック](docs/scheduling/concurrency.md) · [費用予算と使用量調整](docs/scheduling/budgets-and-usage.md) |
| 実行と復旧 | [Tern での実行](docs/runs/index.md) · [結果・復旧・片付け](docs/runs/recovery.md) |
| ダッシュボードと Fleet | [Tern のダッシュボード](docs/dashboard.md) · [Tern の Worker と Fleet](docs/fleet.md) |
| CLI と自動化 | [CLI リファレンス](docs/cli/index.md) · [スクリプト実行と条件付き操作](docs/cli/automation.md) · [実績分析・予測・レポート](docs/cli/analytics.md) |
| 運用とヘルプ | [launchd による常駐](docs/daemon.md) · [保存先とデータ互換性](docs/directories.md) · [通知](docs/notifications.md) · [トラブルシューティング](docs/troubleshooting.md) |
| 開発 | [開発](docs/development.md) · [ドキュメント目次](docs/README.md) |
