# reveil

macOS 上で、設定したプロンプトを定期的に omp に実行させる CLI スケジューラです。Superset Automations に依存せず、手元の Mac と既存の Herdr 環境で動作します。

設定の正本はプロンプトを含む TOML ファイルです。実行状態は SQLite に保存し、Herdr のタブ・omp の会話・wt の worktree を関連付けて管理します。Web UI や独自の PR・CI ワークフローは持たず、具体的な作業はプロンプトに記述します。

## 前提

- macOS の同じユーザー環境で Herdr・omp・wt が利用できること。
- 対象の Herdr セッションが起動済みで、対象 repo の既存の親 workspace が一意に見つかること。linked worktree の workspace は親として扱いません。
- omp が通常の認証・設定で動作し、対象 remote の fetch が可能なこと。
- wt のパス設定とフックが構成済みであること。linked workspace の作成やレイアウトは既存のフックに任せます。
- 対象 repo の wt プロジェクトフックが承認済みであること。デーモンはターミナルなしで wt を実行し、`--yes` を渡さないため、未承認のフックがあると準備に失敗します。
- ビルドには Rust と macOS の開発ツールが必要です。開発用の Rust・hk・pkl は `mise.toml` で固定しています。

実機では Herdr 0.9.1 / 0.9.3、private protocol 22、omp 18.8.9、wt 0.80.0 で連携を確認しています。

reveil は Herdr サーバーを起動・停止・再起動しません。親 workspace を自動作成せず、承認ダイアログへの自動回答や権限の緩和も行いません。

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

macOS SDK 27 でリンクエラーが起きる環境では、インストール済みの SDK 26.5 を指定してビルドできることを確認しています。このパスが存在する環境でのみ使用してください。

```sh
SDKROOT=/Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk \
  mise exec -- cargo build --locked --release
```

## 設定

初回は空のタスク一覧と既定値を作成し、エディタで編集します。既存ファイルは上書きしません。

```sh
reveil config init
reveil config edit
```

既定の設定ファイルは `~/.config/reveil/config.toml` です。同じディレクトリの `tasks/*.toml` もタスクファイルとして読み込みます（後述）。リポジトリ内の設定ファイルは自動探索しません。

以下は chezmoi リポジトリでの読み取り確認用の例です。`repo` と `base_branch` は対象に合わせて変更してください。

