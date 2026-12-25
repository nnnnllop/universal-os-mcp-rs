//! CLI argument parser and `--stdio` / `--headless` entrypoints.
//!
//! Under `#![windows_subsystem = "windows"]`:
//! - `--stdio`: NEVER attaches a console; sends all logs strictly to stderr so stdout stays pure JSON-RPC.
//! - `--headless` / `--help` / `--version`: attaches to the parent console on Windows via `AttachConsole`.

use anyhow::{Result, bail};
use mcp_core::config::{AppPaths, load_config};
use mcp_core::server::serve_stdio;
use tracing_subscriber::EnvFilter;
use tunnel_mgr::TunnelEvent;

use crate::runtime::AppRuntime;

/// Parsed process run mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunMode {
    Gui {
        minimized: bool,
    },
    Stdio,
    Headless {
        mode_override: Option<String>,
        port_override: Option<u16>,
        no_tunnel: bool,
        no_auth: bool,
    },
    Help,
    Version,
}

/// Parse command-line arguments (excluding `argv[0]`).
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<RunMode> {
    let mut is_stdio = false;
    let mut is_headless = false;
    let mut minimized = false;
    let mut no_tunnel = false;
    let mut no_auth = false;
    let mut mode_override: Option<String> = None;
    let mut port_override: Option<u16> = None;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(RunMode::Help),
            "-V" | "--version" => return Ok(RunMode::Version),
            "--stdio" => is_stdio = true,
            "--headless" => is_headless = true,
            "--minimized" | "--tray" => minimized = true,
            "--quick" => mode_override = Some("quick".to_string()),
            "--custom" => mode_override = Some("custom".to_string()),
            "--no-tunnel" => no_tunnel = true,
            "--no-auth" => no_auth = true,
            "--port" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--port requires a numeric value"))?;
                let parsed: u16 = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid --port value: '{raw}'"))?;
                if parsed == 0 {
                    bail!("--port must be between 1 and 65535");
                }
                port_override = Some(parsed);
            }
            other => {
                if let Some(raw) = other.strip_prefix("--port=") {
                    let parsed: u16 = raw
                        .parse()
                        .map_err(|_| anyhow::anyhow!("invalid --port value: '{raw}'"))?;
                    if parsed == 0 {
                        bail!("--port must be between 1 and 65535");
                    }
                    port_override = Some(parsed);
                } else {
                    bail!("Unknown argument: '{other}'. Use --help for usage.");
                }
            }
        }
    }

    if is_stdio && is_headless {
        bail!("Cannot combine --stdio and --headless.");
    }
    if minimized && (is_stdio || is_headless) {
        bail!("Cannot combine --minimized/--tray with --stdio or --headless.");
    }
    if is_stdio {
        return Ok(RunMode::Stdio);
    }
    if is_headless {
        return Ok(RunMode::Headless {
            mode_override,
            port_override,
            no_tunnel,
            no_auth,
        });
    }
    Ok(RunMode::Gui { minimized })
}

/// Attach to parent process console when launched from PowerShell/cmd under `windows_subsystem = "windows"`.
pub fn attach_parent_console() {
    #[cfg(windows)]
    {
        // SAFETY: AttachConsole is safe to invoke once during CLI startup; failure simply means
        // no parent console exists (e.g., launched with redirected pipes), which is harmless.
        unsafe {
            let _ = windows::Win32::System::Console::AttachConsole(
                windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }
}

pub fn print_help() {
    attach_parent_console();
    eprintln!(
        "Universal OS MCP v{} (Rust)\n\
         \n\
         Usage:\n\
           universal-os-mcp.exe                 Launch Tauri v2 GUI + system tray (single-instance)\n\
           universal-os-mcp.exe --minimized     Launch silently into system tray (alias: --tray)\n\
           universal-os-mcp.exe --stdio         Run MCP over stdio (parallel instances allowed)\n\
           universal-os-mcp.exe --headless [opts]\n\
         \n\
         Headless options:\n\
           --quick            Use Cloudflare Quick Tunnel (*.trycloudflare.com)\n\
           --custom           Use configured Cloudflare Named Tunnel\n\
           --no-tunnel        Start local HTTP server on 127.0.0.1 only\n\
           --no-auth          Allow connections without a Bearer token\n\
           --port <port>      Override local HTTP port\n\
           -V, --version      Print version\n\
           -h, --help         Show this help",
        mcp_core::version()
    );
}

fn init_stderr_tracing(default_level: &str, ansi: bool) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(ansi)
        .with_env_filter(filter)
        .try_init();
}

/// Run MCP server strictly over stdio. Multiple parallel `--stdio` processes are supported.
pub fn run_stdio() -> Result<()> {
    init_stderr_tracing("warn", false);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        let paths = AppPaths::default_app_paths();
        let runtime = AppRuntime::build(paths, None)?;
        let res = serve_stdio(runtime.handler.clone()).await;
        runtime.shutdown_all().await;
        res
    })
}

