# Development

reveil uses Rust 2024. [mise.toml](../mise.toml) pins the versions of Rust, hk, and pkl. Some tests use `bun` to run the omp extension, so make sure `bun` is on `PATH`.

## Tasks

| Command | Purpose |
| --- | --- |
| `mise run fmt` | Format all Rust code. |
| `mise run check` | Type-check all targets. |
| `mise run clippy` | Run Clippy and treat warnings as errors. |
| `mise run test` | Run the test suite. |
| `mise run ci` | Check formatting, run Clippy, then run the tests. |

You can also use `hk check` and `hk fix`. Git hooks aren't installed automatically. `mise run deploy` [updates the installed service](daemon.md#update-the-installed-service). It is not a verification command.

Set `REVEIL_SSH` to the path of a stand-in for `/usr/bin/ssh` to test [delegation](delegation.md) between two daemons on one machine. Give each daemon its own `HOME`.

## Build with macOS SDK 27 installed

If you encounter linker errors with macOS SDK 27 and have SDK 26.5 installed at the path below, you can select it explicitly for the build:

```sh
SDKROOT=/Library/Developer/CommandLineTools/SDKs/MacOSX26.5.sdk \
  mise exec -- cargo build --locked --release
```
