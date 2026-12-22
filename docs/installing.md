# インストール

reveil をソースからビルドして `~/.local/bin/reveil` にインストールする手順です。

## 必要なもの

- macOS、開発ツール、Rust 1.95 以上。以下の手順では [mise](https://mise.jdx.dev/) で [mise.toml](../mise.toml) に指定した Rust をインストールします。
- 起動済みの Tern。reveil は `PATH` 上の `tern`、なければ `/Applications/Tern.app/Contents/MacOS/tern` を使います。Tern 自体は起動・停止しません。
- 同じユーザーのログインシェルで認証済みの `omp` と、対象リポジトリで `git fetch` できる環境。
- worktree の配置とフックを設定した Worktrunk（`wt`）。プロジェクトフックを使う場合は、対象リポジトリで内容を確認し、`wt config approvals add` で承認してください。

デーモンは端末なしで `wt` を実行し、`--yes` は渡しません。エディタを開くなど、手動操作のときだけ必要なフックは、reveil が `wt` に渡す `REVEIL_RUN=1` で判別できます。

## ソースからビルドする

`~/.local/bin` を `PATH` に含め、reveil のリポジトリのルートで実行します。

```sh
mise trust
mise install
mise exec -- cargo build --locked --release
install -d "$HOME/.local/bin"
install -m 755 target/release/reveil "$HOME/.local/bin/reveil"
reveil --version
```

インストールだけではデーモンは起動しません。既存の環境を更新する場合は、[保存先とデータ互換性](directories.md)と[常駐版の更新](daemon.md#常駐版の更新)も確認してください。

## 次のステップ

- 初めて使う場合は、[クイックスタート](getting-started.md)で手動実行まで試してください。
- シェル補完を有効にするには、[シェル補完](shell-setup.md)を参照してください。
- ログイン時にデーモンを自動起動するには、[launchd による常駐](daemon.md)を参照してください。
