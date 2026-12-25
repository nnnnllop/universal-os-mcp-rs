//! Cloudflare Tunnel config generation, token decoding, URL parsing, and client snippets.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use mcp_core::config::atomic_write;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::json;

/// Decoded credentials JSON expected by `cloudflared` (`<TunnelID>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelCredentials {
    #[serde(rename = "AccountTag")]
    pub account_tag: String,
    #[serde(rename = "TunnelSecret")]
    pub tunnel_secret: String,
    #[serde(rename = "TunnelID")]
    pub tunnel_id: String,
}

/// Ready-to-copy client connection snippets for MCP clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientConfigSnippets {
    pub sse_url: String,
    pub mcp_url: String,
    pub plain_text: String,
    pub cursor_json: String,
    pub claude_remote_json: String,
    pub vscode_json: String,
    pub claude_code_cli: String,
    pub codex_toml: String,
    pub local_stdio_json: String,
}

/// Default Cloudflare user config directory (`~/.cloudflared`).
pub fn cf_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".cloudflared")
}

/// Strip scheme/slashes, lowercase, and validate a custom domain hostname.
pub fn clean_hostname(hostname: &str) -> Result<String> {
    let trimmed = hostname.trim().to_ascii_lowercase();
    let no_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(&trimmed);
    let cleaned = no_scheme.trim_end_matches('/').to_string();

    if cleaned.is_empty()
        || !cleaned.contains('.')
        || cleaned.contains('/')
        || cleaned.contains(' ')
        || cleaned.contains('\t')
    {
        bail!("Please provide a valid custom domain (e.g. mcp.example.com).");
    }
    Ok(cleaned)
}

/// Decode a base64/base64url Cloudflare connector token containing `{a, s, t}`.
pub fn decode_tunnel_token(token: &str) -> Result<TunnelCredentials> {
    let cleaned = token.trim();
    if cleaned.is_empty() {
        bail!("Tunnel token is empty.");
    }

    let raw = URL_SAFE_NO_PAD
        .decode(cleaned)
        .or_else(|_| URL_SAFE.decode(cleaned))
        .or_else(|_| STANDARD.decode(cleaned))
        .context("failed to base64-decode Cloudflare tunnel token")?;

    let value: serde_json::Value =
        serde_json::from_slice(&raw).context("tunnel token payload is not valid JSON")?;

    let account_tag = value
        .get("a")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Unexpected tunnel token format (missing 'a')"))?;
    let tunnel_secret = value
        .get("s")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Unexpected tunnel token format (missing 's')"))?;
    let tunnel_id = value
        .get("t")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Unexpected tunnel token format (missing 't')"))?;

    Ok(TunnelCredentials {
        account_tag: account_tag.to_string(),
        tunnel_secret: tunnel_secret.to_string(),
        tunnel_id: tunnel_id.to_string(),
    })
}

/// Generate `<cf_dir>/<tunnel_id>.json` and single-port SSE-friendly `<cf_dir>/config.yml`.
///
/// In v3 Rust, `/mcp`, `/sse`, `/messages`, and `/_vision/{token}` are all served
/// on one loopback port (`http://127.0.0.1:<port>`).
pub fn build_tunnel_config(
    hostname: &str,
    port: u16,
    region: &str,
    cf_dir: &Path,
) -> Result<PathBuf> {
    let clean_host = clean_hostname(hostname)?;
    if port == 0 {
        bail!("Local port must be between 1 and 65535.");
    }

    let token_path = cf_dir.join("tunnel_token.txt");
    if !token_path.is_file() {
        bail!(
            "Missing {}. Run Cloudflare Tunnel setup first.",
            token_path.display()
        );
    }

    let token = fs::read_to_string(&token_path)
        .with_context(|| format!("failed to read {}", token_path.display()))?;
    let cred = decode_tunnel_token(&token)?;

    fs::create_dir_all(cf_dir).with_context(|| format!("failed to create {}", cf_dir.display()))?;

    let cred_path = cf_dir.join(format!("{}.json", cred.tunnel_id));
    let cred_json =
        serde_json::to_vec(&cred).context("failed to serialize tunnel credentials JSON")?;
    atomic_write(&cred_path, &cred_json)?;

    let cred_yaml = cred_path.to_string_lossy().replace('\\', "/");
    let mut lines = vec![
        format!("tunnel: {}", cred.tunnel_id),
        format!("credentials-file: {cred_yaml}"),
    ];
    let clean_region = region.trim();
    if !clean_region.is_empty() {
        lines.push(format!("region: {clean_region}"));
    }
    lines.extend([
        String::new(),
        "ingress:".to_string(),
        format!("  - hostname: {clean_host}"),
        format!("    service: http://127.0.0.1:{port}"),
        "    originRequest:".to_string(),
        "      connectTimeout: 30s".to_string(),
        "      keepAliveTimeout: 90s".to_string(),
        "      keepAliveConnections: 32".to_string(),
        "      disableChunkedEncoding: false".to_string(),
        "      noHappyEyeballs: true".to_string(),
        "  - service: http_status:404".to_string(),
        String::new(),
    ]);

    let config_path = cf_dir.join("config.yml");
    atomic_write(&config_path, lines.join("\r\n").as_bytes())?;
    Ok(config_path)
}

