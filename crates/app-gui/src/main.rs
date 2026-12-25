#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Universal OS MCP v3.2.0 — single Windows executable supporting:
//! - Default GUI mode (Tauri v2 + system tray + single-instance guard)
//! - `--minimized` / `--tray` (silent launch directly into system tray)
//! - `--stdio` (parallel MCP stdio instances allowed; pure JSON-RPC on stdout)
//! - `--headless` (parent console attached on Windows; Ctrl+C clean shutdown)

mod autostart;
mod cli;
mod gui;
mod runtime;
mod updater;

use cli::RunMode;

fn main() {
    let mode = match cli::parse_args(std::env::args().skip(1)) {
        Ok(m) => m,
        Err(err) => {
            cli::attach_parent_console();
            eprintln!("Argument error: {err:#}");
            std::process::exit(2);
        }
    };

    let is_stdio = matches!(mode, RunMode::Stdio);
    let result = match mode {
        RunMode::Stdio => cli::run_stdio(),
        RunMode::Headless {
            mode_override,
            port_override,
            no_tunnel,
            no_auth,
        } => cli::run_headless(mode_override, port_override, no_tunnel, no_auth),
        RunMode::Help => {
            cli::print_help();
            Ok(())
        }
        RunMode::Version => {
            cli::attach_parent_console();
            eprintln!("universal-os-mcp {}", mcp_core::version());
            Ok(())
        }
        RunMode::Gui { minimized } => gui::run_gui(minimized),
    };

    if let Err(err) = result {
        if !is_stdio {
            cli::attach_parent_console();
        }
        eprintln!("Fatal error: {err:#}");
        std::process::exit(1);
    }
}
