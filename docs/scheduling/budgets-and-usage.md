# 費用予算と使用量調整

タスクごとの日次・週次の費用上限と、モデルプロバイダーの使用量に応じた自動調整を設定できます。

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

予定の実行を始めるとき、メインモデルのどのアカウントにも `defer_below` 未満の枠があれば、その回を `skipped` にします。いずれかのアカウントで不足した枠がすべてリセットされる最も早い時刻に `defer_margin` を足し、[次回の予定](index.md#次回実行の変更)に設定します。`task list` で `usage:` から始まる理由を確認でき、`task reschedule TASK --clear` で取り消せます。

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
