# Tern のダッシュボード

`reveil ui` は Overview、`reveil task list -i` は Tasks から始まります。`reveil history readme-check --limit 50 -i` なら、指定タスクの最新 50 件を読み込んで History を開きます。`-i` は `--interactive` の短縮形です。`--json` と併用すると JSON が優先されます。`ui` 自体は `--json` に対応しません。

## タブ一覧

| タブ | 確認できること | 行を開くと |
| --- | --- | --- |
| Overview | 対応が必要な実行、確認が滞ったタスク、追加確認の待機理由、稼働状況、直近の予定 | 実行またはタスクの詳細 |
| Tasks | 有効・無効、次回の予定、最終確認と直近の実行、モデルと推論レベル、説明、リポジトリ。列見出しで並べ替え、状態とリポジトリで絞り込み | タスクの設定、プロンプト、最近の実行 |
| Schedule | 有効なタスク全体で次の 20 件の予定。現地時刻で通常の予定と変更済みの予定を区別 | 選んだ予定の日時とタスクの詳細 |
| Runs | 実行枠、待機中・実行中の件数、タスクのブロック、設定や使用量のエラー | 実行の詳細とイベント |
| History | 読み込んだ履歴の結果、開始時刻、所要時間、ブランチ | 実行の詳細とイベント |
| Cleanup | 残った worktree、理由、経過時間、ブランチ、関連 PR | 実行の詳細と[片付けの再試行](runs/recovery.md#残った-worktree-を調べる) |
| Locks | 保持中の名前付きロック、保持者、取得時刻 | ロックを保持している実行 |
| Insights | 選択期間の実行数、起動を省いた割合、結果の内訳、費用、待ち時間、改善提案 | 選んだタスクの履歴 |

## Insights と見送り理由

Insights では過去 7・14・30 日を切り替えられます。`no_changes` のうち、omp が判断した件数と、omp を起動せずに終えた件数を区別できます。

| 理由 | イベントの `kind` | 結果 |
| --- | --- | --- |
| omp が変更不要と報告 | `agent_no_changes` | `no_changes` |
| 起動前チェックが終了コード 10 を返した、または[未調査の候補](scheduling/preflight.md#候補ごとに調査結果を記録する)がない | `preflight_empty` | `no_changes` |
| 起動前チェックのキーと実行内容が前回と同じ | `preflight_unchanged` | `no_changes` |
| `sources` に該当する変更なし | `sources_unchanged` | `no_changes` |
| 使用量が少ないため先送り | `usage_deferred` | `skipped` |
| 先取り済みのため通常予定を見送り | `early_covered` | `skipped` |
| 同じタスクがロック中のため見送り | `task_locked` | `skipped` |
| タスクの費用が日次または週次の予算に到達 | `budget_exceeded` | `skipped` |
| キューで[開始期限](scheduling/index.md#キューの開始期限)に到達 | `start_deadline_exceeded` | `skipped` |

Insights の **Task outcomes and waits** では、タスクごとに次の値を確認できます。

- **Agent no-change streak** は直近から連続した `agent_no_changes` の回数です。**No-change cost** は連続した分だけでなく、期間中の `agent_no_changes` 全件の費用です。費用の一部しか分からない場合は `≥` で下限を示し、不明な費用を 0 ドルとはみなしません。
- **Human wait** と **Merge wait** は、人の対応待ちと PR のマージ待ちのうち、選択期間に重なる時間の合計です。進行中の待ち時間も含めます。古い履歴で区別できない PR の待ち時間はどちらにも加えません。
- **Lock skips** は同じタスクのロックで見送った回数です。**Follow-up resolved** は終了した[追加確認](scheduling/continuity.md)のうち、omp が次の追加確認を求めずに `success` / `no_changes` を報告した割合です。

変更不要の報告が 3 回以上続くと、**Recommendations** に起動前チェックの導入を勧めるメッセージが出ます。対応待ちや失敗などで 24 時間以上ブロックされ、その間に同じタスクの実行を見送った場合は、確認すべき実行 ID を示します。設定の変更やロックの解除は行いません。

## Schedule・Runs・承認待ち・Timeline

Schedule は RRULE と次回の変更から計算した予定です。変更時刻を過ぎた指定は今後の予定に数えません。追加確認の予約はタスク詳細の **Pending follow-ups** に表示し、定期実行の起動率や平均実行時間の計算には含めません。

キューに入った実行は Runs で確認します。実行詳細の **Execution details** を開くと、**Trigger** で定期実行と先取り、追加確認などを区別できます。Runs と History で **Needs action** を選ぶと、対応が必要な実行だけを表示します。

Overview と Runs では、Tern の応答待ち、起動を停止した範囲と理由、設定に問題があるタスク、通知の送信状況を確認できます。停止を解除するときは、対象のタスクやリポジトリを確認してから再開します。

実行詳細の **Timeline** では、元の実行とそこから予約した[追加確認](scheduling/continuity.md#追加確認を予約する)を一つの案件として追えます。途中の実行から開いても、元の実行までさかのぼれます。

ツールの承認待ちだけを探すには、Runs または History の **Action** で **Needs approval** を選びます。実行詳細の **Tool approval pending** で操作と待ち時間を確認し、**Open Tern tab** で元のタブを開いて回答します。**Needs reply** フィルターには通常の返答待ちと承認待ちの両方が含まれます。`reveil ui` から承認を代行することはありません。

## 操作と更新

- `Tab` / `Shift+Tab` またはクリックでタブを切り替えます。`/` で検索し、`Ctrl+U` で検索欄を空にします。`Enter` または `Esc` で検索欄から一覧に戻ります。検索条件はタブごとに保持します。
- `↑` / `↓` で選び、`Enter` で詳細を開きます。Overview の **Pending follow-ups** では予約元の実行、**Tasks needing a check** では対象タスクを開きます。横幅が広いときは、行をクリックすると右側に詳細のプレビューが出ます。
- `Esc` は手前の画面を閉じるか、前の画面に戻ります。一覧では終了しません。終了は `q` または **Quit** です。検索や理由などの入力中は `q` も文字として扱います。
- `?` は現在の画面のショートカット、`Ctrl+K` は **Quick open**、`Ctrl+R` は **Refresh**、`p` は自動更新の一時停止・再開です。
- タスク詳細では **Run now**（`r`）、**Enable** / **Disable**（`e`）を使えます。**Disable** の確認画面には取り消す追加確認のキーが表示されます。引き継ぎは残ります。有効なタスクの[次回だけを変更](scheduling/index.md#次回実行の変更)するには **Schedule** または **More actions** を開きます。
- 実行詳細では、状態に応じて **Cancel run** / **Interrupt**（`x`）、**Resume**（`r`）、**Unblock task**（`u`、CLI の `clear`）を選べます。`o` は実行元の Tern タブを開きます。

確認画面では自動更新が止まります。操作名のボタンまたは `Ctrl+Enter` で確定します。例えば追加確認を残すなら **Keep follow-up** または `Esc`、取り消すなら **Cancel follow-up** です。確定後の **In progress** 表示中も画面を移動できます。移動しても処理は止まりません。完了までは別の変更を送信できません。

**State changed** は、確認後に予定や実行の状態などが変わり、操作を見送ったことを示します。**Reviewed** と **Latest** を比べ、同じ操作がまだ可能なら **Review latest** または `Enter` で確認画面を開き直せます。改めて確定するまで実行しません。例えばキューから取り消そうとした実行がすでに始まっていても、自動で中断に切り替わることはありません。

通常の一覧は 5 秒ごとに更新します。**Refreshing…** の間も、検索、スクロール、タブの切り替え、終了ができます。**Updated** は最後に取得した時刻です。**Stale** と出ているときは前回の情報が残っているため、現在の状態は接続が戻ってから確認してください。

デーモンの停止中も Tasks、Schedule、保存済みの History、Timeline、Cleanup を参照でき、定期実行の有効・無効を変更できます。Runs と Locks のライブ情報は取得できません。切断前の情報が残っていても、デーモンが必要な操作はできません。
