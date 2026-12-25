use std::path::Path;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mcp_core::config::AppPaths;
use serde_json::Value;
use tunnel_mgr::{
    DEFAULT_LOG_RING_CAP, LineAction, LogRingBuffer, TunnelLineState, TunnelLogEntry, TunnelStatus,
    TunnelSupervisor, build_client_configs, build_client_configs_with_auth, build_tunnel_config,
    decode_tunnel_token, extract_quick_tunnel_url, find_cloudflared, process_cf_line,
    write_quick_tunnel_config,
};
use win_sys::JobObjectGuard;

#[test]
fn quick_tunnel_url_extraction() {
    let line = "2026-12-21T12:00:00Z INF |  https://amber-cloud-42.trycloudflare.com  |";
    assert_eq!(
        extract_quick_tunnel_url(line).as_deref(),
        Some("https://amber-cloud-42.trycloudflare.com")
    );
    assert_eq!(
        extract_quick_tunnel_url("https://UPPER-CASE-99.TRYCLOUDFLARE.COM/").as_deref(),
        Some("https://upper-case-99.trycloudflare.com")
    );
    assert_eq!(extract_quick_tunnel_url("no tunnel url here"), None);
}

#[test]
fn decode_token_and_build_single_port_config() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cf_dir = tmp.path();

    let payload = serde_json::json!({
        "a": "acct-test-001",
        "s": "c2VjcmV0LWJ5dGVz",
        "t": "11111111-2222-3333-4444-555555555555"
    });
    let token = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());

    let cred = decode_tunnel_token(&token).expect("decode token");
    assert_eq!(cred.account_tag, "acct-test-001");
    assert_eq!(cred.tunnel_secret, "c2VjcmV0LWJ5dGVz");
    assert_eq!(cred.tunnel_id, "11111111-2222-3333-4444-555555555555");

    std::fs::write(cf_dir.join("tunnel_token.txt"), format!("{token}\n")).unwrap();
    let cfg_path = build_tunnel_config("HTTPS://MCP.EXAMPLE.COM/", 8123, "us", cf_dir)
        .expect("build_tunnel_config");
    assert_eq!(cfg_path, cf_dir.join("config.yml"));

    let cred_file = cf_dir.join("11111111-2222-3333-4444-555555555555.json");
    assert!(cred_file.is_file());
    let cred_json: Value = serde_json::from_slice(&std::fs::read(&cred_file).unwrap()).unwrap();
    assert_eq!(
        cred_json["TunnelID"],
        "11111111-2222-3333-4444-555555555555"
    );

    let yaml = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(yaml.contains("tunnel: 11111111-2222-3333-4444-555555555555"));
    assert!(yaml.contains("region: us"));
    assert!(yaml.contains("hostname: mcp.example.com"));
    assert!(yaml.contains("service: http://127.0.0.1:8123"));
    assert!(yaml.contains("http_status:404"));
    // Single-port architecture: no separate /_vision port rule.
    assert!(!yaml.contains("^/_vision/"));
    assert!(!yaml.contains("8765"));
    // Credentials path uses forward slashes in YAML.
    assert!(!yaml.contains('\\'));
}

