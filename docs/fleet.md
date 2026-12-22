# Tern の Worker と Fleet

タスクを実行する端末を **Worker** と呼びます。端末ごとに確認するなら個別ウィジェット、複数台の実行枠や復旧待ちをまとめて確認するなら **Reveil Fleet** を使います。Fleet は監視専用です。各 Worker が独立してスケジュールとロックを管理します。

## 個別の Worker を表示する

各 Worker で reveil の CLI と常駐版を更新します。複数台を使う場合は、各端末の `config.toml` の `[settings]` に異なる ID を設定してください。

```toml
[settings]
worker_id = "studio"
worker_name = "Studio"
```

設定を反映したら、`reveil --json status --worker` で `online` が `true`、`worker_id` が指定した値になっていることを確認します。個別表示する Worker で、リポジトリのルートから次を実行します。

```sh
tern plugin install ./plugins/reveil
```

Tern の Widget Bar の編集画面で **Studio**（`reveil/studio`）を追加します。1 台だけなら ID と名前を省略し、**Reveil**（`reveil/status`）を選べます。Tern Remote で接続しているウィンドウにも表示できます。個別表示だけなら SSH は不要です。

## Fleet で集計する

集計端末に同じプラグインをインストールします。Tern デーモンが読む `~/.config/reveil/fleet.json`（`XDG_CONFIG_HOME` 設定時はその下の `reveil/fleet.json`）に、監視対象を 1〜27 台指定します。

```json
[
  { "id": "mini", "local": true },
  { "id": "studio", "ssh": "studio.example" }
]
```

この例では集計端末自身も `worker_id = "mini"` の Worker です。監視だけに使う端末では `local` の行を除きます。各 `id` は接続先の `worker_id` と一致させ、ID と接続先を重複させないでください。

Fleet は Tern Remote とは別に各リモート Worker へ SSH 接続を維持します。事前にホスト鍵を照合して登録し、Tern デーモンの実行ユーザーが対話なしで接続できることを確認してください。

```sh
ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes studio.example \
  '"$HOME/.local/bin/reveil" --json status --worker'
```

リモートの実行ファイルが別の場所にある場合は、該当する行に `"binary": "/opt/homebrew/bin/reveil"` のように絶対パスを指定します。集計用の JSON にプロンプト、会話、承認内容、エラーの詳細は含みません。

`fleet.json` を作成・変更したら `tern plugin reload reveil` を実行し、Widget Bar に **Reveil Fleet**（`reveil/fleet`）を追加します。集計端末のプラグインは Fleet だけを提供します。個別表示に戻すには `fleet.json` を別の場所へ移し、再読み込みします。

`Fleet 2/2 online · 1/6` は、2 台とも接続中で、合計 6 枠のうち 1 枠を使用中という意味です。ポインターを重ねると、対応待ちの内訳、最長待ち時間、マージ待ち、キューと各端末の状態を確認できます。復旧待ちのある端末を先頭に表示します。マージを待つだけの実行は警告に含めません。

macOS の集計端末では、リモート Worker で新たに対応が必要になると通知します。初回の取得では通知しません。切断後も同じ対応待ちは再通知しません。ローカルの通知は従来どおり各端末のデーモンが担当します。新着を区別するため、`status --worker` は実行 ID の代わりにハッシュ化した識別子 `action_tokens` を返します。旧版の Worker では新着通知を利用できません。

待ち時間は Worker が報告または失敗を記録した時刻から数えます。実行中の承認待ちは依頼時刻を使います。PR の確認に失敗した場合も、失敗を検出した時刻ではなく実行の報告時刻が起点です。

- **Daemon offline**: CLI は応答していますが、reveil デーモンが停止しています。
- **Worker ID mismatch**: 接続先の ID が設定と異なります。SSH の接続先と両端末の設定を確認します。
- **Disconnected** / **Stale**: SSH 接続が切れたか、15 秒を超えて更新がありません。プラグインが再接続を試みます。

これらの端末は、正常な応答が戻るまで実行枠と件数の合計から除外します。

## CLI で Fleet を監視する

集計端末では Tern を開かずに同じ `fleet.json` を使えます。CLI は `config.toml` の隣を探します。`--config` または `REVEIL_CONFIG` で設定ファイルを変えた場合も、その隣に置きます。監視だけなら集計端末で reveil デーモンを動かす必要はありません。

```sh
reveil fleet status
reveil fleet dashboard
reveil fleet attention
reveil fleet doctor
reveil fleet schedule --next 12h
```

`status` は実行枠、キュー、対応待ちの内訳と最終応答を一度表示します。`dashboard` と `status --watch` は同じ画面を 5 秒ごとに更新します。終了は Ctrl-C です。`attention` と `doctor` も `--watch` を使えます。`--json` と組み合わせると、更新ごとに JSON を 1 行出力します。

`attention` の `REPLY` は返答待ち、`RECOVERY` は復旧待ち、`REVIEW` は手動確認です。`CHECK` は PR の確認失敗、`CLOSED` は未マージでの終了、`UNKNOWN` は未分類です。`MERGE` はマージ待ちで、対応件数と最長待ち時間 `OLDEST` には含めません。旧版の Worker が返せない内訳は `-` で表示します。個別の実行を調べるには、その Worker で `reveil attention` を実行してください。

`doctor` は SSH 接続、CLI、デーモン、Worker ID を順に確認します。CLI とデーモンのバージョンが違う場合も `FAIL` です。単発の診断で `FAIL` があれば終了コードは 1 です。`doctor --watch` の最終正常応答と再接続回数は、そのコマンドの起動中だけ記録します。別の端末に接続した場合や認証に失敗した場合は、まず `fleet.json` の `id` と SSH の接続先を照合してください。

## Worker ごとの混雑を予測する

`reveil fleet schedule --next 12h` は各 Worker で [`schedule --group-by hour --estimate-load`](cli/analytics.md#実績と予定を分析する) と同じ予測を計算し、集計端末の時刻で並べます。`--next` は既定で `24h`、1 秒から 366 日までの秒単位です。各 Worker の CLI と常駐版を更新してから使ってください。

`Use` は枠の予測使用率、`Queue` はその時間帯に待つ実行の平均件数、`Wait` は延べ待ち時間です。`At limit` で枠やリソースが上限に達する時間帯を確認できます。`No estimate` は見積もれなかった予定です。別の Worker に空きがあっても待ち時間は減りません。Fleet はタスクを移動しません。
