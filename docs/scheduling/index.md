# スケジュール

reveil はタスクごとの `rrule`、`dtstart`、`timezone` から次回実行時刻を計算します。実行前の絞り込みや負荷の制御については、[起動前チェックと差分判定](preflight.md)、[引き継ぎと追加確認](continuity.md)、[同時実行とロック](concurrency.md)、[費用予算と使用量調整](budgets-and-usage.md)を参照してください。

## 繰り返し規則と予定の扱い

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

## キューの開始期限

たとえば毎朝 9:00 の確認を、9:30 までに始められなければ見送るには、対象タスクに `max_start_delay` を設定します。

```sh
reveil task set readme-check max_start_delay 30m
reveil --json history readme-check --status queued --fields id,scheduled_at,start_deadline
reveil --json history readme-check --reason start_deadline_exceeded --since 7d --all
```

期限は予定時刻に `max_start_delay` を足した時刻です。次回だけ時刻を変えた場合は変更後の予定から数えます。実行枠、リソース、Tern の接続を待ったまま期限に達すると、omp を起動せず `skipped` にし、タスクのロックを解放します。後から実行し直すことはありません。

`reveil ui` の Runs には **Start deadline** と残り時間、Insights には見送りの件数が出ます。たとえば 9:25 に実行枠を確保できたら、9:30 を過ぎても作業を続けます。実行枠の確保後は別の制限時間 [`timeout`](../runs/index.md#タイムアウト) を使います。

未設定ならキューでの待ち時間に上限はありません。手動の `run` と `resume` には適用しません。[追加確認](continuity.md#追加確認を予約する)には予約ごとの失効期限があります。

## タスクの最終確認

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

## 次回実行の変更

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

## omp に次回を指定させる

`reschedule = true` にし、「公開から 24 時間未満の版だけが残ったら、条件を満たす時刻に再確認する」など、いつ変更するかを `prompt` に書きます。reveil がレポートの書き方を補います。

```json
{
  "outcome": "no_changes",
  "summary": "更新候補の公開から 18 時間のため、今回は見送りました。",
  "artifacts": [],
  "next_run": {"after": "6h", "reason": "公開から 24 時間後に再確認"}
}
```

`after` はレポートを読んだ時点からの時間です。範囲外なら `reschedule_min` または `reschedule_max` に合わせます。対象は有効なタスクの `success` / `no_changes` だけです。不正な指定や[先取り](budgets-and-usage.md#先取り)した実行の指定は結果を変えずに無視し、理由を `show RUN_ID` のイベントに残します。

指定元の実行が後から対応待ちや失敗に変わった場合、`reschedule` を無効にした場合、指定済みの時間が新しい `reschedule_max` を超える場合も、omp による変更を取り消します。
