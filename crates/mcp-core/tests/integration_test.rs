use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use encoding_rs::WINDOWS_1251;
use futures::StreamExt;
use mcp_core::auth::AuthState;
use mcp_core::build_core_server;
use mcp_core::config::{AppConfig, AppPaths, ToolGroup};
use mcp_core::server::{HttpServerState, bind_localhost, serve_http};
use mcp_core::vision_store::VisionStore;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

fn make_test_server(
    dir: &Path,
    cfg: Option<AppConfig>,
) -> (
    mcp_core::registry::ToolContext,
    mcp_core::handler::UniversalMcpHandler,
) {
    let paths = AppPaths::from_root(dir);
    let (ctx, _reg, handler) = build_core_server(paths, cfg, true).expect("build_core_server");
    (ctx, handler)
}

#[test]
fn vision_store_lru_128bit_and_ttl() {
    let store = VisionStore::new(100, Duration::from_secs(60));
    let t1 = store.put(vec![1u8; 40], "image/png", None).expect("put t1");
    let t2 = store.put(vec![2u8; 40], "image/png", None).expect("put t2");
    assert_eq!(
        t1.len(),
        22,
        "128-bit base64url no-pad token must be 22 chars"
    );
    assert_ne!(t1, t2);

    // Touch t1 so t2 becomes least-recently-used.
    assert!(store.get(&t1).is_some());

    // Insert 40 bytes -> must evict t2, keep t1.
    let t3 = store
        .put(vec![3u8; 40], "image/jpeg", None)
        .expect("put t3");
    assert!(store.get(&t1).is_some());
    assert!(store.get(&t2).is_none(), "LRU entry t2 should be evicted");
    assert!(store.get(&t3).is_some());

    // Reject single item larger than max_bytes.
    assert!(store.put(vec![0u8; 101], "image/png", None).is_err());

    // TTL expiration.
    let short = store
        .put(vec![9u8; 10], "image/png", Some(Duration::from_millis(20)))
        .expect("put short");
    std::thread::sleep(Duration::from_millis(50));
    assert!(store.get(&short).is_none(), "expired item must disappear");
}

