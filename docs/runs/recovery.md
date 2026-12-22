# 結果・復旧・片付け

`reveil show RUN_ID` で `status`、`summary`、`released`、イベントを確認します。`released = true` なら、その実行は同じタスクの次回起動を妨げません。

## 実行状態一覧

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

## 続けるか、次の実行を許可するか

- **承認や質問に答える**: 対象の Tern タブで内容を確認して回答します。`resume` は回答を代行しません。実行中の `interrupt` は omp に `Esc` を送るため、承認画面では拒否になります。
- **同じ作業を続ける**: `reveil resume RUN_ID` を使います。元の omp が待機していればそのタブを使い、終了していれば保存した会話を新しいタブで開きます。再開指示は拡張経由で新しいメッセージとして渡し、入力欄の下書きには触れません。会話や worktree がなければ作り直さず、再開を拒否します。
  方針を伝えて再開するには `--message "方針 B で続けてください"` を付けます。長い指示は `--message-file PATH`、標準入力なら `--message-file -` で渡せます。最大 64 KiB で、再開指示の末尾に加わり、元のタスクの指示と矛盾する場合は優先されます。作業場所や報告方法の規則は変わりません。内容は会話に残るため、認証情報を含めないでください。ツールの承認待ちには使えません。
- **次の実行を許可する**: 作業を続ける必要がなければ `reveil clear RUN_ID` でタスクのロックを解除します。タブ、会話、worktree、履歴は削除しません。キュー待ち、実行中、停止処理中は解除できません。中断後は `awaiting_stop` が `false` になってから操作してください。

`clear` 自体は再実行しません。新しい worktree で今すぐやり直す場合だけ、解除後に `reveil run TASK` を実行してください。

## レポートと片付け

omp が待機状態になっただけでは成功としません。reveil が指示に追加した保存先の `result.json` と会話の状態を照合します。レポートには `outcome`（`success`、`no_changes`、`needs_attention`、`failed`）、空でない `summary`、成果物の絶対 URL の配列 `artifacts` を記載します。成果物がなければ `[]` です。

レポートは作業の完了時に書きます。途中の報告を残すと、omp が止まった時点で最終結果として扱われます。再開や人の返信後にも新しい報告が必要です。報告の欠落、必須項目の不備、JSON の構文エラー、1 MiB を超えるレポートは `unknown` になります。報告済みの対応待ちに advisor の返答だけが続いた場合は、未解決の `attention` を維持します。

`success` / `no_changes` のときだけ、任意の [`next_run`](../scheduling/index.md#omp-に次回を指定させる)、[`memory` と `follow_up`](../scheduling/continuity.md)、[`candidates`](../scheduling/preflight.md#候補ごとに調査結果を記録する)、[`hold`](../scheduling/continuity.md#保留中の-pr-を引き継ぐ) を使えます。いずれかの値が不正でも、その項目だけを無視し、結果とほかの有効な項目を保存します。採用しなかった理由は `reveil show RUN_ID` のイベントで確認できます。

`success` / `no_changes` では結果と会話参照を保存し、実行タブを閉じて `wt remove` で worktree を片付けます。

- 人が追加したペインがある、または実行ペインがなく安全に閉じられない場合は、タブの残りと worktree を保持し、`cleanup` に `skipped` と記録します。
- 同じリポジトリの設定が残っていれば、起点のブランチを再度 fetch します。失敗しても削除は試み、`cleanup` とログに記録します。
- 強制削除はしません。未コミットの変更がある worktree や、`wt` がマージ済みと判定できないブランチは残ります。削除に失敗した場合は通知しますが、次の実行はブロックしません。

## 残った worktree を調べる

```sh
reveil cleanup list
reveil cleanup inspect RUN_ID
reveil cleanup retry RUN_ID
```

`list` と `inspect` はデーモン停止中も使えます。`inspect` は、既にパスがない実行も ID で調べられます。`reveil ui` では **Cleanup** で行を開き、パス、ブランチ、PR、残した理由を確認します。再試行するには **Retry cleanup** を選び、対象を確認します。

`retryable: true` は再試行の候補です。デーモンは実行時に、元のリポジトリ・worktree・ブランチと一致し、ほかの実行が使っていないことを確認します。タブを閉じる必要がある場合、元の会話が作業中だったり、別のペインがあったりすれば片付けません。復旧や再開が必要な作業も残します。

手動の再試行では、受付時と削除直前に Git の状態を確認します。未コミットの変更、未追跡ファイル、進行中の Git 操作があれば中止します。通常の自動片付けと異なり、`.gitignore` の対象も保護します。`.env` や除外ディレクトリ内のメモなど、必要なファイルは worktree の外へ退避してから再試行してください。

`cleanup: pending` は受け付けたという意味です。結果は `cleanup inspect RUN_ID` で確認します。処理中にデーモンが停止した場合、次回起動時に `interrupted` と記録し、自動で再試行しません。前の `wt remove` がまだ動いている間は、手動の再試行も受け付けません。

## マージ後の自動解除

人が PR をマージすれば次の実行に進めるタスクでは、`auto_clear_merged_pr = true` を指定できます。デーモンから認証済みの GitHub CLI（`gh`）を使えるようにし、omp には `needs_attention` の `artifacts` に `https://github.com/OWNER/REPO/pull/番号` を 1 件だけ記録するよう指示します。

デーモンは起動時と 5 分ごとに確認します。報告後に同じリポジトリの実行ブランチから `base_branch` にマージされ、PR の URL が一致し、同じ会話が待機したままのときだけ、`clear` と同様にロックを解除します。履歴は `attention` のままで、タブと worktree も残ります。

監視中の実行には、確認後に `pr_check` が付きます。実行詳細や `reveil --json show RUN_ID` で最終確認時刻 `checked_at`、最後に正常に確認できた時刻 `last_success_at`、連続失敗回数 `failures`、理由 `reason` を確認できます。

| 表示 | `pr_check.state` | 対処 |
| --- | --- | --- |
| Waiting for merge | `waiting` | 通常のマージ待ち。一時的な問い合わせ失敗は次の確認を待つ |
| Check unavailable | `unavailable` | 3 回連続で確認できない。`gh` の認証、通信、Tern を確認する |
| Manual review required | `manual` | URL やブランチの不一致、フォーク、報告前のマージなど。PR と実行内容を照合する |

通常のマージ待ちでは通知しません。確認不能または手動確認が必要な状態になるとロックを残して通知します。同じ異常が続く間は、再起動しても重複して通知を登録しません。正常に戻ると未送信の異常通知を取り消します。

PR が未マージのまま閉じたことを確認すると、ロックを残して[通知](../notifications.md)を 1 件登録します。Tern の Overview では **Needs action** に移り、**PR closed** と表示します。PR が閉じたままなら、デーモンを再起動しても同じ通知を新たに登録しません。

`reveil show RUN_ID` で作業内容を確認し、続けるなら `reveil resume RUN_ID`、次の実行を許可するなら `reveil clear RUN_ID` を使います。PR を再オープンした場合は、デーモンが確認するとマージ待ちに戻ります。

フォークからの PR や成果物が複数ある実行は自動解除の対象外です。GitHub や Tern に確認できない場合や、確認中に作業を再開した場合も解除しません。
