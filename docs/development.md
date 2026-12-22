# 開発

Rust 2024 を使います。Rust、hk、pkl のバージョンは [mise.toml](../mise.toml) に固定しています。一部のテストは omp 拡張を `bun` で実行するため、`bun` を `PATH` に含めてください。

## タスク一覧

| コマンド | 内容 |
| --- | --- |
| `mise run fmt` | Rust コードを整形 |
| `mise run check` | 全ターゲットを型チェック |
| `mise run clippy` | 警告をエラーとして Clippy を実行 |
| `mise run test` | テストを実行 |
| `mise run ci` | フォーマット確認、Clippy、テストを順に実行 |

`hk check` / `hk fix` も使えます。Git フックは自動インストールしません。`mise run deploy` は検証ではなく[常駐版の更新](daemon.md#常駐版の更新)です。

## macOS SDK 27 環境でのビルド

macOS SDK 27 でリンクエラーになる環境では、次のパスに SDK 26.5 がインストールされている場合に限り、明示的に指定してビルドできます。

```sh
SDKROOT=/Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk \
  mise exec -- cargo build --locked --release
```
