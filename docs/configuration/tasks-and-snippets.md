# タスクファイルとスニペット

タスク数が増えてきたら、`config.toml` と同じディレクトリに `tasks/*.toml` と `snippets/*.md` を置いて設定を分割できます。優先順位や編集コマンドの全体像は[設定](../configuration.md)を参照してください。

## 記述例

たとえば、次の文章を `~/.config/reveil/snippets/read-only.md` に保存します。

```markdown
リポジトリを変更せず、調べたファイルと判断の根拠を summary に書いてください。
```

`~/.config/reveil/tasks/review.toml` から取り込む例です。

```toml
[defaults]
repo = "~/src/example"
base_branch = "main"
timeout = "30m"

[prompt]
header = "日本語で報告してください。"
footer = "{{include read-only}}"

[tasks.docs-review]
description = "手順書とビルド設定の差を調べる"
sources = ["README.md", "mise.toml"]
prompt = "README.md のビルド手順と mise.toml のタスクを比較してください。"
rrule = "FREQ=WEEKLY;BYDAY=MO"
dtstart = "2026-01-05T09:00:00"
```

## 読み込み規則

- `tasks/` 直下にある `.toml` ファイルを名前順に読みます。`.` で始まるファイルは除外します。
- `[defaults]` はそのファイル内のタスクにだけ適用します。メイン設定の `[defaults]` を上書きし、各タスクの個別設定より優先度は低くなります。
- `[prompt]` はそのファイルの各タスクにだけ適用します。`header`、タスクの `prompt`、`footer` を空行で区切って結合します。
- `{{include 名前}}` は `prompt`、`header`、`footer` の独立した行に書きます。前後の空白を無視し、行全体をスニペットの内容に置き換えます。名前に使えるのは ASCII 英数字と `-`、`_` です。
- 参照先がない、空、別の `{{include` を含む、または指示の途中に `{{include` を書いた場合は設定エラーです。スニペットの入れ子は使えません。

## 参照中のタスクを調べる

スニペットを編集する前に、どのタスクが取り込んでいるかを確認できます。

```sh
reveil --json config affected --snippet read-only
```

`config affected` には拡張子を除いたスニペット名を指定します。無効なタスクも含め、参照しているタスクの定義元 `source` と、取り込み箇所 `parts`（`header`、`body`、`footer`）を確認できます。展開後のプロンプトと採用元を確認するには [`reveil task show TASK --explain`](../configuration.md#継承元とプロンプトの組み立てを調べる) を使います。