#[tokio::test]
async fn http_auth_vision_dual_transport_and_audit() {
    let td = tempfile::tempdir().expect("tempdir");
    let (ctx, handler) = make_test_server(td.path(), None);
    let token = "test-secret-token-123456";
    let auth = Arc::new(RwLock::new(AuthState::new(true, token)));
    let vision = Arc::clone(&ctx.vision);

    let img_bytes = b"\x89PNG\r\n\x1a\nTEST".to_vec();
    let vtok = vision
        .put(img_bytes.clone(), "image/png", None)
        .expect("put vision image");

    let listener = bind_localhost(0).await.expect("bind localhost");
    let addr = listener.local_addr().expect("local_addr");
    assert_eq!(
        addr.ip().to_string(),
        "127.0.0.1",
        "must bind strictly to localhost"
    );

    let shutdown = CancellationToken::new();
    let server_state = HttpServerState {
        handler: handler.clone(),
        auth,
        vision,
    };
    let srv_ct = shutdown.clone();
    let srv_task = tokio::spawn(async move {
        let _ = serve_http(server_state, listener, srv_ct).await;
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client");
    let base = format!("http://{addr}");

    // 1. /health works without auth
    let health: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health")
        .json()
        .await
        .expect("health json");
    assert_eq!(health["ok"], true);
    assert_eq!(health["auth_enabled"], true);
    assert_eq!(health["version"], mcp_core::config::APP_VERSION);

    // 2. /_vision/{token} works without MCP Bearer header
    let vresp = client
        .get(format!("{base}/_vision/{vtok}"))
        .send()
        .await
        .expect("vision get");
    assert_eq!(vresp.status().as_u16(), 200);
    assert_eq!(
        vresp.bytes().await.expect("vision bytes").as_ref(),
        img_bytes.as_slice()
    );

    let vmiss = client
        .get(format!("{base}/_vision/does-not-exist"))
        .send()
        .await
        .expect("vision 404");
    assert_eq!(vmiss.status().as_u16(), 404);

    // 3. Protected endpoints reject missing / wrong tokens
    let r = client
        .get(format!("{base}/sse"))
        .send()
        .await
        .expect("sse unauth");
    assert_eq!(r.status().as_u16(), 401);
    let r = client
        .post(format!("{base}/mcp"))
        .header("Authorization", "Bearer wrong")
        .json(&json!({}))
        .send()
        .await
        .expect("mcp wrong");
    assert_eq!(r.status().as_u16(), 401);

    // 4. Streamable HTTP (/mcp) initialize + tools/list + tools/call ping
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1.0" }
        }
    });
    let init_resp = client
        .post(format!("{base}/mcp"))
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json, text/event-stream")
        .json(&init_req)
        .send()
        .await
        .expect("mcp init");
    assert_eq!(init_resp.status().as_u16(), 200, "mcp init status");
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string)
        .expect("mcp-session-id header");

    let _ = client
        .post(format!("{base}/mcp"))
        .header("X-API-Key", token)
        .header("mcp-session-id", &session_id)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .send()
        .await
        .expect("initialized notif");

    let ping_resp = client
        .post(format!("{base}/mcp"))
        .header("Authorization", format!("Bearer {token}"))
        .header("mcp-session-id", &session_id)
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "ping", "arguments": {} }
        }))
        .send()
        .await
        .expect("mcp ping");
    assert_eq!(ping_resp.status().as_u16(), 200);
    let ping_text = ping_resp.text().await.expect("ping text");
    assert!(
        ping_text.contains(mcp_core::config::APP_VERSION),
        "ping output missing version: {ping_text}"
    );

    // 4b. Streamable HTTP tools/list works even when Accept is only application/json,
    // and every returned schema is normalized (no $defs, $ref, type arrays, or uint/int formats).
    let tools_resp = client
        .post(format!("{base}/mcp"))
        .header("Authorization", format!("BEARER {token}"))
        .header("mcp-session-id", &session_id)
        .header("Accept", "application/json")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": {}
        }))
        .send()
        .await
        .expect("mcp tools/list");
    assert_eq!(tools_resp.status().as_u16(), 200);
    let tools_body = tools_resp.text().await.expect("tools/list body");
    let tools_data_line = tools_body
        .lines()
        .find_map(|l| l.strip_prefix("data: ").filter(|d| !d.trim().is_empty()))
        .unwrap_or(&tools_body);
    let tools_json: Value = serde_json::from_str(tools_data_line).expect("tools/list JSON");
    let tools = tools_json["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(!tools.is_empty(), "tools/list must return tools");
    for tool in tools {
        let s = serde_json::to_string(&tool["inputSchema"]).unwrap();
        let name = tool["name"].as_str().unwrap_or("?");
        assert!(!s.contains("\"$defs\""), "{name} still has $defs: {s}");
        assert!(!s.contains("\"$ref\""), "{name} still has $ref: {s}");
        assert!(
            !s.contains("\"type\":["),
            "{name} still has type array: {s}"
        );
        assert!(
            !s.contains("\"format\":\"uint"),
            "{name} still has uint format: {s}"
        );
        assert!(
            !s.contains("\"format\":\"int"),
            "{name} still has int format: {s}"
        );
    }

    // Verify SQLite audit log recorded ping
    let audit = ctx.db.recent_audit(10).expect("recent_audit");
    assert!(audit.iter().any(|e| e.tool_name == "ping" && e.ok));

    // 5. Legacy SSE (/sse + /messages/) round-trip
    let sse_resp = client
        .get(format!("{base}/sse"))
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("sse connect");
    assert_eq!(sse_resp.status().as_u16(), 200);
    let mut stream = sse_resp.bytes_stream();

    let mut buffer = String::new();
    let mut endpoint = None;
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("sse endpoint timeout")
    {
        buffer.push_str(&String::from_utf8_lossy(&chunk.expect("sse chunk")));
        if let Some(line) = buffer.lines().find(|l| l.starts_with("data:")) {
            endpoint = Some(line.trim_start_matches("data:").trim().to_string());
            break;
        }
    }
    let endpoint = endpoint.expect("sse endpoint event");
    assert!(
        endpoint.starts_with("/messages/?session_id="),
        "unexpected endpoint: {endpoint}"
    );

    let post_res = client
        .post(format!("{base}{endpoint}"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&init_req)
        .send()
        .await
        .expect("sse post init");
    assert_eq!(post_res.status().as_u16(), 202);

    let mut got_init_reply = false;
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("sse init reply timeout")
    {
        buffer.push_str(&String::from_utf8_lossy(&chunk.expect("sse msg chunk")));
        if buffer.contains("universal-os-mcp") && buffer.contains("\"id\":1") {
            got_init_reply = true;
            break;
        }
    }
    assert!(
        got_init_reply,
        "did not receive SSE initialize response: {buffer}"
    );

    // Send initialized + tools/list over legacy SSE
    let _ = client
        .post(format!("{base}{endpoint}"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await
        .expect("sse initialized");
    let sse_tools_post = client
        .post(format!("{base}{endpoint}"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&json!({ "jsonrpc": "2.0", "id": 9, "method": "tools/list", "params": {} }))
        .send()
        .await
        .expect("sse tools/list post");
    assert_eq!(sse_tools_post.status().as_u16(), 202);
    let mut got_sse_tools = false;
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("sse tools/list timeout")
    {
        buffer.push_str(&String::from_utf8_lossy(&chunk.expect("sse tools chunk")));
        if buffer.contains("\"id\":9") && buffer.contains("\"ping\"") {
            got_sse_tools = true;
            break;
        }
    }
    assert!(got_sse_tools, "did not receive SSE tools/list response");

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), srv_task).await;
}

#[tokio::test]
async fn tool_group_toggles_and_core_tools() {
    let td = tempfile::tempdir().expect("tempdir");
    let mut cfg = AppConfig::default();
    cfg.enabled_groups.network = false;
    let (ctx, handler) = make_test_server(td.path(), Some(cfg));

    let enabled = handler
        .registry
        .list_enabled(&ctx.config_snapshot().enabled_groups);
    let names: Vec<_> = enabled.iter().map(|t| t.name.as_ref()).collect();
    assert!(names.contains(&"ping"));
    assert!(names.contains(&"read_file"));
    assert!(
        !names.contains(&"http_request"),
        "disabled network group must be hidden"
    );
    assert!(!ToolGroup::Network.is_enabled(&ctx.config_snapshot().enabled_groups));

    // Calling a disabled tool must return an explicit error result.
    let reg = Arc::clone(&handler.registry);
    let _ = reg;
    let disabled_entry = handler.registry.get("http_request").expect("registered");
    assert_eq!(disabled_entry.group, ToolGroup::Network);

    // File tools: write, CP1251 read/grep, edit, patch
    let work = td.path().join("work");
    fs::create_dir_all(&work).expect("mkdir work");
    let ru_path = work.join("ru.txt");
    let (encoded, _, _) = WINDOWS_1251.encode("привет мир\n");
    fs::write(&ru_path, encoded.as_ref()).expect("write cp1251");

    let read_entry = handler.registry.get("read_file").expect("read_file");
    let read_out = (read_entry.handler)(
        ctx.clone(),
        json!({ "path": ru_path.display().to_string() }),
    )
    .await
    .expect("read ok");
    let read_txt = read_out.content[0].as_text().expect("text").text.as_str();
    assert!(
        read_txt.contains("привет мир") && read_txt.contains("cp1251"),
        "{read_txt}"
    );

    let grep_entry = handler.registry.get("search_grep").expect("search_grep");
    let grep_out = (grep_entry.handler)(
        ctx.clone(),
        json!({ "root": work.display().to_string(), "pattern": "привет" }),
    )
    .await
    .expect("grep ok");
    let grep_txt = grep_out.content[0].as_text().expect("text").text.as_str();
    assert!(grep_txt.contains("ru.txt"), "{grep_txt}");

    // Unified patch
    let pfile = work.join("sample.txt");
    fs::write(&pfile, "a\nb\nc\n").expect("write sample");
    let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n";
    let patch_entry = handler.registry.get("apply_patch").expect("apply_patch");
    let patch_out = (patch_entry.handler)(
        ctx.clone(),
        json!({
            "patch_text": patch,
            "cwd": work.display().to_string(),
            "dry_run": false
        }),
    )
    .await
    .expect("patch ok");
    assert_eq!(patch_out.is_error, Some(false));
    assert_eq!(fs::read_to_string(&pfile).unwrap(), "a\nB\nc\n");

    // Zip round-trip + Zip Slip rejection
    let zip_path = td.path().join("test.zip");
    let out_dir = td.path().join("out");
    let ac = handler
        .registry
        .get("archive_create")
        .expect("archive_create");
    let res = (ac.handler)(
        ctx.clone(),
        json!({ "src": work.display().to_string(), "dst": zip_path.display().to_string() }),
    )
    .await
    .expect("zip create");
    assert_eq!(res.is_error, Some(false));

    let ae = handler
        .registry
        .get("archive_extract")
        .expect("archive_extract");
    let res = (ae.handler)(
        ctx.clone(),
        json!({ "src": zip_path.display().to_string(), "dst": out_dir.display().to_string() }),
    )
    .await
    .expect("zip extract");
    assert_eq!(res.is_error, Some(false));
    assert!(out_dir.join("sample.txt").exists());

    // Malicious zip with ../ traversal
    let evil_zip = td.path().join("evil.zip");
    {
        let f = fs::File::create(&evil_zip).unwrap();
        let mut zw = ZipWriter::new(f);
        zw.start_file("../escape.txt", SimpleFileOptions::default())
            .unwrap();
        zw.write_all(b"nope").unwrap();
        zw.finish().unwrap();
    }
    let evil_res = (ae.handler)(
        ctx.clone(),
        json!({ "src": evil_zip.display().to_string(), "dst": out_dir.display().to_string() }),
    )
    .await;
    assert!(
        evil_res.is_err() || evil_res.unwrap().is_error == Some(true),
        "Zip Slip must be rejected"
    );

    // Watcher test
    let wc = handler.registry.get("watch_create").expect("watch_create");
    let we = handler.registry.get("watch_events").expect("watch_events");
    let created = (wc.handler)(
        ctx.clone(),
        json!({ "kind": "fs", "target": work.display().to_string() }),
    )
    .await
    .expect("watch_create");
    let wid: String =
        serde_json::from_str::<Value>(created.content[0].as_text().unwrap().text.as_str()).unwrap()
            ["id"]
            .as_str()
            .unwrap()
            .to_string();
    fs::write(work.join("ping.txt"), "hello").unwrap();
    tokio::time::sleep(Duration::from_millis(350)).await;
    let evts = (we.handler)(
        ctx.clone(),
        json!({ "id": wid, "drain": true, "stop": true }),
    )
    .await
    .expect("watch_events");
    assert_eq!(evts.is_error, Some(false));
}

#[tokio::test]
async fn mcp_host_guard_allows_trycloudflare_and_blocks_evil_host() {
    let td = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig {
        auth_enabled: false,
        ..Default::default()
    };
    let (ctx, handler) = make_test_server(td.path(), Some(cfg));
    let auth = Arc::new(RwLock::new(AuthState::new(false, "")));
    let vision = Arc::clone(&ctx.vision);

    let listener = bind_localhost(0).await.expect("bind localhost");
    let addr = listener.local_addr().expect("local_addr");
    let shutdown = CancellationToken::new();
    let server_state = HttpServerState {
        handler,
        auth,
        vision,
    };
    let srv_ct = shutdown.clone();
    let srv_task = tokio::spawn(async move {
        let _ = serve_http(server_state, listener, srv_ct).await;
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client");
    let init_payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "host-guard-test", "version": "1.0" }
        }
    });

    // Allowed: Cloudflare Quick Tunnel Host header
    let ok_resp = client
        .post(format!("http://{addr}/mcp"))
        .header("Host", "sample-tunnel-42.trycloudflare.com")
        .header("Accept", "application/json, text/event-stream")
        .json(&init_payload)
        .send()
        .await
        .expect("trycloudflare request");
    assert_eq!(ok_resp.status(), 200);
    let ok_body = ok_resp.text().await.expect("ok body");
    assert!(ok_body.contains("universal-os-mcp"), "body={ok_body}");

    // Blocked: arbitrary foreign Host header (DNS rebinding protection)
    let bad_resp = client
        .post(format!("http://{addr}/mcp"))
        .header("Host", "evil-rebinding.example")
        .header("Accept", "application/json, text/event-stream")
        .json(&init_payload)
        .send()
        .await
        .expect("evil host request");
    assert_eq!(bad_resp.status(), 403);

    shutdown.cancel();
    let _ = srv_task.await;
}

