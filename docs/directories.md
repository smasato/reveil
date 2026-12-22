# 保存先とデータ互換性

設定は `XDG_CONFIG_HOME`、状態は `XDG_STATE_HOME` に従います。設定ファイルは `--config` / `REVEIL_CONFIG`、状態ディレクトリは `--state-dir` / `REVEIL_STATE_DIR` で個別に変更できます。CLI とデーモンには同じパスを指定します。

## 状態ディレクトリの構成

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

## データベースの互換性

この版が読み書きする SQLite のスキーマは **v8 のみ**です。非対応のデータベースは自動移行・初期化せず、変更を加えずにエラーを返します。履歴、結果、会話は自動削除しません。

既存の v8 の履歴はそのまま使えます。`kind` がない旧イベントも復旧や集計に使います。ただし、以前の実行内容を照合できない履歴からは、キーや `sources` による起動の省略は行いません。
