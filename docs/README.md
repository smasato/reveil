# reveil ドキュメント

reveil のドキュメントは、役割ごとに `docs/` 配下へ分割して管理しています。

## 目次

### はじめに

- [インストール](installing.md): 必要な環境、ソースからのビルド、既存環境を更新するときの確認事項
- [クイックスタート](getting-started.md): タスクの作成、デーモン起動、手動実行、定期実行の有効化まで
- [シェル補完](shell-setup.md): `reveil completion` の設定方法と動的補完の動作

### 設定

- [設定](configuration.md): ファイル構成、優先順位、検証と編集、デーモンの再読み込み
- [設定項目リファレンス](configuration/reference.md): `[settings]`、`[tasks.<キー>]`、`[defaults]` の全項目
- [タスクファイルとスニペット](configuration/tasks-and-snippets.md): `tasks/*.toml`、`[prompt]`、`snippets/*.md` の `{{include}}`

### スケジュールと実行制御

- [スケジュール](scheduling/index.md): RRULE、`dtstart`、開始期限、最終確認、次回実行の変更、omp による次回指定
- [起動前チェックと差分判定](scheduling/preflight.md): `probe`・`preflight`・`worktree_preflight`、先行枠、候補ごとの記録、キー比較、`inputs`、`sources`
- [引き継ぎと追加確認](scheduling/continuity.md): `memory`、`hold`、`follow_up` の仕組みと操作
- [同時実行とロック](scheduling/concurrency.md): 実行全体の上限、`resource_limits`、名前付きロック
- [費用予算と使用量調整](scheduling/budgets-and-usage.md): タスクごとの日次・週次予算、`[usage]` による先送りと先取り

### 実行と復旧

- [Tern での実行](runs/index.md): worktree とブランチ、会話とタブ、タイムアウト
- [結果・復旧・片付け](runs/recovery.md): 状態一覧、再開と解除、レポートと自動片付け、残った worktree の確認、PR マージ後の自動解除

### ダッシュボードと Fleet

- [Tern のダッシュボード](dashboard.md): `reveil ui` のタブ、Insights、Timeline、承認待ち、キー操作
- [Tern の Worker と Fleet](fleet.md): 個別 Worker ウィジェット、`fleet.json` による集計、CLI 監視、混雑予測

### CLI と自動化

- [CLI リファレンス](cli/index.md): 操作コマンド一覧、出力形式、`--json` の主なフィールド、エラーと保存結果
- [スクリプト実行と条件付き操作](cli/automation.md): `attention`、イベントと履歴の絞り込み、`--if-guard`・`--idempotency-key`、一時的なモデル変更、`wait`
- [実績分析・予測・レポート](cli/analytics.md): `insights`、`schedule --estimate-load`、`simulate`、日次・週次レポート

### 運用とヘルプ

- [launchd による常駐](daemon.md): LaunchAgent の登録・更新・解除、登録内容と競合
- [保存先とデータ互換性](directories.md): XDG 設定、状態ディレクトリのファイル構成、SQLite スキーマ互換性
- [通知](notifications.md): macOS 通知の対象、Outbox による再送と破棄、テスト通知、`status.outbox`
- [トラブルシューティング](troubleshooting.md): `reveil doctor`、症状別の確認と対処、起動失敗による停止の解除

### 開発

- [開発](development.md): Rust 2024、`mise.toml` タスク、`hk`、macOS SDK のビルド手順

## ドキュメントの配置ルール

- プロジェクトの概要、短いクイックスタート、日常コマンド表、全体へのリンクはルートの [README.md](../README.md) に置きます。
- 詳細な仕様や設定リファレンスは該当する機能ページに 1 か所だけ書き、他ページからは相対パスの `.md` リンクで参照します。
- ページを追加・移動した場合は、このファイルとルートの [README.md](../README.md) のリンクを合わせて更新します。