#[test]
fn client_config_snippets_are_valid_json() {
    let exe = Path::new(r"C:\Apps\universal-os-mcp.exe");
    let snippets = build_client_configs("https://mcp.example.com/", "tok_abc123", true, Some(exe));
    assert_eq!(snippets.sse_url, "https://mcp.example.com/sse");
    assert_eq!(snippets.mcp_url, "https://mcp.example.com/mcp");
    assert!(snippets.plain_text.contains("Bearer Token"));
    assert!(snippets.plain_text.contains("tok_abc123"));

    let cursor: Value = serde_json::from_str(&snippets.cursor_json).expect("valid cursor json");
    assert_eq!(
        cursor["mcpServers"]["universal-os-mcp"]["url"],
        "https://mcp.example.com/sse"
    );
    assert_eq!(
        cursor["mcpServers"]["universal-os-mcp"]["headers"]["Authorization"],
        "Bearer tok_abc123"
    );

    let claude: Value =
        serde_json::from_str(&snippets.claude_remote_json).expect("valid claude json");
    assert_eq!(
        claude["mcpServers"]["universal-os-mcp"]["url"],
        "https://mcp.example.com/mcp"
    );
    assert_eq!(claude["mcpServers"]["universal-os-mcp"]["type"], "http");

    let stdio: Value = serde_json::from_str(&snippets.local_stdio_json).expect("valid stdio json");
    assert_eq!(
        stdio["mcpServers"]["universal-os-mcp"]["args"],
        serde_json::json!(["--stdio"])
    );

    let vscode: Value = serde_json::from_str(&snippets.vscode_json).expect("valid vscode json");
    assert_eq!(vscode["servers"]["universal-os-mcp"]["type"], "http");
    assert_eq!(
        vscode["servers"]["universal-os-mcp"]["url"],
        "https://mcp.example.com/mcp"
    );
    assert_eq!(
        vscode["servers"]["universal-os-mcp"]["headers"]["Authorization"],
        "Bearer tok_abc123"
    );
    assert!(
        snippets.claude_code_cli.contains(
            "claude mcp add --transport http universal-os-mcp https://mcp.example.com/mcp"
        )
    );
    assert!(snippets.claude_code_cli.contains("Bearer tok_abc123"));
    assert!(
        snippets
            .codex_toml
            .contains("[mcp_servers.universal-os-mcp]")
    );
    assert!(
        snippets
            .codex_toml
            .contains("url = \"https://mcp.example.com/mcp\"")
    );
    assert!(
        snippets
            .codex_toml
            .contains("[mcp_servers.universal-os-mcp.http_headers]")
    );
    assert!(
        snippets
            .codex_toml
            .contains("Authorization = \"Bearer tok_abc123\"")
    );

    let no_auth = build_client_configs("https://mcp.example.com", "ignored", false, Some(exe));
    assert!(no_auth.plain_text.contains("None (disabled)"));
    let no_auth_cursor: Value = serde_json::from_str(&no_auth.cursor_json).unwrap();
    assert!(
        no_auth_cursor["mcpServers"]["universal-os-mcp"]
            .get("headers")
            .is_none()
    );
    let no_auth_vscode: Value = serde_json::from_str(&no_auth.vscode_json).unwrap();
    assert!(
        no_auth_vscode["servers"]["universal-os-mcp"]
            .get("headers")
            .is_none()
    );
    assert!(!no_auth.claude_code_cli.contains("--header"));
    assert!(!no_auth.codex_toml.contains("http_headers"));
}

#[test]
fn tunnel_status_serde_roundtrip() {
    let cases = vec![
        TunnelStatus::Stopped,
        TunnelStatus::Starting,
        TunnelStatus::Running {
            url: "https://mcp.example.com".to_string(),
        },
        TunnelStatus::Reconnecting {
            attempt: 2,
            delay_secs: 9,
            last_error: "exit 1".to_string(),
        },
        TunnelStatus::Error {
            message: "missing cloudflared".to_string(),
        },
    ];
    for case in cases {
        let json = serde_json::to_string(&case).expect("serialize status");
        let back: TunnelStatus = serde_json::from_str(&json).expect("deserialize status");
        assert_eq!(case, back);
    }

    let running_json = serde_json::to_value(TunnelStatus::Running {
        url: "https://mcp.example.com".to_string(),
    })
    .unwrap();
    assert_eq!(running_json["state"], "running");
}

#[test]
fn log_ring_buffer_caps_at_500() {
    let mut ring = LogRingBuffer::new(DEFAULT_LOG_RING_CAP);
    for i in 0..620 {
        ring.push(TunnelLogEntry {
            ts: "12:00:00".to_string(),
            source: "cloudflared".to_string(),
            line: format!("line-{i}"),
        });
    }
    assert_eq!(ring.len(), 500);
    let snap = ring.snapshot();
    assert_eq!(snap.first().unwrap().line, "line-120");
    assert_eq!(snap.last().unwrap().line, "line-619");
}