/// Run HTTP MCP server + optional Cloudflare Tunnel headlessly until Ctrl+C.
pub fn run_headless(
    mode_override: Option<String>,
    port_override: Option<u16>,
    no_tunnel: bool,
    no_auth: bool,
) -> Result<()> {
    attach_parent_console();
    init_stderr_tracing("info", false);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        let paths = AppPaths::default_app_paths();
        let mut cfg = load_config(&paths);
        if let Some(ref m) = mode_override {
            cfg.mode = m.clone();
        }
        if let Some(p) = port_override {
            cfg.port = p;
        }
        if no_auth {
            cfg.auth_enabled = false;
        }

        let runtime = AppRuntime::build(paths, Some(cfg))?;
        let mut events = runtime.tunnel.subscribe();
        let log_task = tokio::spawn(async move {
            while let Ok(evt) = events.recv().await {
                match evt {
                    TunnelEvent::Status(st) => {
                        tracing::info!(status = ?st, "Tunnel status changed")
                    }
                    TunnelEvent::Log(entry) => {
                        tracing::info!("[{}] {}", entry.source, entry.line);
                    }
                }
            }
        });

        runtime
            .start_stack(!no_tunnel, mode_override.as_deref())
            .await?;

        let snap = runtime.status_snapshot();
        tracing::info!(
            "Headless server ready: {} (tools: {}/{}, auth: {})",
            snap.local_url,
            snap.tools_enabled,
            snap.tools_total,
            snap.auth_enabled
        );
        if !no_tunnel {
            tracing::info!("Waiting for Cloudflare Tunnel URL (press Ctrl+C to stop)...");
        } else {
            tracing::info!("Running in local-only mode (press Ctrl+C to stop)...");
        }

        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("Shutdown signal received; cleaning up...");
        log_task.abort();
        runtime.shutdown_all().await;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| (*i).to_string()).collect()
    }

    #[test]
    fn parses_all_modes() {
        assert_eq!(
            parse_args(s(&[])).unwrap(),
            RunMode::Gui { minimized: false }
        );
        assert_eq!(
            parse_args(s(&["--minimized"])).unwrap(),
            RunMode::Gui { minimized: true }
        );
        assert_eq!(
            parse_args(s(&["--tray"])).unwrap(),
            RunMode::Gui { minimized: true }
        );
        assert_eq!(parse_args(s(&["--stdio"])).unwrap(), RunMode::Stdio);
        assert_eq!(parse_args(s(&["--help"])).unwrap(), RunMode::Help);
        assert_eq!(parse_args(s(&["--version"])).unwrap(), RunMode::Version);
        assert_eq!(
            parse_args(s(&["--headless", "--quick", "--port", "9001"])).unwrap(),
            RunMode::Headless {
                mode_override: Some("quick".to_string()),
                port_override: Some(9001),
                no_tunnel: false,
                no_auth: false,
            }
        );
        assert_eq!(
            parse_args(s(&[
                "--headless",
                "--no-tunnel",
                "--no-auth",
                "--port=18765"
            ]))
            .unwrap(),
            RunMode::Headless {
                mode_override: None,
                port_override: Some(18765),
                no_tunnel: true,
                no_auth: true,
            }
        );
        assert!(parse_args(s(&["--stdio", "--headless"])).is_err());
        assert!(parse_args(s(&["--minimized", "--stdio"])).is_err());
        assert!(parse_args(s(&["--tray", "--headless"])).is_err());
        assert!(parse_args(s(&["--port", "0"])).is_err());
        assert!(parse_args(s(&["--unknown"])).is_err());
    }
}