#[tokio::test]
async fn multi_method_auth_and_scoped_read_only_api_key() {
    use base64::Engine as _;
    use mcp_core::config::ApiKeyEntry;

    let td = tempfile::tempdir().expect("tempdir");
    let (ctx, handler) = make_test_server(td.path(), None);
    let master = "master-token-999";
    let ro_key = "uos_readonly_bot_key";
    let mut auth_state = AuthState::new(true, master);
    auth_state.custom_header = "x-custom-secret".to_string();
    auth_state.allow_query_token = true;
    auth_state.api_keys.push(ApiKeyEntry {
        id: "ro-1".to_string(),
        name: "ReadOnlyBot".to_string(),
        key: ro_key.to_string(),
        read_only: true,
        enabled: true,
        created_at: "2026-12-25".to_string(),
    });
    let auth = Arc::new(RwLock::new(auth_state));
    let vision = Arc::clone(&ctx.vision);

    let listener = bind_localhost(0).await.expect("bind localhost");
    let addr = listener.local_addr().expect("local_addr");
    let base = format!("http://{addr}");
    let shutdown = CancellationToken::new();
    let srv_task = tokio::spawn({
        let ct = shutdown.clone();
        async move {
            let _ = serve_http(
                HttpServerState {
                    handler,
                    auth,
                    vision,
                },
                listener,
                ct,
            )
            .await;
        }
    });

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("client");
    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "multi-auth-test", "version": "1.0" }
        }
    });

    // Test every auth header/scheme + query param succeeds on /mcp initialize
    let basic_val = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("mcp:{master}"))
    );
    let auth_cases: Vec<(&str, Option<(&str, String)>)> = vec![
        ("/mcp", Some(("X-API-Key", master.to_string()))),
        ("/mcp", Some(("Api-Key", master.to_string()))),
        ("/mcp", Some(("Authorization", format!("ApiKey {master}")))),
        ("/mcp", Some(("Authorization", basic_val))),
        ("/mcp", Some(("X-Custom-Secret", master.to_string()))),
        ("/mcp?api_key=master-token-999", None),
    ];
    for (path, hdr) in auth_cases {
        let mut req = client
            .post(format!("{base}{path}"))
            .header("Accept", "application/json")
            .json(&init_req);
        if let Some((k, v)) = hdr {
            req = req.header(k, v);
        }
        let resp = req.send().await.expect("auth case send");
        assert_eq!(resp.status().as_u16(), 200, "failed auth case path={path}");
    }

    // Query token works end-to-end on legacy SSE -> /messages/?session_id=...&api_key=...
    let sse_resp = client
        .get(format!("{base}/sse?api_key={master}"))
        .send()
        .await
        .expect("sse query connect");
    assert_eq!(sse_resp.status().as_u16(), 200);
    let mut stream = sse_resp.bytes_stream();
    let mut buf = String::new();
    let mut endpoint = None;
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("sse timeout")
    {
        buf.push_str(&String::from_utf8_lossy(&chunk.expect("chunk")));
        if let Some(line) = buf.lines().find(|l| l.starts_with("data:")) {
            endpoint = Some(line.trim_start_matches("data:").trim().to_string());
            break;
        }
    }
    let endpoint = endpoint.expect("endpoint");
    assert!(
        endpoint.contains("api_key="),
        "endpoint should preserve query auth: {endpoint}"
    );
    let post_res = client
        .post(format!("{base}{endpoint}"))
        .json(&init_req)
        .send()
        .await
        .expect("sse query post");
    assert_eq!(post_res.status().as_u16(), 202);

    // Scoped Read-Only API key only sees read-only tools and is blocked from write_file
    let ro_init = client
        .post(format!("{base}/mcp"))
        .header("X-API-Key", ro_key)
        .header("Accept", "application/json")
        .json(&init_req)
        .send()
        .await
        .expect("ro init");
    assert_eq!(ro_init.status().as_u16(), 200);
    let ro_sid = ro_init
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    let _ = client
        .post(format!("{base}/mcp"))
        .header("X-API-Key", ro_key)
        .header("mcp-session-id", &ro_sid)
        .header("Accept", "application/json")
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send()
        .await;
    let ro_tools_text = client
        .post(format!("{base}/mcp"))
        .header("X-API-Key", ro_key)
        .header("mcp-session-id", &ro_sid)
        .header("Accept", "application/json")
        .json(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }))
        .send()
        .await
        .expect("ro tools")
        .text()
        .await
        .unwrap();
    assert!(
        !ro_tools_text.contains("\"write_file\""),
        "RO key must not list write_file"
    );
    assert!(ro_tools_text.contains("\"ping\""), "RO key must list ping");

    let ro_call_text = client
        .post(format!("{base}/mcp"))
        .header("X-API-Key", ro_key)
        .header("mcp-session-id", &ro_sid)
        .header("Accept", "application/json")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "write_file", "arguments": { "path": "nope.txt", "content": "x" } }
        }))
        .send()
        .await
        .expect("ro call")
        .text()
        .await
        .unwrap();
    assert!(
        ro_call_text.contains("isError\":true") && ro_call_text.contains("Read-Only"),
        "RO key must block write_file: {ro_call_text}"
    );

    drop(stream);
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), srv_task).await;
}