#[test]
fn find_cloudflared_detects_bin_dir_or_system() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let paths = AppPaths::from_root(tmp.path());
    paths.ensure_dirs().unwrap();

    // Place a dummy file in bin_dir; find_cloudflared should discover it immediately.
    let name = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    let fake = paths.bin_dir.join(name);
    std::fs::write(&fake, b"stub").unwrap();
    let found = find_cloudflared(&paths).expect("find_cloudflared should locate bin_dir exe");
    assert_eq!(found, fake);
}

#[test]
fn quick_tunnel_config_is_isolated_and_supports_region() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let paths = AppPaths::from_root(tmp.path());
    paths.ensure_dirs().unwrap();

    let cfg_path = write_quick_tunnel_config(&paths, "us").expect("write quick config");
    assert_eq!(cfg_path, paths.root.join("quick_tunnel.yml"));
    let yaml = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(yaml.contains("no-autoupdate: true"));
    assert!(yaml.contains("region: us"));
    assert!(!yaml.contains("ingress:"));

    let cfg_auto = write_quick_tunnel_config(&paths, "").expect("write quick auto config");
    let yaml_auto = std::fs::read_to_string(&cfg_auto).unwrap();
    assert!(yaml_auto.contains("no-autoupdate: true"));
    assert!(!yaml_auto.contains("region:"));
    assert!(!yaml_auto.contains("ingress:"));
}

#[test]
fn tunnel_line_state_waits_for_edge_and_falls_back_to_us() {
    let mut st = TunnelLineState::default();
    let act1 = process_cf_line(
        &mut st,
        "INF | https://sample-edge-check.trycloudflare.com |",
        false,
        None,
        true,
    );
    assert_eq!(
        act1,
        LineAction::UrlDiscovered("https://sample-edge-check.trycloudflare.com".to_string())
    );
    assert!(!st.running_announced);

    // 7844 error in auto mode triggers immediate fallback to region=us.
    let act_fb = process_cf_line(
        &mut st,
        "ERR Unable to establish connection dial tcp 127.0.0.1:7844: connectex refused",
        false,
        None,
        true,
    );
    assert_eq!(act_fb, LineAction::FallbackToUs);

    // Once Registered tunnel connection arrives, transition to EdgeReady with the discovered URL.
    let act_ready = process_cf_line(
        &mut st,
        "INF Registered tunnel connection connIndex=0 protocol=http2",
        false,
        None,
        false,
    );
    assert_eq!(
        act_ready,
        LineAction::EdgeReady {
            url: "https://sample-edge-check.trycloudflare.com".to_string()
        }
    );
    assert!(st.running_announced);

    // Subsequent registered connection lines should not re-announce.
    assert_eq!(
        process_cf_line(
            &mut st,
            "INF Registered tunnel connection connIndex=1 protocol=http2",
            false,
            None,
            false,
        ),
        LineAction::None
    );
}

#[test]
fn benign_windows_dns_resolver_errors_do_not_pollute_last_error() {
    let mut st = TunnelLineState::default();
    let act1 = process_cf_line(
        &mut st,
        "2026-12-25T13:53:10Z ERR Failed to initialize DNS local resolver error=\"ParseAddr(\\\"\\\"): unable to parse IP\"",
        false,
        None,
        false,
    );
    assert_eq!(act1, LineAction::None);
    assert!(st.last_error.is_empty());

    let act2 = process_cf_line(
        &mut st,
        "2026-12-25T13:58:10Z ERR Failed to refresh DNS local resolver error=\"ParseAddr(\\\"\\\"): unable to parse IP\"",
        false,
        None,
        false,
    );
    assert_eq!(act2, LineAction::None);
    assert!(st.last_error.is_empty());

    let _ = process_cf_line(
        &mut st,
        "2026-12-25T13:59:00Z ERR fatal origin connection failure",
        false,
        None,
        false,
    );
    assert!(st.last_error.contains("fatal origin connection failure"));
}

