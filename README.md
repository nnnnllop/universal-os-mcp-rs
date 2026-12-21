# Universal OS MCP v3 (Rust)

[![CI](https://github.com/nnnnllop/universal-os-mcp-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/nnnnllop/universal-os-mcp-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/nnnnllop/universal-os-mcp-rs?label=release)](https://github.com/nnnnllop/universal-os-mcp-rs/releases/latest)
[![Rust](https://img.shields.io/badge/Rust-1.92%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Windows%20x64-0078D4?logo=windows)](https://github.com/nnnnllop/universal-os-mcp-rs/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

[Русская версия](README.ru.md)

A **single-binary Windows MCP (Model Context Protocol) server** written in pure Rust (`universal-os-mcp.exe`) with **zero Python/Node.js sidecars**, a built-in **Tauri v2 dark-mode bilingual (EN/RU) GUI**, **Cloudflare Tunnel** manager (Quick Tunnel & Custom Domain), **native Windows UI Automation + OCR**, and **direct CDP browser automation** over system Edge/Chrome.

---

## Download (No Rust / Python Needed)

Grab the ready-to-run `universal-os-mcp.exe` (~38.5 MB) from [Releases](https://github.com/nnnnllop/universal-os-mcp-rs/releases/latest):

1. Download and launch **`universal-os-mcp.exe`** (uses built-in Windows WebView2 Runtime).
2. Choose **Quick Tunnel** (Cloudflare region defaults to `US`) and pick **With Token** or **No Token** on the Dashboard.
3. Click **Start Server**, then click **Copy /mcp** or copy a ready-made Cursor / Claude config snippet.

---

## Architecture

```mermaid
flowchart LR
    Client["AI Client (Cursor / Claude / Custom)"] -->|"HTTPS /mcp or /sse"| CF["Cloudflare Tunnel (Quick or Custom)"]
    Client -->|"http://127.0.0.1:8000"| Exe["universal-os-mcp.exe (app-gui / Tauri v2)"]
    Client -->|"JSON-RPC --stdio"| Exe
    CF -->|"Isolated quick_tunnel.yml / config.yml"| Exe
    Exe --> Core["mcp-core (29 tools, Axum, SQLite, Vision LRU)"]
    Exe --> Sys["win-sys (33 tools, JobObject, ConPTY, Win32)"]
    Exe --> Ui["win-ui (14 tools, UIA STA, SendInput, WinRT OCR)"]
    Exe --> Browser["browser-cdp (12 tools, Edge/Chrome CDP, AX-Tree)"]
    Exe --> Tunnel["tunnel-mgr (cloudflared supervisor & wizard)"]
```

---

## Highlights

- **One standalone `.exe`** (`universal-os-mcp.exe`) — ships with no Python venv, Node.js runtime, or bundled 150 MB Chromium.
- **3 run modes in one binary**:
  - **GUI mode** (default): Tauri v2 desktop window + system tray + single-instance guard (second launch raises the existing window instead of conflicting on port `8000`). Closing (`X`) minimizes to tray; **Quit** stops the HTTP server, `cloudflared`, and closes browser sessions (cleaning `public_url.txt` and temp Edge profiles).
  - **`--stdio`**: Parallel instances allowed! Zero console window, logs strictly to `stderr`, pure JSON-RPC on `stdout` for Cursor, Claude Desktop, and local MCP clients.
  - **`--headless`**: Attaches to parent console on Windows (`AttachConsole`) with `--quick`, `--custom`, `--no-tunnel`, `--no-auth`, and `--port <u16>` flags and clean `Ctrl+C` shutdown.
- **88 strongly-typed MCP tools** organized into 8 toggleable groups (plus always-on `meta`) so you can shrink the tool schema sent to your LLM.
- **Human-readable EN/RU UI & logs**: clean status banner, 1-click **With Token / No Token** switch, 1-click **Tool Group presets** (Minimal / Dev / Browser / All), log/audit search & filters, masked token preview in snippets, dark scrollbars, **External DoH Health Check**, Windows sign-in autostart, auto-start server, and GitHub update notifications.
- **Security by default**:
  - HTTP binds strictly to `127.0.0.1:<port>` (never `0.0.0.0`).
  - Dynamic DNS-rebinding `Host` guard (allows loopback, `*.trycloudflare.com`, configured hostname, and active `public_url.txt`; rejects foreign hosts with `403`).
  - Constant-time `Bearer` / `X-API-Key` authentication middleware on `/mcp` and `/sse` (256-bit CSPRNG token).
  - Optional **Read-Only mode** centrally blocks mutating/exec tools (including `http_request`).
  - Single-port `/_vision/{token}` store backed by LRU memory limit (64 MiB default), 128-bit CSPRNG URL-safe tokens, and TTL expiry.
  - Windows Job Objects (`KILL_ON_JOB_CLOSE`) on shell jobs, ConPTY, Edge/Chrome, and `cloudflared.exe` to prevent orphan processes.
  - `CREATE_NO_WINDOW` (`0x08000000`) on all helper CLI processes (`cloudflared`, `winget`, `taskkill`).
  - SQLite `tool_audit_log` (auto-pruned to 2,000 rows) viewable directly in the GUI.

---

## Workspace Crates

| Crate | Purpose | Tools |
| --- | --- | ---: |
| `crates/mcp-core` | Axum server (`/mcp`, `/sse`, `/messages/`, `/health`, `/_vision/{token}`), `--stdio` transport, config (`cf_region = "us"` default), dynamic Host guard, Bearer auth, LRU vision store, SQLite audit/state DB, files/patch/grep/git/archives/network/watchers | 29 |
| `crates/win-sys` | Shared `JobObjectGuard`, bounded 2 MiB ring buffers with CP866/CP1251/UTF-8 decoding, ConPTY terminals, detached jobs with `(pid, creation_time)` recycling protection, process/PE/minidump/DXGI diagnostics, Event Log/Services/Tasks/Registry/ETW | 33 |
| `crates/win-ui` | Per-Monitor V2 DPI awareness, virtual-desktop `SendInput`, `xcap` capture + pixel diff, WinRT `Windows.Media.Ocr` with language fallback, window management (`SW_RESTORE`), dedicated STA UI Automation | 14 |
| `crates/browser-cdp` | Feature-gated (`browser`) direct CDP via `chromiumoxide` over system Edge/Chrome, locale-safe launcher, compact AX-Tree (`@e1..@eN`), 5-check actionability auto-wait, JPEG compression, temp profile cleanup | 12 |
| `crates/tunnel-mgr` | `cloudflared` discovery & silent installer (`winget` + HTTPS fallback), isolated `quick_tunnel.yml`, single-port named-tunnel `config.yml`, 4-step Custom Domain wizard, `TunnelSupervisor` with log ring buffer & exponential backoff | — |
| `crates/app-gui` | Tauri v2 desktop app (`universal-os-mcp.exe`), system tray, single-instance guard, embedded EN/RU dark UI, `--stdio` and `--headless` CLI runners | — |

**Total:** 88 consolidated MCP tools.

---

## Quick Start

### 1. GUI Mode (Recommended)
Double-click `universal-os-mcp.exe`.

- **Quick Tunnel (no domain needed):** select **Quick Tunnel** → **Start Server**. Copy the generated `https://*.trycloudflare.com/mcp` endpoint (or paste one of the generated JSON snippets for Cursor / Claude / plain text).
- **Custom Domain:** open **Setup Wizard**, install `cloudflared` if missing, enter your hostname (e.g., `mcp.example.com`), and click **Run 4-Step Setup**.
- **Local Only:** select **Local Only** to serve strictly on `http://127.0.0.1:8000` without starting Cloudflare Tunnel.
- **No-Token Mode:** switch **Access Mode** on the Dashboard to **No Token** to let clients connect with just the URL (recommended only for Local Only or trusted private links).

### 2. Local `--stdio` Mode
Add to your MCP client config (Cursor / Claude Desktop):

```json
{
  "mcpServers": {
    "universal-os-mcp": {
      "command": "C:\\path\\to\\universal-os-mcp.exe",
      "args": ["--stdio"]
    }
  }
}
```

### 3. Headless Mode
```powershell
# Local HTTP only on a custom port
.\universal-os-mcp.exe --headless --no-tunnel --port 8000

# Local HTTP without Bearer token (open mode for trusted local clients)
.\universal-os-mcp.exe --headless --no-tunnel --no-auth --port 8000

# Quick Tunnel mode
.\universal-os-mcp.exe --headless --quick

# Custom Domain Named Tunnel mode
.\universal-os-mcp.exe --headless --custom
```

---

## Building From Source

Prerequisites:
- Windows 10/11 (x64) with Microsoft Edge WebView2 Runtime
- Rust stable toolchain (`1.92+`, MSVC target `x86_64-pc-windows-msvc`)
- Visual Studio 2022 Build Tools (Desktop development with C++)

```powershell
# Format, lint, and test
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Build single release executable
cargo build --release -p app-gui
# Output: target\release\universal-os-mcp.exe
```

To build without browser automation support:

```powershell
cargo build --release -p app-gui --no-default-features
```

---

## Data & Configuration

All runtime data is stored under `%LOCALAPPDATA%\UniversalOSMCP` (override via `MCP_APP_DIR`):
- `config.json` — server mode, ports, Cloudflare options (`cf_region: "us"` by default), tool group toggles, resource limits
- `quick_tunnel.yml` — isolated minimal config for Quick Tunnel (prevents conflicts with `~/.cloudflared/config.yml`)
- `auth_token.txt` — persistent 256-bit Bearer token
- `public_url.txt` — active tunnel URL (automatically removed on stop/quit)
- `state.sqlite3` — `tool_audit_log` and persistent `detached_jobs`
- `bin\cloudflared.exe` — optional downloaded `cloudflared` binary

---

## License

MIT — see [LICENSE](LICENSE).
