//! Cloudflare Tunnel manager crate (`tunnel-mgr`):
//! - `cloudflared.exe` discovery and zero-console-flash installer (`winget` + HTTPS fallback)
//! - Single-port ingress config generator, token decoder, Quick Tunnel URL parser, and client snippets
//! - Guided 4-step Custom Domain Named Tunnel setup wizard
//! - `TunnelSupervisor` bound to `JobObjectGuard` (`KILL_ON_JOB_CLOSE`) with structured status,
//!   bounded log ring buffer, broadcast events, and exponential backoff restarts

pub mod cloudflared;
pub mod config_gen;
pub mod supervisor;
pub mod wizard;

pub use cloudflared::{
    CLOUDFLARED_DOWNLOAD_URL, CREATE_NO_WINDOW, find_cloudflared, find_in_path, install_cloudflared,
};
pub use config_gen::{
    ClientConfigSnippets, TunnelCredentials, build_client_configs, build_client_configs_with_auth,
    build_tunnel_config, cf_dir, clean_hostname, decode_tunnel_token, extract_quick_tunnel_url,
};
pub use supervisor::{
    DEFAULT_LOG_RING_CAP, LineAction, LogRingBuffer, TunnelEvent, TunnelLaunchConfig,
    TunnelLineState, TunnelLogEntry, TunnelStatus, TunnelSupervisor, process_cf_line,
    write_quick_tunnel_config,
};
pub use wizard::{SetupResult, setup_custom_domain_tunnel};

pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