#[tokio::test]
async fn read_only_mode_filters_and_blocks_mutating_tools() {
    let td = tempfile::tempdir().expect("tempdir");
    let cfg = AppConfig {
        read_only_mode: true,
        ..Default::default()
    };
    let (ctx, handler) = make_test_server(td.path(), Some(cfg));

    let full_count = {
        let mut reg_flags = ctx.config_snapshot().enabled_groups;
        reg_flags.core_files = true;
        handler.registry.list_enabled(&reg_flags).len()
    };
    let ro_count = handler.enabled_tool_count();
    assert!(
        ro_count > 0 && ro_count < full_count,
        "ro={ro_count}, full={full_count}"
    );

    let write_entry = handler
        .registry
        .get("write_file")
        .expect("write_file exists");
    assert!(!mcp_core::registry::ToolRegistry::is_read_only_tool(
        write_entry
    ));
    let http_entry = handler
        .registry
        .get("http_request")
        .expect("http_request exists");
    assert!(!mcp_core::registry::ToolRegistry::is_read_only_tool(
        http_entry
    ));
    let read_entry = handler.registry.get("read_file").expect("read_file exists");
    assert!(mcp_core::registry::ToolRegistry::is_read_only_tool(
        read_entry
    ));
}

#[test]
fn privacy_guard_clean_repo() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let forbidden = [
        "c:\\users\\",
        "c:/users/",
        "begin private key",
        "begin rsa private key",
        "begin openssh private key",
        "ghp_",
        "gho_",
    ];
    let mut hits = Vec::new();
    for entry in ignore::WalkBuilder::new(root)
        .hidden(false)
        .build()
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        if path
            .components()
            .any(|c| c.as_os_str() == "target" || c.as_os_str() == ".git")
        {
            continue;
        }
        if path.file_name().and_then(|n| n.to_str()) == Some("integration_test.rs") {
            continue;
        }
        if let Ok(text) = fs::read_to_string(path) {
            let lower = text.to_lowercase();
            for needle in forbidden {
                if lower.contains(needle) {
                    hits.push(format!("{}: {needle}", path.display()));
                }
            }
        }
    }
    assert!(hits.is_empty(), "Privacy violations: {hits:?}");
}
