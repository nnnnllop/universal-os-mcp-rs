# Contributing to Universal OS MCP v3

Thank you for your interest in contributing!

## Prerequisites

- Windows 10/11 (x64) with Microsoft Edge WebView2 Runtime
- Rust stable (`1.92+`, `x86_64-pc-windows-msvc`)
- Visual Studio 2022 Build Tools (Desktop development with C++)

## Local Checks

Before opening a pull request, please run:

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

For quick checks of the embedded GUI scripts:

```powershell
node --check crates/app-gui/ui/i18n.js
node --check crates/app-gui/ui/app.js
```

## Security & Privacy Rules

- Never commit personal paths, hostnames, API keys, tokens, or `*.trycloudflare.com` URLs from live sessions.
- Always bind HTTP endpoints strictly to `127.0.0.1:<port>` (never `0.0.0.0`).
- Use `CREATE_NO_WINDOW` (`0x0800_0000`) when spawning Windows helper processes from GUI mode.
- Populate dynamic HTML/UI text exclusively with `textContent` (never raw `innerHTML`).
- Keep `privacy_guard_clean_repo` in `crates/mcp-core/tests/integration_test.rs` passing.
