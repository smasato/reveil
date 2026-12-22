# 通知

デーモンは異常や人の対応が必要なイベントを SQLite の Outbox 経由で macOS に通知します。

## 通知するイベント

対応待ち、失敗、中断、タイムアウト、結果不明、起動前チェックの失敗、予算への到達、自動実行の停止、Tern への接続待ちの開始、worktree の削除失敗を macOS に通知します。[自動解除を待っている PR](runs/recovery.md#マージ後の自動解除) が未マージのまま閉じたときも通知します。正常終了や作業対象なしでは通知しません。

[手動実行の設定変更による取消](cli/automation.md#実行前の確認と条件付き操作)、[追加確認の失効予告と失効](scheduling/continuity.md#追加確認を予約する)、[`max_unchecked` による未確認の警告](scheduling/index.md#タスクの最終確認)も通知します。

## 送信キューと再送

デーモンは実行状態の変更と一緒に通知を SQLite の送信待ちキュー（Outbox）に保存します。送信中も次の予定や CLI からの要求を処理します。`osascript` に渡せなければ、失敗してから順に 5 秒後、30 秒後、5 分後に再送します。初回を含めて最大 4 回です。送信前に状態を確認し、回答済みの承認や解除済みのロック、取り消した予約の失効予告、確認が済んだタスクの警告は破棄します。

終了時は送信を最長 2 秒待ち、未送信分は次の起動時に引き継ぎます。送信成功は `osascript` が正常終了したという意味で、画面への表示や既読は確認できません。正常終了から送信記録の更新までにデーモンが停止すると、同じ通知が再送されることがあります。

## 送信状況の確認とテスト通知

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
