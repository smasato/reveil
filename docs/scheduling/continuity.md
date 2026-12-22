# 引き継ぎと追加確認

omp は `success` / `no_changes` の[レポート](../runs/recovery.md#レポートと片付け)に、次の実行への引き継ぎを `memory` として残せます。別の時刻に追加で確認したい場合は `follow_up` を使います。[`next_run`](index.md#omp-に次回を指定させる) と違い、通常の予定を置き換えません。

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

## 次の実行に判断を残す

`memory` は設定を変えずに使えます。判断と理由を `decision`、参照先の絶対 HTTP(S) URL の配列を `watch`、次に確認する点を `next_check` に書きます。少なくとも 1 項目に内容が必要で、`memory` 全体で 4 KiB までです。`next_check` だけでは実行を予約しません。

タスクごとに 1 件を保存します。`memory` を省略すれば前の内容が残ります。新規実行では omp に参考情報として渡し、現在の状態を確認するよう指示します。指示や承認としては扱いません。`resume` は元の会話を使います。

プロンプトやモデルなどの[実行内容](preflight.md#前回と同じ状態なら-omp-を起動しない)を変更しても、引き継ぎは残ります。引き継ぎを書いた実行の開始時と現在の実行内容が違えば、`task_changed: true` を付けて omp に渡し、現在の指示を優先するよう伝えます。変更前の判断を根拠に omp の起動を省かないよう、起動前チェックには渡しません。タスクの目的やリポジトリを変えて前の判断が不要になった場合は、`reveil task memory clear TASK` で削除してください。タスクを削除すると引き継ぎも消え、同じ ID で作り直しても戻りません。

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

## 保留中の PR を引き継ぐ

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

## 追加確認を予約する

レポート 1 件につき `follow_up` を 1 件指定できます。`reschedule = true` は不要です。

| 項目 | 指定方法 |
| --- | --- |
| `after` | レポートを読んでからの時間。`15m` 以上 `7d` 未満。範囲外は予約しない |
| `key` | 同じ確認に使い続けるキー。先頭は ASCII 英数字、以降は ASCII 英数字と `-`、`_`、`.`、`:`。最大 128 バイト |
| `reason` | 確認する内容と理由を 1 行、240 文字以内で指定 |
| `ref` | 任意。参照先の絶対 HTTP(S) URL。最大 2048 バイト |

同じタスクで同じキーの有効な予約が残っていれば、先の予約を維持します。追加確認から再予約できるのは同じキーだけです。初回を含めて最大 3 回で、最初の依頼から 7 日で失効します。失効後は通常の実行から同じキーで新しく予約できます。追加確認から `next_run` は変更できません。[先取り](budgets-and-usage.md#先取り)した実行からの予約も受け付けません。

追加確認は新しい実行です。デーモンの停止中に予定時刻を過ぎても、未開始の予約は期限内なら再起動後に実行できます。人が指定した次回の予定が残っている間や、同じタスクのロック、実行枠、使用量の制限で開始できない間は、期限まで待ちます。承認待ちの作業を自動で再開することはありません。

`reveil ui` の Overview とタスク詳細の **Schedule** では、**Pending follow-ups** で依頼理由（**Requested because**）と現在の待機理由（**Current wait**）を分けて表示します。失効までの残り時間を確認し、予約元や開始を妨げている実行を開けます。タスク詳細では、最新の状態と予約 ID が一致しなければ待機理由を表示しません。

取り消すには **Schedule** の **Cancel follow-up** を選ぶか、CLI で一覧の **Reservation ID** を指定します。

```sh
reveil task follow-up list TASK
reveil task follow-up cancel TASK KEY --if-reservation ID
```

キーは再利用できますが、予約 ID は予約ごとに変わります。UI と `--if-reservation` 付きの CLI は、確認した予約が失効・終了したり、別の予約に置き換わったりすると `state_changed` を返し、新しい予約を残します。`--if-reservation` を省くと、操作時点でそのキーに該当する予約を取り消します。古いデータに予約 ID がない場合は、更新後のデーモンを起動して一覧を読み直してください。

`reveil --json status` の `follow_ups` は失効が近い順です。`reason` は依頼理由、`wait.kind` と `wait.reason` は現在の状態と理由、`remaining_seconds` は失効までの秒数です。たとえば `wait.kind` が `task_lock` なら `wait.blockers` にロックを保持する実行 ID が入ります。

予定時刻を過ぎても開始できず、失効まで 24 時間以内になった予約には 1 回だけ予告します。まだ予定時刻が来ていない予約や、起動直前に Tern の状態を照会しているだけの予約は対象外です。開始できないまま失効したら、予告とは別に[通知](../notifications.md)します。

実行詳細の **Timeline** は予約元の実行 ID で関連付けます。後日同じキーを使っても別の案件です。各実行の結果と成果物、現在の待機理由、次回予定と失効期限、累計費用、実行時間、人の対応待ち時間を確認できます。会話を読めない場合や単価が不明な場合は、判明した分の下限と不明な分を区別します。

**Human wait** には通常のマージ待ちを含めません。[PR の監視](../runs/recovery.md#マージ後の自動解除)で確認不能や要手動確認になった場合は、異常を検知してから正常なマージ待ちに戻るか、人の対応待ちが終わるまでを計上します。

タスクを無効にしたり、プロンプトや `follow_up` などの[実行内容](preflight.md#前回と同じ状態なら-omp-を起動しない)を変更したりすると、未開始の予約を取り消します。引き継ぎは残ります。タスクを削除すると、予約と引き継ぎの両方を破棄します。

失効や取り消しの理由は **Timeline** と予約元の `show RUN_ID` に残ります。イベントの `data.follow_up_end` で、期限切れ（`expired`）、手動取消（`manual_cancel`）、タスクの変更・無効化・削除（`task_changed`、`task_disabled`、`task_removed`）、追加確認の無効化（`follow_ups_disabled`）、予約元の結果の撤回（`source_withdrawn`）を区別できます。

実行開始時とレポートを読む時点でタスクの実行内容が違う場合、古い実行の `next_run`、`follow_up`、`candidates` は反映しません。`memory` は[実行内容の変更前](#次の実行に判断を残す)に書かれたものとして保存します。実行結果は保存し、採用しなかった理由を `reveil show RUN_ID` のイベントに残します。