/// Extract a Cloudflare Quick Tunnel URL (`https://<slug>.trycloudflare.com`) from a log line.
pub fn extract_quick_tunnel_url(line: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)https://[a-z0-9-]+\.trycloudflare\.com")
            .expect("valid trycloudflare regex")
    });
    re.find(line)
        .map(|m| m.as_str().trim_end_matches('/').to_ascii_lowercase())
}

/// Build ready-to-paste client configuration snippets for Cursor, Claude, remote HTTP, and local stdio.
pub fn build_client_configs(
    public_base_url: &str,
    token: &str,
    auth_enabled: bool,
    exe_path: Option<&Path>,
) -> ClientConfigSnippets {
    let base = public_base_url.trim().trim_end_matches('/');
    let sse_url = if base.is_empty() {
        String::new()
    } else {
        format!("{base}/sse")
    };
    let mcp_url = if base.is_empty() {
        String::new()
    } else {
        format!("{base}/mcp")
    };

    let use_auth = auth_enabled && !token.trim().is_empty();
    let bearer_header = format!("Bearer {}", token.trim());

    let mut cursor_entry = serde_json::Map::new();
    cursor_entry.insert("url".to_string(), json!(sse_url));
    if use_auth {
        cursor_entry.insert(
            "headers".to_string(),
            json!({ "Authorization": bearer_header }),
        );
    }
    let cursor_json = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "universal-os-mcp": cursor_entry
        }
    }))
    .unwrap_or_default();

    let mut claude_entry = serde_json::Map::new();
    claude_entry.insert("type".to_string(), json!("http"));
    claude_entry.insert("url".to_string(), json!(mcp_url));
    if use_auth {
        claude_entry.insert(
            "headers".to_string(),
            json!({ "Authorization": bearer_header }),
        );
    }
    let claude_remote_json = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "universal-os-mcp": claude_entry
        }
    }))
    .unwrap_or_default();

    let mut vscode_entry = serde_json::Map::new();
    vscode_entry.insert("type".to_string(), json!("http"));
    vscode_entry.insert("url".to_string(), json!(mcp_url));
    if use_auth {
        vscode_entry.insert(
            "headers".to_string(),
            json!({ "Authorization": bearer_header }),
        );
    }
    let vscode_json = serde_json::to_string_pretty(&json!({
        "servers": {
            "universal-os-mcp": vscode_entry
        }
    }))
    .unwrap_or_default();

    let claude_code_cli = if use_auth {
        format!(
            "claude mcp add --transport http universal-os-mcp {mcp_url} --header \"Authorization: {bearer_header}\""
        )
    } else {
        format!("claude mcp add --transport http universal-os-mcp {mcp_url}")
    };

    let mut codex_lines = vec![
        "[mcp_servers.universal-os-mcp]".to_string(),
        format!("url = \"{mcp_url}\""),
    ];
    if use_auth {
        codex_lines.push(String::new());
        codex_lines.push("[mcp_servers.universal-os-mcp.http_headers]".to_string());
        codex_lines.push(format!("Authorization = \"{bearer_header}\""));
    }
    let codex_toml = codex_lines.join("\n");

    let command = exe_path
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "universal-os-mcp.exe".to_string());
    let local_stdio_json = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "universal-os-mcp": {
                "command": command,
                "args": ["--stdio"]
            }
        }
    }))
    .unwrap_or_default();

    let mut lines = vec![format!("MCP URL: {mcp_url}"), format!("SSE URL: {sse_url}")];
    if use_auth {
        lines.push("Auth: Bearer Token".to_string());
        lines.push(format!("Token: {}", token.trim()));
    } else {
        lines.push("Auth: None (disabled)".to_string());
    }
    let plain_text = lines.join("\n");

    ClientConfigSnippets {
        sse_url,
        mcp_url,
        plain_text,
        cursor_json,
        claude_remote_json,
        vscode_json,
        claude_code_cli,
        codex_toml,
        local_stdio_json,
    }
}