```toml
[settings]
herdr_session = "default"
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

### 設定項目

`[settings]` はユーザー全体の設定です。

| キー             | 既定値      | 内容                                        |
| ---------------- | ----------- | ------------------------------------------- |
| `herdr_session`  | `"default"` | 接続先のローカル Herdr セッション           |
| `max_concurrent` | `2`         | reveil が起動する処理の同時実行上限。1 以上 |

以下は `[defaults]` で共有でき、各タスクで上書きできます。

| キー          | 既定値         | 内容                                                                     |
| ------------- | -------------- | ------------------------------------------------------------------------ |
| `repo`        | 必須           | 絶対パスまたは `~/` で始まる repo パス                                   |
| `base_branch` | 必須           | fetch して起点にするブランチ。`main` などの推測はしない                  |
| `base_remote` | `"origin"`     | fetch 対象の remote                                                      |
| `timezone`    | `"Asia/Tokyo"` | RRULE と DTSTART に使用する IANA timezone                                |
| `timeout`     | `"2h"`         | 1 回の実行区間の制限時間。`"10m"` などの文字列または正の整数秒           |
| `model`       | 指定なし       | omp のモデル指定。省略時は通常の omp 設定を継承                          |
| `thinking`    | 指定なし       | `off` / `minimal` / `low` / `medium` / `high` / `xhigh` / `max` / `auto` |
| `preflight`   | 指定なし       | 起動前チェックのシェルコマンドの配列（後述）                             |
| `worktree_preflight` | 指定なし | worktree を作った後に実行する起動前チェックの配列（後述）        |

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
- タスクキーはすべてのファイルを通して一意です。重複すると設定エラーになり、新しい実行を停止します。
- 設定ファイルの `[tasks.*]` も引き続き使えます。

### 起動前チェック

`preflight` に書いたコマンドは、定期実行と `reveil run` で worktree を作る前に、`repo` をカレントディレクトリにして `/bin/sh -c` で順に実行します。PATH などの環境はデーモンのものです。1 つのコマンドの制限時間は 60 秒です。同じ repo の起動前チェックと、デーモンによる base の fetch は同時に実行しません。チェックの中で base を fetch しても、別の実行の fetch と競合しません。

```toml
[defaults]
preflight = ["pnpm exec portless doctor | grep -q 'Proxy is responding on port 443'"]
```

- どれかが 0 以外で終了するか時間切れになると、その回は `skipped` になり、omp は起動しません。失敗したコマンドと出力の末尾を summary に残し、Herdr に通知します。出力全体は `runs/RUN_ID/preflight.log` に残ります。
- 終了コード `10` は「やることなし」を表します。その回は `no_changes` になり、残りのコマンドは実行せず、worktree・タブ・omp を起動しません。出力の末尾を summary に残し、Herdr には通知しません。更新対象がないことをシェルで判定できるタスクに使います。
- `skipped` は同じタスクをブロックしません。原因を直したら `reveil run TASK` で実行できます。次の定期実行も通常どおり行います。
- `resume` と Herdr からの直接再開では実行しません。
- タスク側の `preflight` はファイルや設定ファイルの既定値を置き換えます。空の配列 `[]` で無効にできます。CLI の `task set` と `config set` では編集できないため、ファイルを直接編集してください。

`worktree_preflight` に書いたコマンドは、worktree を作って wt のフックが終わった後、タブを作る前に、worktree をカレントディレクトリにして同じ規則で実行します。依存のインストール後の状態を調べる確認（`pnpm dedupe --check` や `pnpm audit` など）に使います。1 つのコマンドの制限時間は 5 分で、出力は `runs/RUN_ID/worktree-preflight.log` に残ります。`skipped` または `no_changes` で止まった場合は、worktree を削除します。

#### 状態のキー

確認したい状態を判定できても、「やることなし」とまでは言い切れない場合があります。たとえば新しい版はあるが、公開からの日数が足りず、早めに採用するかは omp に判断させたい場合です。このような場合、チェックは見た状態を表す文字列（キー）を、環境変数 `REVEIL_PREFLIGHT_KEY` が指すファイルに書けます。

```sh
printf '%s\n' "pino 10.4.0>10.4.1~" > "$REVEIL_PREFLIGHT_KEY"
```

- すべてのチェックが終わった後、reveil はキーを実行に記録し、同じタスクでキーを記録した直前の実行と比べます。直前の実行が `no_changes` で終わり、キーが同じなら、その回は omp を起動せずに `no_changes` にします。summary には、判断した実行の ID とその summary を残します。
- 直前の実行が `no_changes` 以外で終わった場合や、キーが変わった場合は、通常どおり omp を起動します。日時で判断が変わる場合は、その変化もキーに含めてください（例: 公開から日数が経った版の印）。
- `reveil run` による手動実行は、キーが同じでも必ず omp を起動します。
- キーを書くのは終了コード 0 のときだけ意味があります。`worktree_preflight` がある場合は、worktree を作る前ではなく、その後で比べます。最後に書かれた内容がキーです。空のファイルや 64 KiB を超える内容はキーとして扱いません。

### RRULE と時刻

- 例の `FREQ=DAILY` は毎日 09:00:17 JST に対応します。秒を 00 に丸めません。
- `dtstart` は固定の基準日時です。デーモン起動時刻で置き換えません。`Z` や UTC オフセットを付けず、`timezone` 内の日時を指定します。
- 一度だけ起動する場合は `FREQ=DAILY;COUNT=1` と未来の `dtstart` を組み合わせます。過去の日時では追いかけ実行しません。
- `reveil task list` の `NEXT RUN` は現地時間を UTC オフセット付きで表示します（例: `2026-10-14T22:30:00+09:00`）。タイムゾーンは環境変数 `TZ` に従い、未設定ならシステム設定（`/etc/localtime`）を使います。
- RRULE の探索量には上限があります。上限に達した場合はエラーを返し、途中までの結果を完全なスケジュールとして扱いません。

### 検証と編集

```sh
reveil config check
reveil config show
reveil --json config show
reveil task list
reveil config set settings max_concurrent 2
reveil task set dotfiles-smoke timeout 10m
```

`config show` は設定ファイルと各タスクファイルの TOML、`--json config show` は既定値と header・footer を反映した設定と、各タスクの定義元（`source`）を表示します。`task list` の `FILE` 列も定義元です。CLI による編集はコメントを保持し、そのタスクを定義しているファイルを更新します。`task add` は `--file deps` のように指定すると `tasks/deps.toml` に追加し、ファイルがなければ作成します。省略時は設定ファイルに追加します。編集後は、すべてのファイルを合わせて検証してから書き込みます。デーモンはタスクファイルの追加・削除を含めて変更を再読み込みし、不正な設定では新しい実行を停止します。

chezmoi などで管理する場合は、管理元を編集して適用してください。配布先だけを CLI で編集すると、次の適用で変更が失われることがあります。

## 最初の実行

初回確認では、別のターミナルでデーモンをフォアグラウンド起動します。LaunchAgent で既に起動している場合は不要です。同じ state directory で多重起動はできません。

```sh
reveil daemon run
```

デーモンが起動したら、無効状態のタスクを手動実行できます。

```sh
reveil daemon status
reveil run dotfiles-smoke
reveil history dotfiles-smoke
```

`run` はタスクを投入し、実行 ID を返します。完了まで待機するコマンドではありません。結果は `reveil show RUN_ID` で確認します。

`run` は `enabled=false` でも実行でき、定期実行の設定を変更しません。実行結果を確認してから、必要なタスクだけを有効にします。

```sh
reveil task enable dotfiles-smoke
reveil task disable dotfiles-smoke
```

`disable` は定期実行を無効にする操作で、既に動いている omp を停止しません。実行中の処理を止める場合は `reveil interrupt RUN_ID` を使用します。

## launchd による常駐

`reveil service install` が plist の作成・更新、launchd への登録、デーモンの起動、IPC の応答確認まで行います。plist を手で配置したり、`launchctl` で登録したりする必要はありません。

常駐させるバイナリを先にインストールし、そのバイナリから実行してください。ビルドディレクトリのバイナリを使うと、そのパスが登録されます。

```sh
"$HOME/.local/bin/reveil" service install
reveil service status
reveil daemon status
```

| コマンド | 用途 |
| --- | --- |
| `reveil service install` | 登録を作成・更新して起動する。登録内容が変わらず正常稼働中なら再起動しない |
| `reveil service status` | plist の有無、launchd への登録、管理対象デーモンの稼働状態、PID、ログパスを読み取り専用で確認 |
| `reveil service restart` | 登録内容を更新し、管理対象のスケジューラを明示的に再起動して応答を確認 |
| `reveil service uninstall` | 管理対象のスケジューラを停止し、launchd の登録と所有する plist だけを削除 |

各コマンドは `--json` にも対応します。`service status` では未登録を通常の状態として表示しますが、権限や launchd、IPC のエラーを未登録扱いにはしません。`reveil status` は引き続きスケジューラの実行枠や追跡中の処理を確認するコマンドです。

管理するのはログイン中のユーザーの LaunchAgent だけです。`sudo` は使わず、通常のユーザーで実行してください。システムサービスや他の OS への登録は行いません。ラベルは `com.github.smasato.reveil`、plist は `~/Library/LaunchAgents/com.github.smasato.reveil.plist` です。

実行ファイル・設定ファイル・state directory の絶対パスと、登録時の `PATH` を保存します。`--config` / `--state-dir` や環境変数で選んだ設定・状態の保存先を、以後の service 操作でも同じように指定してください。認証情報やシェルの環境全体はコピーしません。同じパスのバイナリを更新した後は `service restart` を使います。`service install` は登録内容が変わらず正常稼働中なら再起動しません。

リポジトリ内で開発中の版に常駐版を入れ替える場合は、`mise run deploy` で release ビルド、`~/.local/bin/reveil` へのインストール、`service restart` をまとめて実行できます。初回の `service install` は行わないため、未登録の場合は先に登録してください。`--config` / `--state-dir` を既定以外にしている場合は、`REVEIL_CONFIG` / `REVEIL_STATE_DIR` を同じ値にして実行します。

既定ではログイン時に起動し、異常終了時だけ再起動します。`KeepAlive.SuccessfulExit=false` と `ThrottleInterval=10` を使い、`reveil daemon stop` による正常終了の直後は再起動しません。停止した登録済みサービスは `service install` または `service restart` で再び起動できます。登録と更新をアプリ側が管理する設計と、このクラッシュ再起動の方針は [pitchfork の BootManager](https://github.com/jdx/pitchfork/blob/main/src/boot_manager.rs) を参考にしています。root 向け登録や他の OS の仕組みは取り込んでいません。

標準出力と標準エラーは state directory 内の `daemon.log` に保存します。既定のパスは `~/.local/state/reveil/daemon.log` です。登録時にログの保存先も準備するので、plist へログ設定を追加する必要はありません。

```sh
tail -f "$HOME/.local/state/reveil/daemon.log"
```

デーモンの停止・再起動・登録解除は Herdr のエージェントを中断しません。`service uninstall` も設定、SQLite の履歴、結果、omp のネイティブ会話、worktree を削除しません。停止中はタイムアウトによる割り込みも行えないため、作業そのものを止める場合は先に `reveil interrupt RUN_ID` を実行してください。

### 競合と既存の plist からの移行

ユーザーごとに登録するサービスは一つです。同じラベルや plist が reveil 以外のプログラム・異なる設定・state directory を指す場合、上書きや停止はしません。切り替える場合は、元の設定・state directory を指定して `service uninstall` した後、新しい保存先で `service install` してください。plist が symlink や通常ファイル以外の場合も拒否します。

同じ socket でフォアグラウンドのデーモンが動いている場合、service 操作が勝手に停止して置き換えることはありません。起動元を確認し、常駐へ切り替える意思がある場合だけ、元のターミナルで終了するか `reveil daemon stop` で正常終了してから登録してください。

以前の手動 plist や chezmoi テンプレートから移行する場合は、次の順で管理を引き渡します。

1. 設定ファイルと state directory はそのまま使い、常駐させるバイナリをインストールします。
2. plist の管理を dotfiles 側から外します。chezmoi では該当する LaunchAgent のテンプレートを管理対象から外し、今後の適用で plist を上書き・削除しないようにします。設定 TOML の管理は続けて構いません。
3. 元と同じ設定・state directory を指定し、インストール先のバイナリで `service install` を実行します。
4. `service status` と `daemon status` で登録と応答を確認します。

既存の reveil 用 plist が `daemon run` と同じ設定・state directory を指していれば引き継ぎます。異常終了時だけ再起動する `KeepAlive` と、既存の正の `ThrottleInterval` は保持します。異なる再起動方針を黙って上書きせず、登録・更新時にエラーを返します。ファイル名だけで reveil の所有物とは判断しないため、競合時はエラーに示された元の登録を確認してください。以前の実行ファイルがなくても、所有権を確認できる登録の `service status` と `service uninstall` は利用できます。

## 実行と復旧のルール

### 作業場所

repo の正規化したパスから、指定セッション内の既存の親 Herdr workspace を選びます。親がない場合や複数ある場合は失敗し、別の workspace で代用しません。

実行を始めると、デーモンが指定 remote・branch を厳密に fetch し、実行ごとに一意なブランチで `wt switch --create` を実行して worktree を作ります。同じ repo の fetch は、準備時と片付け時を含めて 1 つずつ順に実行します。fetch が失敗した場合は、古いローカル参照で作業を続けず `failed` にします。wt の承認が必要なフックがある場合も `failed` になります。タブも worktree も作る前の失敗なので、同じタスクはブロックしません。`wt config approvals add` で承認してから、`reveil run TASK` または次の定期実行を待ってください。準備のコマンドと出力は `runs/RUN_ID/setup.log` に残ります。

新しい実行では omp の自動再開を無効にし、親 workspace に新規会話用のタブを作ります。タブと omp の作業ディレクトリは作成した worktree です。AGENTS.md やスキルなどのプロジェクトのコンテキストも、fetch した最新のコードから読み込みます。

起点は fetch した remote のブランチです。親 repo の未コミット変更や未 push コミットを起点にはしません。

### 作業ブランチ

作業ブランチ名は `omp/<Unix 秒>-<slug>` です。Unix 秒は worktree を作る時刻です。slug はタスクキーの英数字・`-`・`_` 以外を `-` に置き換え、先頭 40 文字にしたものです。

`a.b` と `a-b` のように、別のタスクから同じ名前ができることがあります。名前が reveil の履歴・ローカル・remote のいずれかに既にある場合は、末尾に `-2`、`-3` と番号を付けます。omp には、このブランチだけにコミットし、PR の head にするよう指示します。

### スケジュールと同時実行

- 同時実行上限を超えた別タスクは、予定時刻順にキューで待機します。CLI の `run` と `resume` も上限を守ります。
- 同じタスクが実行中または人の対応待ちの場合、次の予定は `skipped` になり、後でまとめて実行しません。
- 人の対応待ちは全体の実行枠を解放しますが、同じタスクのロックは保持します。
- Herdr から直接再開した処理も実行数に含めます。手動操作で上限を超えた場合、新しい自動実行を抑止します。
- デーモン停止中に過ぎた予定は `missed` として記録し、追いかけ実行しません。再起動時は、未開始のキューを取り消します。
- 起動時は既存の実行を照合してから新しい作業を開始します。状態が不明な処理へのプロンプト再送や、自動の再実行は行いません。

### 起動の失敗

- タブも worktree も作る前に失敗した実行（fetch の失敗、wt の準備の失敗など）は `failed` になりますが、同じタスクはブロックしません。調べたり片付けたりするものがないためです。
- プロンプトの送信に失敗し、omp が `idle` のままで、ネイティブ会話にメッセージが 1 件もない場合は、プロンプトが omp に届かなかったと判断します。この場合はタブを閉じて入力欄に残った指示を破棄し、worktree を削除して `failed` にします。同じタスクはブロックしません。会話ファイルを読めない場合や、メッセージが記録されている場合は、作業が始まった可能性があるため `unknown` にして残します。
- 起動の失敗が 3 回続くと、自動実行を止めます。失敗の多くは Herdr・omp・ネットワークなど共通の原因によるもので、続けても同じように失敗するためです。止めた時点で未開始のキューを取り消し、Herdr に 1 回通知します。止めている間に来た予定は `skipped` として記録し、`reveil run` も受け付けません。Herdr がプロンプトを受け付けると、失敗の回数は 0 に戻ります。
- 止めた理由は `reveil daemon status` の `dispatch_suspended` に表示します。原因を直してから `reveil daemon resume` で再開してください。再開すると失敗の回数も 0 に戻ります。止めている間の予定は追いかけ実行しません。止めた状態はデーモンのメモリにだけあるため、デーモンを再起動しても解除されます。

### 名前付きロック

実行中の omp が共有の資源（専用ブラウザやポートなど）を使う間、`reveil lock` で名前付きのロックを持てます。同じ名前のロックを持てる実行は 1 つだけです。名前は事前の宣言なしに使えます（英数字と `._-`）。

```sh
reveil lock acquire ui-verify --run RUN_ID --wait 30m
reveil lock release ui-verify --run RUN_ID
reveil lock list
```

- `acquire` は実行中（`starting` / `working`）の実行だけが使えます。同じ実行がもう一度取得しても成功します。`--wait` の間は 5 秒ごとに取り直し、取得できれば終了コード 0、待ち切れなければ 3 で終わります。待っている実行が複数ある場合、取得の順番は保証しません。
- 実行が実行枠を手放すと（終了、人の対応待ち、中断、タイムアウト、`unknown`）、reveil がその実行のロックを解放します。デーモンの再起動時も、実行中でない実行のロックを解放します。
- 保持者以外は `release` できません。人が強制的に外す場合は `reveil lock release NAME --force` を使います。

### タイムアウト

制限時間には worktree の準備（fetch と wt のフック）、CI やツールの待ち時間を含み、人の対応待ちは含めません。準備中のタイムアウトや中断では wt を停止します。omp の起動後のタイムアウトでは Herdr 経由で割り込み、会話と worktree を保持します。

デーモンを再起動しても既存の期限は延長されません。同じ会話を手動再開すると、新しい実行区間として制限時間を設定し直します。タスク設定が残っている場合は、その時点の `timeout` を使います。

`reveil show` の `first_started_at` は最初の実行区間の開始時刻、`started_at` は現在の区間の開始時刻です。`status` と `history` の `STARTED` は現在の区間を表します。

### 結果

Herdr の `idle` / `done` だけでは成功としません。omp が worktree の外に保存する `result.json` と、ネイティブのエージェント状態を照合します。レポートの書式と保存先は reveil がプロンプトへ追加するため、タスクごとにパスを埋め込む必要はありません。

| 実行状態                                           | 扱い                                                   |
| -------------------------------------------------- | ------------------------------------------------------ |
| `success` / `no_changes`                           | 結果と会話参照を保存後、実行タブを閉じて worktree を削除する。起動前チェックが「やることなし」と判定した `no_changes` と、キーが変わらなかった `no_changes` はタブを作らない。`worktree_preflight` で止まった場合だけ worktree を作り、その後で削除する |
| `attention`                                        | 承認や確認など、人の対応を待つ。タブを保持する         |
| `failed` / `timed_out` / `interrupted` / `unknown` | 今後の同じタスクをブロックし、明示的な復旧を待つ。タブも worktree も作る前の失敗と、プロンプトが omp に届かなかった失敗はブロックしない |
| `missed`                                           | 起動すべき時刻に実行できず、追いかけ実行しなかった予定 |
| `skipped`                                          | 同じタスクの実行・ロックと重複した予定、または起動前チェックに失敗した予定 |
| `cancelled`                                        | 開始前に取り消されたキュー項目                         |

レポートの outcome は `success`、`no_changes`、`needs_attention`、`failed` です。欠落・不正なレポートは `unknown` とし、成功扱いにはしません。

`success` / `no_changes` では、タブを閉じた後に `wt remove` で worktree を削除します。`-f` や `-D` は付けません。削除の前に、設定にあるタスクの `base_remote` / `base_branch` を fetch し直し、実行中にマージされたブランチを wt が最新の参照と比べて判定できるようにします。fetch に失敗しても削除は続け、その旨を `cleanup` とログに残します。未コミットの変更がある場合は削除に失敗して worktree が残り、マージ済みと判定できないブランチも wt の判断で残ります。結果は `reveil show` の `cleanup` に記録します。削除の失敗は Herdr に通知しますが、同じタスクはブロックしません。

それ以外の状態では、調査のため worktree とブランチを残します。履歴・結果・omp のネイティブ会話は自動削除しません。

### 操作コマンド

`TASK` は設定内のタスクキー、`RUN_ID` は個々の実行 ID に置き換えてください。CLI が暗黙にデーモンを起動することはありません。

| コマンド                  | 用途                                               |
| ------------------------- | -------------------------------------------------- |
| `reveil status`           | 設定エラー、実行枠、追跡中の処理とそのブランチを確認 |
| `reveil history TASK`     | タスクの実行履歴とブランチを確認                   |
| `reveil show RUN_ID`      | 実行詳細・結果・状態遷移を確認                     |
| `reveil interrupt RUN_ID` | 処理を中断する。未開始ならキューを取り消す         |
| `reveil resume RUN_ID`    | 保存された同じ omp 会話を、同じ worktree で新しい制限時間で再開 |
| `reveil clear RUN_ID`     | 同じタスクの今後の実行を許可するため、ロックを解除 |
| `reveil task remove TASK` | 設定からタスクを削除。過去の履歴は保持             |
| `reveil daemon stop`      | スケジューラを正常終了。Herdr の処理は中断しない   |
| `reveil daemon resume`    | 起動の連続失敗で止まった自動実行を再開             |
| `reveil lock list`        | 名前付きロックと保持している実行を確認             |
| `reveil lock release NAME --force` | 残ったロックを人が強制的に解放する     |

承認や質問の画面で停止している場合は、Herdr で内容を確認して対応してください。`resume` は承認画面への回答を代行しません。会話参照がない場合や、ネイティブ会話ファイルが削除されている場合は再開できません。worktree が削除されている場合は作り直さず、実行を `failed` にします。

`clear` は再実行でも削除でもありません。実行中・停止処理中のロックは解除できません。中断後は停止を確認してから解除し、必要な場合だけ新しい `run` を投入してください。

## 保存先と通知

| 保存先                                | 内容                                             |
| ------------------------------------- | ------------------------------------------------ |
| `~/.config/reveil/config.toml`        | 設定とインラインプロンプト                       |
| `~/.config/reveil/tasks/*.toml`       | タスクファイル（任意）                           |
| `~/.local/state/reveil/state.sqlite3` | 実行状態、履歴、会話参照                         |
| `~/.local/state/reveil/daemon.sock`   | CLI とデーモン間の Unix socket                   |
| `~/.local/state/reveil/daemon.log`    | LaunchAgent の標準出力・標準エラー               |
| `~/.local/state/reveil/runs/RUN_ID/`  | 実行指示のスナップショット、準備と片付けのログ、結果、再開区間の結果 |

設定は `XDG_CONFIG_HOME`、状態は `XDG_STATE_HOME` に従います。`--config` / `REVEIL_CONFIG` と `--state-dir` / `REVEIL_STATE_DIR` で個別に変更できます。CLI とデーモンで同じ設定と state directory を使用してください。

omp の会話は元の保存先を参照し、トランスクリプトや認証ファイルを複製しません。

通常の完了・承認通知は Herdr の仕組みを使います。スケジューラ側の失敗やタイムアウトと、`needs_attention`・`failed`・`unknown` で終わった実行、起動前チェックで `skipped` になった予定、自動実行の停止も、タスク名と summary の先頭を Herdr の通知 API に送ります。Herdr が別のトーストを表示中（`busy`）か、直前の通知から 1 秒以内（`rate_limited`）のために表示しなかった通知は、1 秒から始めて間隔を 2 倍にしながら最大 5 回（約 30 秒間）送り直します。Herdr で通知が無効なら表示されず、reveil 独自の OS 通知には切り替えません。

## 開発

Rust 2024、Tokio、usage-rs、toml_edit、RRULE、rusqlite を使用しています。

```sh
mise run fmt
mise run check
mise run ci
mise run deploy
```

`ci` はフォーマット確認、警告をエラー扱いにした Clippy、テストを実行します。`deploy` は常駐版の入れ替えです（上記「launchd による常駐」を参照）。`hk check` / `hk fix` も利用できますが、このリポジトリは Git フックを自動インストールしません。
