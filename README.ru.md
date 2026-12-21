# Universal OS MCP v3 (Rust)

[![CI](https://github.com/nnnnllop/universal-os-mcp-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/nnnnllop/universal-os-mcp-rs/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/nnnnllop/universal-os-mcp-rs?label=release)](https://github.com/nnnnllop/universal-os-mcp-rs/releases/latest)
[![Rust](https://img.shields.io/badge/Rust-1.92%2B-orange?logo=rust)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Windows%20x64-0078D4?logo=windows)](https://github.com/nnnnllop/universal-os-mcp-rs/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)

[English version](README.md)

**Единый бинарник MCP-сервера для Windows** на чистом Rust (`universal-os-mcp.exe`) **без Python/Node.js-сайдкарoв**, со встроенным **Tauri v2 GUI** (тёмная тема, EN/RU), менеджером **Cloudflare Tunnel** (Quick Tunnel и свой домен), **нативным Windows UI Automation + OCR** и **прямой CDP-автоматизацией браузера** поверх системного Edge/Chrome.

---

## Скачать готовый `.exe` (без Rust и Python)

Скачай `universal-os-mcp.exe` (~38.5 МБ) из [Releases](https://github.com/nnnnllop/universal-os-mcp-rs/releases/latest):

1. Запусти **`universal-os-mcp.exe`** (использует системный WebView2 Runtime).
2. Выбери **Быстрый туннель** (регион Cloudflare по умолчанию — `US`) и режим доступа **С токеном** или **Без токена** прямо на главной панели.
3. Нажми **Запустить сервер** и скопируй ссылку кнопкой **Копировать /mcp** (или готовый сниппет для Cursor / Claude).

---

## Архитектура

```mermaid
flowchart LR
    Client["ИИ-клиент (Cursor / Claude / Custom)"] -->|"HTTPS /mcp или /sse"| CF["Cloudflare Tunnel (Quick или Custom)"]
    Client -->|"http://127.0.0.1:8000"| Exe["universal-os-mcp.exe (app-gui / Tauri v2)"]
    Client -->|"JSON-RPC --stdio"| Exe
    CF -->|"Изолированный quick_tunnel.yml / config.yml"| Exe
    Exe --> Core["mcp-core (29 тулов, Axum, SQLite, Vision LRU)"]
    Exe --> Sys["win-sys (33 тула, JobObject, ConPTY, Win32)"]
    Exe --> Ui["win-ui (14 тулов, UIA STA, SendInput, WinRT OCR)"]
    Exe --> Browser["browser-cdp (12 тулов, Edge/Chrome CDP, AX-Tree)"]
    Exe --> Tunnel["tunnel-mgr (супервизор cloudflared и мастер)"]
```

---

## Особенности

- **Один автономный `.exe`** (`universal-os-mcp.exe`) — без Python venv, Node.js и встроенного 150 МБ Chromium.
- **3 режима работы в одном файле**:
  - **GUI-режим** (по умолчанию): окно Tauri v2 + системный трей + защита от двойного запуска (повторный запуск поднимает существующее окно вместо конфликта порта `8000`). Закрытие окна (`X`) сворачивает в трей; **Выход** корректно останавливает HTTP-сервер, `cloudflared` и закрывает сессии браузера (с очисткой `public_url.txt` и временных профилей Edge).
  - **`--stdio`**: параллельные запуски разрешены! Без консольного окна, все логи строго в `stderr`, чистый JSON-RPC в `stdout` для Cursor, Claude Desktop и других локальных клиентов.
  - **`--headless`**: подключается к родительской консоли Windows (`AttachConsole`), поддерживает `--quick`, `--custom`, `--no-tunnel`, `--no-auth`, `--port <u16>` и корректное завершение по `Ctrl+C`.
- **88 строго типизированных MCP-тулов** в 8 отключаемых группах (плюс постоянная группа `meta`) для экономии контекста LLM.
- **Понятный EN/RU интерфейс и логи**: баннер статуса, переключатель **С токеном / Без токена** в 1 клик, **пресеты групп тулов** (Минимум / Код и файлы / Браузер / Всё), поиск и фильтры в логах и «Истории тулов», маскирование токена в превью сниппетов, тёмный скроллбар, **внешняя проверка через Cloudflare DoH**, автозапуск с Windows, автостарт сервера и проверка обновлений на GitHub.
- **Безопасность по умолчанию**:
  - HTTP слушает строго `127.0.0.1:<port>` (никогда `0.0.0.0`).
  - Динамический `Host`-фильтр от DNS rebinding (пускает `localhost`/`127.0.0.1`/`::1`, `*.trycloudflare.com`, настроенный домен и активный `public_url.txt`; чужие домены блокирует с `403`).
  - Constant-time проверка `Bearer` / `X-API-Key` на `/mcp` и `/sse` (256-битный CSPRNG-токен).
  - Опциональный режим **Только чтение (Read-Only)** централизованно блокирует изменяющие/исполняющие тулы (включая `http_request`).
  - Однопортовый `/_vision/{token}` с LRU-лимитом памяти (64 МБ по умолчанию), 128-битными CSPRNG-токенами и TTL.
  - Windows Job Objects (`KILL_ON_JOB_CLOSE`) для shell-задач, ConPTY, Edge/Chrome и `cloudflared.exe`.
  - Флаг `CREATE_NO_WINDOW` (`0x08000000`) на всех дочерних CLI-процессах (`cloudflared`, `winget`, `taskkill`).
  - Таблица `tool_audit_log` в SQLite (автоочистка до 2 000 записей), доступная прямо в GUI.

---

## Крейты workspace

| Крейт | Назначение | Тулов |
| --- | --- | ---: |
| `crates/mcp-core` | Axum-сервер (`/mcp`, `/sse`, `/messages/`, `/health`, `/_vision/{token}`), `--stdio`, конфиг (`cf_region = "us"` по умолчанию), динамический Host guard, Bearer auth, LRU vision store, SQLite audit/state DB, файлы/патчи/grep/git/архивы/сеть/наблюдатели | 29 |
| `crates/win-sys` | Общий `JobObjectGuard`, кольцевые буферы 2 МБ с автодекодированием CP866/CP1251/UTF-8, ConPTY, detached jobs с проверкой PID recycling по `(pid, creation_time)`, процессы/PE/minidump/DXGI, Event Log/сервисы/задачи/реестр/ETW | 33 |
| `crates/win-ui` | Per-Monitor V2 DPI Awareness, `SendInput` с виртуальным рабочим столом, `xcap`-скриншоты и сравнение пикселей, нативный WinRT `Windows.Media.Ocr`, управление окнами (`SW_RESTORE`), выделенный STA-поток UI Automation | 14 |
| `crates/browser-cdp` | Фича-флаг `browser`: прямой CDP через `chromiumoxide` поверх Edge/Chrome, locale-safe запуск, компактный AX-Tree (`@e1..@eN`), 5-ступенчатый actionability auto-wait, JPEG-сжатие, автоудаление временных профилей | 12 |
| `crates/tunnel-mgr` | Поиск и тихая установка `cloudflared` (`winget` + HTTPS-фолбэк), изолированный `quick_tunnel.yml`, однопортовый `config.yml`, 4-шаговый мастер своего домена, `TunnelSupervisor` с кольцевым буфером логов и экспоненциальным backoff | — |
| `crates/app-gui` | Tauri v2 оболочка (`universal-os-mcp.exe`), системный трей, single-instance guard, встроенный тёмный EN/RU UI, режимы `--stdio` и `--headless` | — |

**Итого:** 88 консолидированных MCP-тулов.

---

## Быстрый старт

### 1. GUI-режим (рекомендуется)
Запустите `universal-os-mcp.exe`.

- **Быстрый туннель (без своего домена):** выберите **Быстрый туннель** → **Запустить сервер**. Скопируйте выданный `https://*.trycloudflare.com/mcp` URL (или готовый JSON-сниппет для Cursor / Claude).
- **Свой домен:** откройте **Мастер настройки**, установите `cloudflared` (если не установлен), укажите домен (например, `mcp.example.com`) и запустите **4-шаговую настройку**.
- **Только этот ПК:** выберите **Только этот ПК** для работы исключительно на `http://127.0.0.1:8000`.
- **Режим без токена:** переключите **Режим доступа** прямо на главной панели в **Без токена (открыто)** — клиентам понадобится только ссылка (для публичного туннеля рекомендуется оставлять токен включённым).

### 2. Локальный режим `--stdio`
Добавьте в конфиг MCP-клиента (Cursor / Claude Desktop):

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

### 3. Консольный режим `--headless`
```powershell
# Только локальный HTTP на указанном порту
.\universal-os-mcp.exe --headless --no-tunnel --port 8000

# Локальный HTTP без Bearer-токена (открытый режим для доверенных клиентов)
.\universal-os-mcp.exe --headless --no-tunnel --no-auth --port 8000

# Quick Tunnel
.\universal-os-mcp.exe --headless --quick

# Свой домен (Named Tunnel)
.\universal-os-mcp.exe --headless --custom
```

---

## Сборка из исходников

Требования:
- Windows 10/11 (x64) с Microsoft Edge WebView2 Runtime
- Rust stable (`1.92+`, `x86_64-pc-windows-msvc`)
- Visual Studio 2022 Build Tools (Desktop development with C++)

```powershell
# Форматирование, линтер и тесты
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Релизная сборка единого .exe
cargo build --release -p app-gui
# Результат: target\release\universal-os-mcp.exe
```

Сборка без браузерного модуля:

```powershell
cargo build --release -p app-gui --no-default-features
```

---

## Данные и конфигурация

Все данные хранятся в `%LOCALAPPDATA%\UniversalOSMCP` (можно переопределить через `MCP_APP_DIR`):
- `config.json` — режим работы, порт, параметры Cloudflare (`cf_region: "us"` по умолчанию), переключатели групп тулов, лимиты
- `quick_tunnel.yml` — изолированный конфиг для Quick Tunnel (исключает конфликт с `~/.cloudflared/config.yml`)
- `auth_token.txt` — постоянный 256-битный Bearer-токен
- `public_url.txt` — активный URL туннеля (удаляется при остановке и выходе)
- `state.sqlite3` — журнал `tool_audit_log` и персистентные `detached_jobs`
- `bin\cloudflared.exe` — скачанный бинарник `cloudflared` (при использовании фолбэка)

---

## Лицензия

MIT — см. [LICENSE](LICENSE).
