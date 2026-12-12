# reveil

macOS 上で、設定したプロンプトを定期的に omp に実行させる CLI スケジューラです。手元の Mac の Tern で動作します。

- 設定の正本は、プロンプトを含む TOML ファイルです。
- デーモンが RRULE の予定に従って、実行ごとに worktree と Tern のタブを作り、omp を起動します。
- 実行状態は SQLite に保存し、Tern のタブ・omp の会話・wt の worktree を関連付けて管理します。
- Web UI や独自の PR・CI ワークフローは持ちません。具体的な作業はプロンプトに記述します。

## 目次

- [前提](#前提)
- [ビルドとインストール](#ビルドとインストール)
- [クイックスタート](#クイックスタート)
- [設定](#設定)
- [起動前チェック](#起動前チェック)
- [次回実行の変更](#次回実行の変更)
- [使用量に合わせた先送り・先取り](#使用量に合わせた先送り先取り)
- [実行のルール](#実行のルール)
- [名前付きロック](#名前付きロック)
- [Tern での表示と操作](#tern-での表示と操作)
- [操作コマンド](#操作コマンド)
- [launchd による常駐](#launchd-による常駐)
- [保存先と通知](#保存先と通知)
- [Tern での実行](#tern-での実行)
- [開発](#開発)

## 前提

- macOS の同じユーザー環境で Tern・omp・wt が利用できること。
- Tern が起動していること。`tern` が `PATH` にあるか、`/Applications/Tern.app` に入っていること。
- omp が通常の認証・設定で動作し、対象 remote の fetch が可能なこと。
- wt のパス設定とフックが構成済みであること。reveil は wt を環境変数 `REVEIL_RUN=1` を付けて実行します。人のための画面を開くフックなど、run の worktree に不要なフックは、この変数を見て省けます。
- 対象 repo の wt プロジェクトフックが承認済みであること。デーモンはターミナルなしで wt を実行し、`--yes` を渡さないため、未承認のフックがあると準備に失敗します。
- ビルドには Rust と macOS の開発ツールが必要です。開発用の Rust・hk・pkl は `mise.toml` で固定しています。

Tern 0.9.36、omp 19.2.1、wt 0.81.0 で動作を確認しています。Tern の `tern` コマンドは公開文書に載っていない機能で、Tern の更新で変わる可能性があります。

reveil は Tern を起動・停止・再起動しません。承認ダイアログへの自動回答や権限の緩和も行いません。

## ビルドとインストール

リポジトリ内で実行します。

```sh
mise trust
mise install
mise exec -- cargo build --locked --release
install -d "$HOME/.local/bin"
install -m 755 target/release/reveil "$HOME/.local/bin/reveil"
reveil --version
```

`~/.local/bin` を `PATH` に含めてください。ビルドやインストールだけではデーモンは起動しません。

macOS SDK 27 でリンクエラーが起きる環境では、インストール済みの SDK 26.5 を指定するとビルドできます。このパスが存在する環境でのみ使用してください。

```sh
SDKROOT=/Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk \
  mise exec -- cargo build --locked --release
```

## クイックスタート

### 1. 設定を作る

空のタスク一覧と既定値を作成し、エディタで編集します。既存ファイルは上書きしません。

```sh
reveil config init
reveil config edit
```

以下は chezmoi リポジトリでの読み取り確認用の例です。`repo` と `base_branch` は対象に合わせて変更してください。

```toml
[settings]
tern_session = "reveil"
max_concurrent = 2

[defaults]
repo = "~/.local/share/chezmoi"
base_remote = "origin"
base_branch = "main"
timezone = "Asia/Tokyo"
timeout = "2h"

[tasks.dotfiles-smoke]
description = "worktree 内の設定ファイルを読み取り確認する"
enabled = false
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T09:00:17"
timeout = "10m"
prompt = """
reveil が準備した worktree 内の mise.toml と hk.pkl を読み、
ツール管理の仕組みとチェック項目を短く要約してください。
リポジトリ内のファイルは変更しないでください。
チェックやスクリプトを実行しないでください。
インストール、chezmoi apply、コミット、push、PR 作成は禁止です。
秘密情報や認証情報を含むファイルにはアクセスしないでください。
確認できた場合は、reveil の指示に従って no_changes の結果レポートを保存してください。
確認できなかった場合は、成功扱いにせず理由を報告してください。
"""
```

### 2. デーモンを起動する

初回確認では、別のターミナルでデーモンをフォアグラウンド起動します。LaunchAgent で既に起動している場合は不要です。同じ state directory で多重起動はできません。CLI が暗黙にデーモンを起動することはありません。

```sh
reveil daemon run
```

常駐させる場合は [launchd による常駐](#launchd-による常駐) を参照してください。

### 3. 手動で実行する

```sh
reveil daemon status
reveil run dotfiles-smoke
reveil history dotfiles-smoke
```

`run` はタスクを投入し、実行 ID を返します。完了まで待機するコマンドではありません。結果は `reveil show RUN_ID` で確認します。

Tern では `reveil history dotfiles-smoke -i` で履歴を開き、行を選ぶと実行 ID を入力せずに結果を確認できます。タスクの設定や次回の予定も確認するには [ダッシュボード](#tern-での表示と操作) を使います。

`run` は `enabled=false` でも実行でき、定期実行の設定を変更しません。

### 4. 定期実行を有効にする

実行結果を確認してから、必要なタスクだけを有効にします。

```sh
reveil task enable dotfiles-smoke
reveil task disable dotfiles-smoke
```

`disable` は定期実行を無効にする操作で、既に動いている omp を停止しません。実行中の処理を止める場合は `reveil interrupt RUN_ID` を使用します。

## 設定

既定の設定ファイルは `~/.config/reveil/config.toml` です。同じディレクトリの `tasks/*.toml` もタスクファイルとして読み込み、`snippets/*.md` をプロンプトの[スニペット](#スニペット)として使います。リポジトリ内の設定ファイルは自動探索しません。

### 設定項目

`[settings]` はユーザー全体の設定です。

| キー             | 既定値     | 内容                                        |
| ---------------- | ---------- | ------------------------------------------- |
| `tern_session`   | `"reveil"` | 実行のタブを置く Tern の session            |
| `max_concurrent` | `2`        | reveil が起動する処理の同時実行上限。1 以上 |
| `resource_limits` | `{}`      | [リソースごとの同時実行上限](#スケジュールと同時実行)。各値は 1 以上 |

以下は `[defaults]` で共有でき、各タスクで上書きできます。

| キー                 | 既定値         | 内容                                                                     |
| -------------------- | -------------- | ------------------------------------------------------------------------ |
| `repo`               | 必須           | 絶対パスまたは `~/` で始まる repo パス                                   |
| `base_branch`        | 必須           | fetch して起点にするブランチ。`main` などの推測はしない                  |
| `base_remote`        | `"origin"`     | fetch 対象の remote                                                      |
| `timezone`           | `"Asia/Tokyo"` | RRULE と DTSTART に使用する IANA timezone                                |
| `timeout`            | `"2h"`         | 1 回の実行区間の制限時間。`"10m"` などの文字列または正の整数秒           |
| `model`              | 指定なし       | omp のモデル指定。省略時は通常の omp 設定を継承                          |
| `thinking`           | 指定なし       | `off` / `minimal` / `low` / `medium` / `high` / `xhigh` / `max` / `auto` |
| `advisor_model`      | 指定なし       | omp の advisor のモデル指定。省略時は通常の omp 設定を継承               |
| `preflight`          | 指定なし       | worktree を作る前に実行する[起動前チェック](#起動前チェック)の配列       |
| `worktree_preflight` | 指定なし       | worktree を作った後に実行する[起動前チェック](#起動前チェック)の配列     |
| `reschedule`         | `false`        | `true` なら、omp が[次回の実行時刻を指定](#次回実行の変更)できる         |
| `reschedule_min`     | `"15m"`        | omp が指定できる次回実行までの時間の下限                                 |
| `reschedule_max`     | `"7d"`         | omp が指定できる次回実行までの時間の上限                                 |
| `usage_defer`        | `true`         | `false` なら、[使用量](#使用量に合わせた先送り先取り)が少なくても先送りしない |
| `pull`               | `true`         | `false` なら、[使用量](#使用量に合わせた先送り先取り)が余っていても先取りしない |
| `resources`          | `[]`           | 実行中に 1 枠ずつ使うリソース名の配列 |
| `auto_clear_merged_pr` | `false`      | 対応待ちの理由が PR だけのタスクで、[マージ後にロックを解除](#マージ後の自動解除)する |

以下は `[tasks.<task-key>]` にのみ指定します。

| キー          | 既定値   | 内容                                              |
| ------------- | -------- | ------------------------------------------------- |
| `description` | 空文字列 | 一覧に表示する説明                                |
| `prompt`      | 必須     | 空でないインラインの指示文                        |
| `enabled`     | `false`  | 定期実行の有効・無効                              |
| `rrule`       | 必須     | `RRULE:` を付けない単一の RRULE 本体              |
| `dtstart`     | 必須     | timezone 内の固定日時。`YYYY-MM-DDTHH:MM:SS` 形式 |

タスクキーが識別子です。キーの変更は別タスクとして扱い、以前の履歴は残ります。`description` の変更では識別子は変わりません。

`prompt_file`、cron、任意の omp 引数、認証プロファイル切り替え、承認回避の設定には対応しません。プロンプトに認証情報を埋め込まないでください。

### タスクファイル

同系統のタスクは、設定ファイルと同じディレクトリの `tasks/` に置いた TOML ファイルにまとめられます。`tasks/` 直下の `.toml` ファイルをファイル名の順にすべて読み込みます。`.` で始まるファイルや、拡張子が `.toml` 以外のファイルは読みません。

```toml
# ~/.config/reveil/tasks/deps.toml
[defaults]
timeout = "3h"

[prompt]
header = """
このファイルのタスクに共通する前置き"""
footer = """
このファイルのタスクに共通する後書き"""

[tasks.deps-example]
description = "例"
prompt = """
タスク固有の指示"""
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T09:00:00"
```

- `[defaults]` には設定ファイルの `[defaults]` と同じキーを書けます。そのファイルのタスクにだけ適用され、設定ファイルの既定値より優先します。タスク個別の指定はさらに優先します。
- `[prompt]` の `header` と `footer` は、そのファイルの各タスクの `prompt` の前後に、空行を 1 つ挟んで付きます。omp に渡すプロンプトと `--json config show` は結合後の内容です。設定ファイルに書いたタスクには付きません。
- `[settings]` は設定ファイルにだけ書けます。
- タスクは設定ファイルの `[tasks.*]` にも書けます。タスクキーはすべてのファイルを通して一意です。重複すると設定エラーになり、新しい実行を停止します。
- `advisor_model` は、その実行の omp に渡す設定（`modelRoles.advisor`）になります。`"openai-codex/gpt-6.2-astra:medium"` のように、モデルの後に `:` で thinking を付けられます。再開した区間には、再開する時点の設定の値を使います。タスクを消した後に再開した場合は指定なし（通常の omp 設定を継承）になります。

### スニペット

複数のタスクファイルで使う文章は、設定ファイルと同じディレクトリの `snippets/` に `<名前>.md` として置き、`{{include <名前>}}` だけを書いた行で取り込めます。次の例では、`~/.config/reveil/snippets/review-rules.md` に次の内容を置きます。

```markdown
## レビューの規則
- PR 本文に、確認した内容と未確認の内容を分けて書く
```

```toml
# ~/.config/reveil/tasks/deps.toml
[tasks.deps-example]
prompt = """
依存を更新してください。

{{include review-rules}}"""
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T09:00:00"
```

- `prompt` と、タスクファイルの `[prompt]` の `header`・`footer` の中で使えます。行の前後の空白は無視し、行全体をスニペットの中身に置き換えます。スニペットの先頭と末尾の改行は除きます。
- 名前に使えるのは ASCII の英数字・`-`・`_` です。
- 次の場合は設定エラーになり、新しい実行を停止します。
  - スニペットのファイルがない
  - `{{include` を行の途中に書いた、または名前が不正
  - スニペットの中に `{{include` がある（入れ子は使えません）
  - スニペットの中身が空
- omp に渡すプロンプトと `--json config show` は展開後の内容です。`config show` はスニペットのファイルも表示します。
- デーモンはスニペットの追加・変更・削除も再読み込みします。どのタスクも取り込んでいないスニペットは、壊れたリンクでもエラーになりません。

### RRULE と時刻

- 例の `FREQ=DAILY` と `dtstart = "2026-01-01T09:00:17"` は、毎日 09:00:17 JST に対応します。秒を 00 に丸めません。
- `dtstart` は固定の基準日時です。デーモン起動時刻で置き換えません。`Z` や UTC オフセットを付けず、`timezone` 内の日時を指定します。
- 一度だけ起動する場合は `FREQ=DAILY;COUNT=1` と未来の `dtstart` を組み合わせます。過去の日時では追いかけ実行しません。
- RRULE の探索量には上限があります。上限に達した場合はエラーを返し、途中までの結果を完全なスケジュールとして扱いません。

### 検証と編集

```sh
reveil config check
reveil config show
reveil --json config show
reveil task list
reveil task show dotfiles-smoke
reveil config set settings max_concurrent 2
reveil task set dotfiles-smoke timeout 10m
reveil task add deps-example --file deps --prompt "..." --rrule "FREQ=DAILY" --dtstart "2026-01-01T09:00:00"
```

- `config show` は設定ファイル、各タスクファイル、各スニペットの内容を表示します。`--json config show` は既定値・header・footer・スニペットを反映した設定と、各タスクの定義元（`source`）を表示します。
- `task list` は次回の実行が近い順に並びます。次回の実行がないタスク（無効など）は後ろに並びます。
  - `NEXT RUN` は現地時間を UTC オフセット付きで表示します（例: `2026-10-14T22:30:00+09:00`）。タイムゾーンは環境変数 `TZ` に従い、未設定ならシステム設定（`/etc/localtime`）を使います。[次回実行を変更](#次回実行の変更)している場合は `(rescheduled: 理由)` が付きます。
  - テキスト表示の `FILE` は定義元のファイルです。Tern の一覧では省略します。定義元は `reveil task show TASK` で確認できます。
  - `REPO` は repo パスの末尾 2 要素です（ghq の配置なら `owner/repo`）。
- `task show TASK` は既定値を反映した設定、展開後のプロンプト、次回の予定、直近 10 件の実行履歴を表示します。履歴がまだなくても設定を確認できます。`--json task show TASK` ではそれぞれ `task`（プロンプトは `task.prompt`）、`next_run`、`history` に入ります。履歴の読み込みに失敗した場合は `history_error` に理由が入ります。
- CLI による編集はコメントを保持し、そのタスクを定義しているファイルを更新します。`task add` は `--file deps` のように指定すると `tasks/deps.toml` に追加し、ファイルがなければ作成します。省略時は設定ファイルに追加します。追加したタスクは無効状態です。
- 編集後は、すべてのファイルを合わせて検証してから書き込みます。
- `preflight`、`worktree_preflight`、`advisor_model`、`usage_defer`、`pull` と `[usage]` は CLI では編集できません。ファイルを直接編集してください。
- デーモンはタスクファイルとスニペットの追加・削除を含めて変更を再読み込みし、不正な設定では新しい実行を停止します。

chezmoi などで管理する場合は、管理元を編集して適用してください。配布先だけを CLI で編集すると、次の適用で変更が失われることがあります。

## 起動前チェック

omp を起動する前に、シェルコマンドで「実行できる状態か」「やることがあるか」を判定できます。

| キー                 | 実行する時点                                     | カレントディレクトリ | 1 コマンドの制限時間 | ログ                                  |
| -------------------- | ------------------------------------------------ | -------------------- | -------------------- | ------------------------------------- |
| `preflight`          | worktree を作る前                                | `repo`               | 60 秒                | `runs/RUN_ID/preflight.log`           |
| `worktree_preflight` | worktree を作り、wt のフックが終わった後、タブを作る前 | worktree       | 5 分                 | `runs/RUN_ID/worktree-preflight.log`  |

```toml
[defaults]
preflight = ["pnpm exec portless doctor | grep -q 'Proxy is responding on port 443'"]
```

- コマンドは `/bin/sh -c` で順に実行します。PATH などの環境はデーモンのものです。
- 定期実行と `reveil run` で実行します。`resume` と、人が実行のタブで直接続けた処理では実行しません。
- 同じ repo の `preflight` と、デーモンによる base の fetch は同時に実行しません。`preflight` の中で base を fetch しても、別の実行の fetch と競合しません。`worktree_preflight` にはこの排他がないため、その中で base を fetch しないでください。
- タスク側の指定は、タスクファイルや設定ファイルの既定値を置き換えます。空の配列 `[]` で無効にできます。
- `worktree_preflight` は、依存のインストール後の状態を調べる確認（`pnpm dedupe --check` や `pnpm audit` など）に使います。

### 終了コード

| 終了コード           | その回の扱い                                                                                   |
| -------------------- | ---------------------------------------------------------------------------------------------- |
| `0`                  | 次のコマンドへ進む。すべて 0 なら omp を起動する                                               |
| `10`                 | 「やることなし」。`no_changes` にし、残りのコマンドを実行せず、omp を起動しない。通知しない |
| それ以外・時間切れ   | `skipped` にし、omp を起動しない。失敗したコマンドと出力の末尾を summary に残し、通知する |

- どちらの場合も、出力の末尾を summary に残します。
- `skipped` は同じタスクをブロックしません。原因を直したら `reveil run TASK` で実行できます。次の定期実行も通常どおり行います。
- `worktree_preflight` が `skipped` または `no_changes` で止まった場合は、worktree を削除します。

### 状態のキー

確認したい状態を判定できても、「やることなし」とまでは言い切れない場合があります。たとえば新しい版はあるが、公開からの日数が足りず、早めに採用するかは omp に判断させたい場合です。このような場合、チェックは見た状態を表す文字列（キー）を、環境変数 `REVEIL_PREFLIGHT_KEY` が指すファイルに書けます。

```sh
printf '%s\n' "pino 10.4.0>10.4.1~" > "$REVEIL_PREFLIGHT_KEY"
```

- すべてのチェックが終わった後、reveil はキーを実行に記録し、同じタスクでキーを記録した直前の実行と比べます。直前の実行が `no_changes` で終わり、キーが同じなら、その回は omp を起動せずに `no_changes` にします。summary には、判断した実行の ID とその summary を残します。
- 直前の実行が `no_changes` 以外で終わった場合や、キーが変わった場合は、通常どおり omp を起動します。日時で判断が変わる場合は、その変化もキーに含めてください（例: 公開から日数が経った版の印）。
- `reveil run` による手動実行と、[次回実行の変更](#次回実行の変更)で始まった実行は、キーが同じでも omp を起動します。[使用量に合わせて先取りした](#使用量に合わせた先送り先取り)実行は、通常の予定の実行と同じにキーと比べます。
- キーを書くのは終了コード 0 のときだけ意味があります。`worktree_preflight` がある場合は、worktree を作る前ではなく、その後で比べます。最後に書かれた内容がキーです。空のファイルや 64 KiB を超える内容はキーとして扱いません。

## 次回実行の変更

タスクの次回の実行を 1 回だけ別の時刻に置き換えられます。reveil はその時刻まで通常の予定を飛ばし、タスクを 1 回起動してから、通常の予定に戻ります。飛ばした予定は追いかけ実行しません。

### omp が指定する

`reschedule = true` のタスクでは、omp が結果レポートで次回の実行時刻を指定できます。指定方法は reveil がプロンプトへ追加します。いつ指定するかは、タスクのプロンプトに書いてください。

```toml
[tasks.deps-example]
reschedule = true
reschedule_min = "1h"
reschedule_max = "3d"
```

```json
{
  "outcome": "no_changes",
  "summary": "...",
  "artifacts": [],
  "next_run": {"after": "6h", "reason": "公開から日数が足りない版がある"}
}
```

- `after` は `30m`、`6h`、`2d` などの時間で、reveil がレポートを読んだ時点から数えます。`reschedule_min` と `reschedule_max` の範囲に収めます。
- 有効なのは、実行が `success` または `no_changes` で終わった場合だけです。
- 書式が不正な指定や、`reschedule` を有効にしていないタスクの指定は無視します。実行の結果は変えず、無視した理由を実行のイベント（`reveil show RUN_ID`）に残します。
- 指定した実行が、後から人の対応待ちや `failed` などに変わった場合は、変更を取り消します。

### 人が指定する

```sh
reveil task reschedule TASK --after 2d --reason "リリース待ち"
reveil task reschedule TASK --at 2026-11-03T09:00:00+09:00
reveil task reschedule TASK --clear
```

- 有効なタスクなら、`reschedule = true` でなくても使えます。`reschedule_min` と `reschedule_max` の制限も受けません。時刻は未来である必要があります。
- 起動中のデーモンが必要です。
- `--clear` は変更を取り消し、通常の予定に戻します。

### 変更の確認と取り消し

- 変更中のタスクは、`reveil task list` の `NEXT RUN` に `(rescheduled: 理由)` と表示します。`--json task list` の `next_run_override` と、`--json status` の `overrides` でも確認できます。
- 変更で始まった実行は、`reveil --json show RUN_ID` の `rescheduled` が `true` になります。
- タスクのスケジュール（`timezone`・`dtstart`・`rrule`）を変えた場合、タスクを無効にした場合、タスクを削除した場合は、変更を取り消します。omp が指定した変更は、`reschedule` を無効にした場合と、`reschedule_max` を超える場合も取り消します。
- デーモン停止中に変更後の時刻を過ぎた場合は、`missed` として記録し、追いかけ実行しません。

## 使用量に合わせた先送り・先取り

設定ファイルに `[usage]` を書くと、デーモンが provider の使用量の上限（omp の `omp usage --json`）を定期的に読み、予定の実行を動かします。`[usage]` は設定ファイルにだけ書けます。書かなければ、予定どおりに実行します。

```toml
[usage]
command = ["omp", "usage", "--json"]  # 既定値
refresh = "5m"                        # 既定値。読み直す間隔。1 分以上
defer_margin = "5m"                   # 既定値。リセットから先送りした実行までの間
pull_lookahead = "5h"                 # 既定値。先取りの対象にする、次の予定までの時間
advisor_provider = "openai-codex"     # advisor_model のないタスクの advisor の provider

[usage.windows."anthropic/5h"]
defer_below = 15          # 残りがこの % 未満なら先送り
pull_within = "2h"        # リセットまでこの時間以内で、
pull_min_remaining = 30   # 残りがこの % 以上なら先取り
pull_floor = 50           # 残りがこの % 未満のあいだは、どの枠でも先取りしない

[usage.windows."anthropic/7d"]
defer_below = 10
pull_within = "24h"
pull_min_remaining = 30
```

- `usage.windows` のキーは `<provider>/<枠>` です。provider は使用量のレポートの `provider`、枠は各上限の `scope.windowId`（`5h`・`7d`・`spend-cap` など）です。設定にない枠は判断に使いません。
- 特定のモデルだけの上限（ID の `:` 区切りが 3 つ以上あるもの、例: `anthropic:7d:<モデル>`）と、リセットの時刻がない上限は使いません。
- タスクの provider は、`model` と `advisor_model` の `/` の前の部分です（`anthropic/claude-opus-5-5` なら `anthropic`）。`advisor_model` がないタスクの advisor は `advisor_provider` とみなします。
- 同じ provider にアカウントが複数ある場合（omp が使えるアカウントに切り替える場合）は、どれか 1 つのアカウントで、すべての枠が `defer_below` 以上なら使えるとみなします。
- 使用量を読めない場合や、読んだ結果が `refresh` の 3 倍より古い場合は、先送りも先取りもしません。読めなかった理由は `reveil --json status` の `usage.error` に出ます。

### 先送り

予定の実行を始めるときに、タスクの `model` の provider で、どのアカウントにも残りが `defer_below` 未満の枠があれば、その実行を `skipped` にします。そして、どれかのアカウントの枠がすべてリセットされる最も早い時刻の `defer_margin` 後に、タスクを 1 回起動するよう[次回実行を変更](#次回実行の変更)します。それまでの通常の予定は飛ばします。

- advisor の provider の枠では先送りしません。
- `reveil run` による手動実行は先送りしません。
- `usage_defer = false` のタスクは先送りしません。`[defaults]` にも書け、CLI では編集できません。
- 変更の理由は `usage: <枠> <残り>% left < <閾値>%` です。`reveil task list` の `(rescheduled: …)` で確認でき、`reveil task reschedule TASK --clear` で取り消せます。

### 先取り

リセットまで `pull_within` 以内で、残りが `pull_min_remaining` 以上の枠があれば、その枠の provider を `model` か advisor で使うタスクのうち、次の予定が `pull_lookahead` 以内のものを、予定より前に 1 回起動します。リセットまでに使い切れない分を使うためです。

- 対象は有効なタスクのうち、`model` と advisor の provider のどちらにも、先取りできるアカウントがあるものです。先取りできるアカウントとは、どの枠も `defer_below` を下回らず、`pull_floor` を設定した枠がレポートにあり、その残りが `pull_floor` 以上のアカウントです。余っている枠も、このアカウントの枠だけを数えます。レポートにない provider は、`pull_floor` を設定していなければ判断に使わず、設定していれば先取りしません。
- `pull = false` のタスクは先取りしません。`[defaults]` にも書け、CLI では編集できません。
- 次の予定が近い順に、空いている実行枠（`max_concurrent` から実行中と待機中を引いた数）まで起動します。
- 必要なリソースに空きがないタスクは先取りしません。
- `pull_floor` は先送りには使いません。たとえば `anthropic/5h` に `pull_floor = 50` を書くと、7 日枠が余っていても、5 時間枠の残りが 50% を切っているあいだは先取りしません。
- 同じ枠の同じリセットまでに先取りするのは、1 タスクにつき 1 回です。
- 先取りした実行も起動前チェックとキーの比較を行います。やることがなければ omp を起動しません。
- 先取りした実行が omp を起動した場合（実行のイベントに `prompt submission intent committed` があります）は、その後に来る最初の通常の予定を `skipped` にします。同じ作業を 2 回しないためです。先取りした実行を作ってから `pull_lookahead` 以内に来る予定だけが対象です。`skipped` の summary に先取りした実行の ID を、イベントに `occurrence covered by an early run` を残します。
- 先取りした実行が omp を起動しなかった場合（起動前チェックやキーの比較で止まった場合など）は、通常の予定をそのまま実行します。
- 先取りした実行の準備中（omp を起動する前）に通常の予定が来た場合は、[同じタスクの実行中](#スケジュールと同時実行)として `skipped` になります。
- [次回実行の変更](#次回実行の変更)で始まる実行は、先取りした実行が omp を起動していても、それを理由に `skipped` にはしません。
- 通常の予定の時刻は変えません。先取りした実行が結果レポートで `next_run` を指定しても、適用しません（無視した理由はイベントに残します）。
  - そのため、`reschedule = true` のタスクで先取りした実行が omp を起動すると、その回は omp が指定した次回実行も、次の通常の予定も実行されません。次回実行を指定させるタスクは `pull = false` にしてください。
- 先取りした実行が始まる前に、`model` の provider が先送りの条件に当たった場合は、その実行を `skipped` にします（次回実行は変更しません）。
- 先取りした実行は、`reveil show RUN_ID` のイベントに `run pulled forward for usage: …` と、使った枠・残り・リセットの時刻を残します。

## 実行のルール

### 作業場所

実行は、`tern_session` の session に、実行ごとのタブを作って動かします。session がなければ作ります。

実行を始めると、デーモンが指定 remote・branch を厳密に fetch し、実行ごとに一意なブランチで `wt switch --create` を実行して worktree を作ります。

- 同じ repo の fetch は、準備時と片付け時を含めて 1 つずつ順に実行します。
- fetch が失敗した場合は、10 秒後に 1 回だけやり直します。それでも失敗した場合は、古いローカル参照で作業を続けず `failed` にします。
- wt の承認が必要なフックがある場合も `failed` になります。`wt config approvals add` で承認してから、`reveil run TASK` を実行するか、次の定期実行を待ってください。
- 準備のコマンドと出力は `runs/RUN_ID/setup.log` に残ります。

新しい実行では omp の自動再開を無効にし、新規会話用のタブを作ります。タブと omp の作業ディレクトリは作成した worktree です。AGENTS.md やスキルなどのプロジェクトのコンテキストも、fetch した最新のコードから読み込みます。

起点は fetch した remote のブランチです。親 repo の未コミット変更や未 push コミットを起点にはしません。

### 作業ブランチ

作業ブランチ名は `omp/<Unix 秒>-<slug>` です。Unix 秒は worktree を作る時刻です。slug はタスクキーの英数字・`-`・`_` 以外を `-` に置き換え、先頭 40 文字にしたものです。

`a.b` と `a-b` のように、別のタスクから同じ名前ができることがあります。名前が reveil の履歴・ローカル・remote のいずれかに既にある場合は、末尾に `-2`、`-3` と番号を付けます。omp には、このブランチだけにコミットし、PR の head にするよう指示します。

### スケジュールと同時実行

全体の上限に加えて、同じリソースを使うタスクの同時実行数も制限できます。次の例では、全体で 4 件、テストはそのうち 2 件までです。計測はテストの枠と計測の枠を 1 つずつ使うため、同時に 1 件しか実行しません。

```toml
# config.toml
[settings]
max_concurrent = 4

[settings.resource_limits]
tests = 2
measurement = 1
```

```toml
# tasks/tests.toml
[defaults]
resources = ["tests"]

[tasks.benchmark]
resources = ["tests", "measurement"]
prompt = "処理時間を計測してください。"
rrule = "FREQ=DAILY"
dtstart = "2026-01-01T02:00:00"
```

`resources` は配列ごと上書きします。継承を外すには `[]` を指定します。未定義の名前や配列内の重複は設定エラーです。実行の一部分だけを排他制御する場合は、別の仕組みである[名前付きロック](#名前付きロック)を使います。

- キューからは、全体と必要なリソースの両方に空きがあるタスクを予定時刻順に起動します。特定のリソースを待つ間も、ほかのタスクは先に進めます。CLI の `run` と `resume` も上限を守ります。
- 同じタスクが実行中または人の対応待ちの場合、次の予定は `skipped` になり、後でまとめて実行しません。
- 人の対応待ちは全体とリソースの実行枠を解放しますが、同じタスクのロックは保持します。
- 人が実行のタブで直接続けた処理も実行数に含めます。手動操作で上限を超えた場合、新しい自動実行を抑止します。
- デーモン停止中に過ぎた予定は `missed` として記録し、追いかけ実行しません。再起動時は、未開始のキューを取り消します。
- 起動時は既存の実行を照合してから新しい作業を開始します。状態が不明な処理へのプロンプト再送や、自動の再実行は行いません。

### タイムアウト

制限時間には worktree の準備（fetch と wt のフック）、CI やツールの待ち時間を含み、人の対応待ちは含めません。準備中のタイムアウトや中断では wt を停止します。omp の起動後のタイムアウトでは omp に割り込み、会話と worktree を保持します。

デーモンを再起動しても既存の期限は延長されません。同じ会話を手動再開すると、新しい実行区間として制限時間を設定し直します。タスク設定が残っている場合は、その時点の `timeout` を使います。

`reveil show` の `first_started_at` は最初の実行区間の開始時刻、`started_at` は現在の区間の開始時刻です。`status` と `history` の `STARTED` は現在の区間を表します。

### 結果

omp が `idle` になっただけでは成功としません。omp が worktree の外に保存する `result.json` と、omp の会話の状態を照合します。レポートの書式と保存先は reveil がプロンプトへ追加するため、タスクごとにパスを埋め込む必要はありません。

レポートの outcome は `success`、`no_changes`、`needs_attention`、`failed` です。欠落・不正なレポートは `unknown` とし、成功扱いにはしません。

| 実行状態                                           | 扱い                                                                       |
| -------------------------------------------------- | -------------------------------------------------------------------------- |
| `success` / `no_changes`                           | 結果と会話参照を保存後、実行タブを閉じて worktree を削除する               |
| `attention`                                        | 承認や確認など、人の対応を待つ。タブを保持する                             |
| `failed` / `timed_out` / `interrupted` / `unknown` | 今後の同じタスクをブロックし、明示的な復旧を待つ（例外は[起動の失敗](#起動の失敗)） |
| `missed`                                           | 起動すべき時刻に実行できず、追いかけ実行しなかった予定                     |
| `skipped`                                          | 同じタスクの実行・ロックと重複した予定、起動前チェックに失敗した予定、自動実行の停止中に来た予定、[先取りした実行](#先取り)が omp を起動済みの予定 |
| `cancelled`                                        | 開始前に取り消されたキュー項目                                             |

起動前チェックが決めた `no_changes`（終了コード `10`、またはキーが同じ）では、タブを作りません。`worktree_preflight` で止まった場合だけ worktree を作り、その後で削除します。

### マージ後の自動解除

人が PR をマージすれば次の実行に進めるタスクにだけ `auto_clear_merged_pr = true` を指定します。デーモンから認証済みの GitHub CLI（`gh`）を使えるようにし、`needs_attention` の `artifacts` には `https://github.com/OWNER/REPO/pull/番号` を 1 件だけ記録してください。

デーモンは起動時と 5 分ごとに照合します。報告後に同じリポジトリの実行ブランチから `base_branch` へマージされ、PR の URL が一致し、同じ会話が待機したままであれば、`reveil clear` と同様にタスクのロックだけを解除します。履歴は `attention` のまま残り、タブと worktree も残ります。

未マージのまま閉じた PR、フォークからの PR、成果物が複数ある実行、照合中に再開した実行は解除しません。GitHub や Tern に確認できない場合も、ロックを保持します。

### 片付け

`success` / `no_changes` では、タブを閉じた後に `wt remove` で worktree を削除します。`-f` や `-D` は付けません。

- 削除の前に、設定にあるタスクの `base_remote` / `base_branch` を fetch し直します。実行中にマージされたブランチを、wt が最新の参照と比べて判定できるようにするためです。fetch に失敗しても削除は続け、その旨を `cleanup` とログに残します。
- 未コミットの変更がある場合は削除に失敗し、worktree が残ります。マージ済みと判定できないブランチも wt の判断で残ります。
- 結果は `reveil show` の `cleanup` に記録します。削除の失敗は通知しますが、同じタスクはブロックしません。

それ以外の状態では、調査のため worktree とブランチを残します。履歴・結果・omp のネイティブ会話は自動削除しません。

### 起動の失敗

- タブも worktree も作る前に失敗した実行（fetch の失敗、wt の準備の失敗など）は `failed` になりますが、同じタスクはブロックしません。調べたり片付けたりするものがないためです。
- プロンプトの送信に失敗し、omp が `idle` のままで、ネイティブ会話にメッセージが 1 件もない場合は、プロンプトが omp に届かなかったと判断します。この場合はタブを閉じて入力欄に残った指示を破棄し、worktree を削除して `failed` にします。同じタスクはブロックしません。会話ファイルを読めない場合や、メッセージが記録されている場合は、作業が始まった可能性があるため `unknown` にして残します。
- 起動の失敗が 3 回続くと、自動実行を止めます。失敗の多くは Tern・omp・ネットワークなど共通の原因によるもので、続けても同じように失敗するためです。止めた時点で未開始のキューを取り消し、1 回通知します。止めている間に来た予定は `skipped` として記録し、`reveil run` も受け付けません。omp がプロンプトを受け付けると、失敗の回数は 0 に戻ります。
- 止めた理由は `reveil daemon status` の `dispatch_suspended` に表示します。原因を直してから `reveil daemon resume` で再開してください。再開すると失敗の回数も 0 に戻ります。止めている間の予定は追いかけ実行しません。止めた状態はデーモンのメモリにだけあるため、デーモンを再起動しても解除されます。

## 名前付きロック

実行中の omp が共有の資源（専用ブラウザやポートなど）を使う間、`reveil lock` で名前付きのロックを持てます。同じ名前のロックを持てる実行は 1 つだけです。名前は事前の宣言なしに使えます（英数字と `._-`）。

```sh
reveil lock acquire ui-verify --run RUN_ID --wait 30m
reveil lock release ui-verify --run RUN_ID
reveil lock list
```

- `acquire` は実行中（`starting` / `working`）の実行だけが使えます。同じ実行がもう一度取得しても成功します。`--wait` の間は 5 秒ごとに取り直し、取得できれば終了コード 0、待ち切れなければ 3 で終わります。待っている実行が複数ある場合、取得の順番は保証しません。
- 実行が実行枠を手放すと（終了、人の対応待ち、中断、タイムアウト、`unknown`）、reveil がその実行のロックを解放します。デーモンの再起動時も、実行中でない実行のロックを解放します。
- 保持者以外は `release` できません。人が強制的に外す場合は `reveil lock release NAME --force` を使います。

## Tern での表示と操作

### 一度だけ表示する

Tern では次のコマンドが表やカードを表示し、すぐにシェルに戻ります。結果はスクロールバックに残ります。

| コマンド                | 表示内容                                                         |
| ----------------------- | ---------------------------------------------------------------- |
| `reveil task list`      | タスク数、有効・無効の件数、次回の実行時刻、タスク一覧           |
| `reveil task show TASK` | タスクの設定、次回の予定と変更理由、プロンプト、最近の実行履歴   |
| `reveil status`         | 実行枠の使用状況、キュー、追跡中の実行、設定エラーや自動実行の停止理由 |
| `reveil history [TASK]` | 実行ごとの状態、開始時刻、所要時間、実行 ID、ブランチなど         |
| `reveil show RUN_ID`    | 1 回の実行の結果、worktree、詳細情報、時系列で展開できるイベント |

`task list` の列は左から Task、Status、Next run、Description、Repo、Timeout です。幅が足りないときは Timeout、Repo、Next run、Status、Description の順に隠れ、タスク名は残ります。`status` と `history` の表も幅に合わせて列を減らします。再開した実行の Started と Duration は、再開後の区間の開始時刻と経過時間です。

通常の端末やパイプへの出力はテキストです。Tern でも `TERN_TSP=0 reveil task list` のように指定するとテキストで表示できます。スクリプトからは `reveil --json task list` のように `--json` を指定してください。

### ダッシュボードを開く

```sh
reveil ui
reveil task list -i
reveil history dotfiles-smoke --limit 50 -i
```

`reveil ui` と `reveil task list -i` は Tasks から、`reveil history -i` は History から開きます。`-i` は `--interactive` の短縮形です。対話表示には Tern が必要です。`task list` と `history` では `--json` が `-i` より優先されます。`reveil ui` は `--json` に対応しません。

画面は 5 秒ごとに更新されます。すぐに更新するには **Refresh** を押します。画面下のタブをクリックするか、`Tab` / `Shift+Tab` で切り替えます。

- **Tasks**：`/` または検索欄のクリックで、タスク名・説明・repo を入力しながら絞り込めます。状態と repo のフィルターも併用できます。列見出しをクリックすると並べ替え、もう一度クリックすると昇順と降順が切り替わります。`Ctrl+U` で検索欄を空にし、`Enter` または `Esc` で検索欄から一覧に戻ります。
- **Runs**：実行枠とスケジューラの状態を確認し、追跡中の実行から詳細を開けます。
- **History**：新しい順に履歴を表示します。`history -i` で指定したタスクと `--limit` が反映されます。
- **Locks**：保持中の名前付きロック、保持者の実行 ID、取得時刻を確認できます。

Tasks、Runs、History では、行をクリックするか、`↑` / `↓` で選んで `Enter` を押すと詳細を開きます。タスクの詳細からも最近の実行を選べます。`Esc` で前の画面に戻り、一覧で `Esc` を押すか **Quit** を選ぶと終了します。検索中や確認中でなければ `q` でも終了できます。

### 詳細画面から操作する

操作を選ぶと確認画面が開きます。**Confirm** で実行し、**Cancel** または `Esc` で取り消します。確認中は自動更新が止まります。

- タスクの詳細では **Run now**（`r`）で手動実行、**Enable** / **Disable**（`e`）で定期実行を切り替えます。無効なタスクも手動実行できます。
- 有効なタスクでは、次回だけ確認時点から 30 分後・1 時間後・1 日後に変更できます。**Regular schedule** で変更を取り消します。[次回実行の変更](#次回実行の変更)も参照してください。
- 実行の詳細では、状態に応じて **Cancel run**（開始前の取り消し）、**Interrupt**（中断）、**Resume**（再開）、**Clear**（タスクのブロック解除）が表示されます。取り消しを確認する間に実行が始まった場合は、中断せずに操作を拒否します。

デーモンが停止中でも、設定や保存済みの履歴は確認できます。タスクの有効・無効の変更は設定ファイルに保存され、次の起動時に反映されます。手動実行、次回実行の変更、実行中の処理の操作にはデーモンが必要です。

## 操作コマンド

`TASK` は設定内のタスクキー、`RUN_ID` は個々の実行 ID に置き換えてください。`ui` 以外は `--json` に対応します。

| コマンド                            | 用途                                                            |
| ----------------------------------- | --------------------------------------------------------------- |
| `reveil ui`                         | [Tern のダッシュボード](#ダッシュボードを開く)を開く            |
| `reveil status`                     | 設定エラー、実行枠、使用量、追跡中の処理とそのブランチを確認    |
| `reveil history [TASK] [-i]`        | 新しい順に履歴を確認。`--limit` の既定は 20 件。`-i` で対話表示 |
| `reveil show RUN_ID`                | 実行詳細・結果・状態遷移を確認                                  |
| `reveil run TASK`                   | タスクを今すぐ 1 回実行。無効なタスクも実行できる               |
| `reveil interrupt RUN_ID`           | 処理を中断する。未開始ならキューを取り消す                      |
| `reveil resume RUN_ID`              | 保存された同じ omp 会話を、同じ worktree で新しい制限時間で再開 |
| `reveil clear RUN_ID`               | 同じタスクの今後の実行を許可するため、ロックを解除              |
| `reveil task list [-i]`             | タスクと次回の実行を確認。`-i` で検索・絞り込み・並べ替え       |
| `reveil task show TASK`             | タスクの設定、プロンプト、次回の予定、直近 10 件の履歴を確認    |
| `reveil task enable\|disable TASK`  | 定期実行を有効・無効にする                                      |
| `reveil task reschedule TASK`       | 次回の実行を 1 回だけ置き換える、または取り消す                 |
| `reveil task remove TASK`           | 設定からタスクを削除。過去の履歴は保持                          |
| `reveil daemon status`              | デーモンの稼働とスケジューラの状態を確認                        |
| `reveil daemon stop`                | スケジューラを正常終了。実行中の omp は中断しない               |
| `reveil daemon resume`              | 起動の連続失敗で止まった自動実行を再開                          |
| `reveil lock list`                  | 名前付きロックと保持している実行を確認                          |
| `reveil lock release NAME --force`  | 残ったロックを人が強制的に解放する                              |

承認や質問の画面で停止している場合は、その実行の Tern のタブで内容を確認して対応してください。`resume` は承認画面への回答を代行しません。会話参照がない場合や、ネイティブ会話ファイルが削除されている場合は再開できません。worktree が削除されている場合は作り直さず、実行を `failed` にします。

`clear` は再実行でも削除でもありません。実行中・停止処理中のロックは解除できません。中断後は停止を確認してから解除し、必要な場合だけ新しい `run` を投入してください。

## launchd による常駐

`reveil service install` が plist の作成・更新、launchd への登録、デーモンの起動、IPC の応答確認まで行います。plist を手で配置したり、`launchctl` で登録したりする必要はありません。

常駐させるバイナリを先にインストールし、そのバイナリから実行してください。ビルドディレクトリのバイナリを使うと、そのパスが登録されます。

```sh
"$HOME/.local/bin/reveil" service install
reveil service status
reveil daemon status
```

| コマンド                   | 用途                                                                                         |
| -------------------------- | -------------------------------------------------------------------------------------------- |
| `reveil service install`   | 登録を作成・更新して起動する。登録内容が変わらず正常稼働中なら再起動しない                   |
| `reveil service status`    | plist の有無、launchd への登録、管理対象デーモンの稼働状態、PID、ログパスを読み取り専用で確認 |
| `reveil service restart`   | 登録内容を更新し、管理対象のスケジューラを明示的に再起動して応答を確認                       |
| `reveil service uninstall` | 管理対象のスケジューラを停止し、launchd の登録と所有する plist だけを削除                    |

`service status` では未登録を通常の状態として表示しますが、権限や launchd、IPC のエラーを未登録扱いにはしません。スケジューラの実行枠や追跡中の処理は `reveil status` で確認します。

### 登録内容

- 管理するのはログイン中のユーザーの LaunchAgent だけです。`sudo` は使わず、通常のユーザーで実行してください。システムサービスや他の OS への登録は行いません。
- ラベルは `com.github.smasato.reveil`、plist は `~/Library/LaunchAgents/com.github.smasato.reveil.plist` です。
- 実行ファイル・設定ファイル・state directory の絶対パスと、登録時の `PATH` を保存します。認証情報やシェルの環境全体はコピーしません。
- `--config` / `--state-dir` や環境変数で選んだ設定・状態の保存先は、以後の service 操作でも同じように指定してください。
- 標準出力と標準エラーは state directory 内の `daemon.log` に保存します。既定のパスは `~/.local/state/reveil/daemon.log` です。登録時にログの保存先も準備します。

```sh
tail -f "$HOME/.local/state/reveil/daemon.log"
```

### 起動と再起動

ログイン時に起動し、異常終了時だけ再起動します。`KeepAlive.SuccessfulExit=false` と `ThrottleInterval=10` を使い、`reveil daemon stop` による正常終了の直後は再起動しません。停止した登録済みサービスは `service install` または `service restart` で再び起動できます。登録と更新をアプリ側が管理する設計と、このクラッシュ再起動の方針は [pitchfork の BootManager](https://github.com/jdx/pitchfork/blob/main/src/boot_manager.rs) を参考にしています。

デーモンの停止・再起動・登録解除は、実行中の omp を中断しません。`service uninstall` も設定、SQLite の履歴、結果、omp のネイティブ会話、worktree を削除しません。停止中はタイムアウトによる割り込みも行えないため、作業そのものを止める場合は先に `reveil interrupt RUN_ID` を実行してください。

### バイナリの更新

同じパスのバイナリを更新した後は `service restart` を使います。`service install` は登録内容が変わらず正常稼働中なら再起動しません。

リポジトリ内で開発中の版に常駐版を入れ替える場合は、`mise run deploy` で release ビルド、`~/.local/bin/reveil` へのインストール、`service restart` をまとめて実行できます。初回の `service install` は行わないため、未登録の場合は先に登録してください。`--config` / `--state-dir` を既定以外にしている場合は、`REVEIL_CONFIG` / `REVEIL_STATE_DIR` を同じ値にして実行します。

### 競合

ユーザーごとに登録するサービスは一つです。

- 同じラベルや plist が reveil 以外のプログラム・異なる設定・state directory を指す場合、上書きや停止はしません。切り替える場合は、元の設定・state directory を指定して `service uninstall` した後、新しい保存先で `service install` してください。
- plist が symlink や通常ファイル以外の場合は拒否します。
- 既存の reveil 用 plist が `daemon run` と同じ設定・state directory を指していれば、`service install` が引き継ぎます。異常終了時だけ再起動する `KeepAlive` と、既存の正の `ThrottleInterval` は保持します。異なる再起動方針は黙って上書きせず、登録・更新時にエラーを返します。
- ファイル名だけで reveil の所有物とは判断しません。競合時はエラーに示された元の登録を確認してください。登録された実行ファイルがなくなっていても、所有権を確認できる登録の `service status` と `service uninstall` は利用できます。
- plist を dotfiles などで別に管理しないでください。適用のたびに plist が上書き・削除されます。設定 TOML の管理は構いません。
- 同じ socket でフォアグラウンドのデーモンが動いている場合、service 操作が勝手に停止して置き換えることはありません。常駐へ切り替える場合は、元のターミナルで終了するか `reveil daemon stop` で正常終了してから登録してください。

## 保存先と通知

| 保存先                                | 内容                                                                                   |
| ------------------------------------- | -------------------------------------------------------------------------------------- |
| `~/.config/reveil/config.toml`        | 設定とインラインプロンプト                                                             |
| `~/.config/reveil/tasks/*.toml`       | タスクファイル（任意）                                                                 |
| `~/.local/state/reveil/state.sqlite3` | 実行状態、履歴、会話参照、次回実行の変更                                               |
| `~/.local/state/reveil/daemon.sock`   | CLI とデーモン間の Unix socket                                                         |
| `~/.local/state/reveil/daemon.log`    | LaunchAgent の標準出力・標準エラー                                                     |
| `~/.local/state/reveil/runs/RUN_ID/`  | 実行指示のスナップショット、起動前チェック・準備・片付けのログ、結果、再開区間の結果   |

設定は `XDG_CONFIG_HOME`、状態は `XDG_STATE_HOME` に従います。`--config` / `REVEIL_CONFIG` と `--state-dir` / `REVEIL_STATE_DIR` で個別に変更できます。CLI とデーモンで同じ設定と state directory を使用してください。

omp の会話は元の保存先を参照し、トランスクリプトや認証ファイルを複製しません。

### 通知

通知は macOS の通知（`osascript`）で表示します。Tern には外から呼べる通知の仕組みがないためです。成功した実行は通知しません。次の場合に、タスク名と summary の先頭を通知します。

- スケジューラ側の失敗やタイムアウト
- `needs_attention`・`failed`・`unknown` で終わった実行
- 承認や質問で人の対応を待ち始めた実行
- omp が終了した実行と、タブや会話を見失った実行（どちらも `interrupted`）
- 起動前チェックで `skipped` になった予定
- 自動実行の停止
- Tern に接続できず、実行が待ち始めたとき
- worktree の削除の失敗

通知は 1 回送るだけで、送り直しません。`osascript` の通知は「スクリプトエディタ」の名義で出ます。その通知を許可していない場合や、集中モードの間は表示されません。

## Tern での実行

この版は状態を保存する schema を v8 にします。この版のデーモンが一度開いたデータベースは、前の版では開けません。前の版に戻す可能性があるあいだは、この版を入れる前に `state.sqlite3` を控えてください。以前の版が Herdr で動かした実行の履歴（状態、summary、イベント）は残ります。Herdr のタブを追跡中の実行が残っているデータベースは、v8 に移行しません。前の版で、その実行を終わらせるか `clear` してタブを閉じてから、入れ直してください。

動きは次のとおりです。

- 実行ごとに、`tern_session` の session にタブを 1 つ作ります。session がなければ作ります。タブ名は `reveil <タスク名>` です。
- omp は、ログインシェル（`$SHELL -lic`）を通して起動します。手で開いたターミナルと同じ環境になります。
- omp は、起動ガード `reveil launch <DIR> -- <COMMAND>...` を通して起動します。ガードは、reveil が `DIR` に許可を書いたコマンドラインを 1 回だけ実行します。同じコマンドラインの 2 回目の実行と、引数が足されたコマンドラインは、終了コード 75 で拒否し、`DIR/refusals.jsonl` に記録します。人が直接実行するコマンドではなく、`reveil --help` には表示しません。
- 会話の状態は、reveil の omp 拡張（`src/launch/extension.ts`）が `DIR/state.json` に書きます。内容は、会話のファイル、実行中かどうか、承認待ちのツール呼び出し、最後のループの終わり方です。reveil は端末の画面ではなく、このファイルで状態を判断します。拡張が読み込まれず状態が出ない場合、指示は送らず、実行は失敗になります。
- 指示は、貼り付けを 1 回送り、続けて Enter を送ります。omp が動き出したことを状態で確かめます。動き出さない間は、3 秒おきに Enter だけを送り直します（最長 30 秒）。Tern の窓の中では、omp の入力欄は起動してしばらく Enter を受け付けず、その間の Enter は捨てられるためです。入力欄が空のときの Enter は何も送らないので、指示が 2 回送られることはありません。30 秒たっても動き出さなければ、実行は `unknown` になり、指示は入力欄に残ります。
- 拡張は、会話を置き換える `/new`・`/resume`・`/branch` を取り消します。`/tree` は同じ会話ファイルの中の移動なので取り消しません。subagent の会話は状態に含めません。
- 実行の会話は `~/.local/state/reveil/runs/RUN_ID/sessions/` に保存します。ここに会話が 2 つあるか、拡張が別の会話への切り替えを記録した場合、reveil はその実行に入力を送らず、タブも閉じません。実行は `interrupted` になり、通知します。
- 中断は `Esc` を 1 回送ります。承認待ちの画面では、`Esc` は拒否として扱われます。
- 成功した実行のタブは閉じ、worktree を削除します。`/fork` でガードが拒否した pane も一緒に閉じます。タブに人が足した pane があるときは、何も閉じず、worktree も残します（`cleanup` に `skipped` と記録します）。実行の pane だけが先に閉じられていた場合も、残りを確かめられないので worktree を残します。

Tern のデーモンが止まると、中で動いていた omp も終了します。Tern は起動し直したあと、各 pane のコマンドラインに `--restore` を足して実行し直します。ガードはこれを拒否するので、reveil が決めていない再開は起きません。このとき実行は `interrupted` になり、通知します。続きは `reveil resume <RUN>` で再開してください。reveil は、止まったタブを閉じ、新しいタブで同じ会話を `--resume` 付きで開き、続きの指示を送ります。

omp の `/fork` は、別の pane で元のコマンドラインに `--fork` を足して実行します。ガードはこれも拒否するので、会話の複製はできません。元の実行はそのまま続きます。

Tern に接続できないあいだ、reveil は追跡中の実行の状態を変えず、新しい実行も始めません。予定の時刻が来た実行と `reveil run` の実行は `queued` のまま待ち、Tern に接続できるようになると始まります。待ち始めたときに 1 回通知します。待っているあいだ、`reveil status` の `backend_uncertain` は `true` になります。

`reveil status` の `backend_uncertain` は、Tern に接続できない、または追跡中の実行を確かめられないことを表します。

## 開発

Rust 2024、Tokio、usage-rs、toml_edit、RRULE、rusqlite を使用しています。Tern のネイティブ表示と対話操作には `tern-sdk` を使用しています。

```sh
mise run fmt
mise run check
mise run ci
mise run deploy
```

`ci` はフォーマット確認、警告をエラー扱いにした Clippy、テストを実行します。`deploy` は常駐版の入れ替えです（[バイナリの更新](#バイナリの更新)を参照）。`hk check` / `hk fix` も利用できますが、このリポジトリは Git フックを自動インストールしません。

テストの一部は omp 拡張を `bun` で実行します。`bun` を `PATH` に含めてください。