#[test]
fn connectivity_precheck_info_lines_do_not_error_or_fallback() {
    let mut st = TunnelLineState::default();
    let lines = [
        "2026-12-25T15:39:34Z INF |  UDP Connectivity  us-region1.v2.argotunnel.com  FAIL    QUIC connection failed               |",
        "2026-12-25T15:39:34Z INF precheck component=\"UDP Connectivity\" details=\"QUIC connection failed\" run_id=abc status=fail target=us-region1.v2.argotunnel.com",
        "2026-12-25T15:39:34Z INF Tip: allow outbound UDP on port 7844 if you want QUIC transport.",
    ];
    for line in lines {
        assert_eq!(
            process_cf_line(&mut st, line, false, None, true),
            LineAction::None
        );
        assert!(
            st.last_error.is_empty(),
            "unexpected last_error for: {line}"
        );
        assert!(!st.fallback_to_us_triggered);
    }
}

#[test]
fn auth_style_snippets_generate_api_key_basic_and_query() {
    let exe = Path::new(r"C:\Apps\universal-os-mcp.exe");

    let api_key = build_client_configs_with_auth(
        "https://mcp.example.com",
        "uos_secret",
        true,
        "api_key",
        "",
        Some(exe),
    );
    let ak_cursor: Value = serde_json::from_str(&api_key.cursor_json).unwrap();
    assert_eq!(
        ak_cursor["mcpServers"]["universal-os-mcp"]["headers"]["X-API-Key"],
        "uos_secret"
    );
    assert!(api_key.claude_code_cli.contains("X-API-Key: uos_secret"));

    let custom = build_client_configs_with_auth(
        "https://mcp.example.com",
        "uos_secret",
        true,
        "api_key",
        "X-My-Token",
        Some(exe),
    );
    let c_vs: Value = serde_json::from_str(&custom.vscode_json).unwrap();
    assert_eq!(
        c_vs["servers"]["universal-os-mcp"]["headers"]["X-My-Token"],
        "uos_secret"
    );

    let basic = build_client_configs_with_auth(
        "https://mcp.example.com",
        "uos_secret",
        true,
        "basic",
        "",
        Some(exe),
    );
    let b_claude: Value = serde_json::from_str(&basic.claude_remote_json).unwrap();
    let hdr = b_claude["mcpServers"]["universal-os-mcp"]["headers"]["Authorization"]
        .as_str()
        .unwrap();
    assert!(hdr.starts_with("Basic "));

    let query = build_client_configs_with_auth(
        "https://mcp.example.com",
        "uos_secret",
        true,
        "query",
        "",
        Some(exe),
    );
    assert_eq!(
        query.mcp_url,
        "https://mcp.example.com/mcp?api_key=uos_secret"
    );
    assert_eq!(
        query.sse_url,
        "https://mcp.example.com/sse?api_key=uos_secret"
    );
    let q_cursor: Value = serde_json::from_str(&query.cursor_json).unwrap();
    assert!(
        q_cursor["mcpServers"]["universal-os-mcp"]
            .get("headers")
            .is_none()
    );
}

#[tokio::test]
async fn supervisor_starts_stopped_and_subscribes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let paths = AppPaths::from_root(tmp.path());
    let job = Arc::new(JobObjectGuard::new().expect("job object"));
    let sup = TunnelSupervisor::new(paths, job);
    assert_eq!(sup.status(), TunnelStatus::Stopped);
    assert!(!sup.is_running());
    assert!(sup.recent_logs().is_empty());
    let _rx = sup.subscribe();
    sup.stop().await;
    assert_eq!(sup.status(), TunnelStatus::Stopped);
}
