# 実績分析・予測・レポート

過去の実行実績と費用の集計、今後の予定と負荷の予測、設定変更のシミュレーション、日次・週次レポートの出力方法です。いずれもデーモン停止中でも実行できます。

## 実績と予定を分析する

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

## 設定変更の影響を見積もる

```sh
reveil --json simulate --against ./candidate/config.toml --next 7d
```

`simulate` は同じ時刻と履歴を使い、現在の設定 `current` と候補 `candidate` を比較します。候補の隣の `tasks/` と `snippets/` も読みます。ファイルや予約を変更せず、タスクも起動しません。`--next` は 1 秒〜366 日、既定は `7d` です。

`delta` は候補から現在の値を引いた差です。`expected_launches`、`expected_usd`、`waiting_secs` で起動数、費用、待ち時間を比べられます。`tasks` にはタスク別の差分と推定の根拠、`unknown` には実績や単価が不足したタスクなどを返します。

`simulate` も起動前の負荷を含めます。チェックを `preflight` から `probe` に移す場合、`expected_preparation_secs` とリソースの使用時間は別に見てください。新しい段階の所要時間は、その段階の実績がたまるまで予測に反映されません。

費用は直近の起動最大 20 件の実績を使います。`null` は不明、`unestimated` や `unpriced_launches` があれば合計は推定できた分だけです。`budget_usd` は期間にかかる暦日・週の予算額で、すでに使った分を引いた残額ではありません。`over_budget` は目安です。予算による停止を仮定して起動数や費用を切り下げることはありません。

## 日次・週次レポート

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
