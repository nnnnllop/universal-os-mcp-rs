use std::sync::Arc;
use std::time::Duration;

use encoding_rs::IBM866;
use mcp_core::config::AppPaths;
use mcp_core::registry::{ToolContext, ToolRegistry};
use mcp_core::state::StateDb;
use mcp_core::tools::watchers::WatcherManager;
use mcp_core::vision_store::VisionStore;
use serde_json::{Value, json};
use win_sys::{
    BoundedRingBuffer, ProcessLiveness, WinSysState, decode_console_bytes,
    get_process_creation_time, is_same_process_alive, register_all,
};

fn build_test_harness(root: &std::path::Path) -> (ToolContext, ToolRegistry) {
    let paths = AppPaths::from_root(root);
    paths.ensure_dirs().unwrap();
    let ctx = ToolContext {
        paths,
        config: Arc::new(std::sync::RwLock::new(
            mcp_core::config::AppConfig::default(),
        )),
        db: Arc::new(StateDb::open_in_memory().unwrap()),
        vision: Arc::new(VisionStore::from_mb(8, 60)),
        watchers: Arc::new(WatcherManager::new()),
        started_at: std::time::Instant::now(),
    };
    let mut reg = ToolRegistry::new();
    let state = WinSysState::new().expect("WinSysState::new");
    register_all(&mut reg, state);
    (ctx, reg)
}

async fn call_json(ctx: &ToolContext, reg: &ToolRegistry, name: &str, args: Value) -> Value {
    let entry = reg
        .get(name)
        .unwrap_or_else(|| panic!("tool {name} not registered"));
    let res = (entry.handler)(ctx.clone(), args)
        .await
        .unwrap_or_else(|e| panic!("tool {name} returned Err: {e:#}"));
    let txt = res.content[0]
        .as_text()
        .expect("text content")
        .text
        .as_str();
    assert_ne!(res.is_error, Some(true), "tool {name} failed: {txt}");
    serde_json::from_str(txt).unwrap_or_else(|_| json!({ "raw": txt }))
}

#[test]
fn ring_buffer_and_cp866_decoding() {
    let mut rb = BoundedRingBuffer::new(1024);
    rb.push(&vec![b'A'; 800]);
    rb.push(&vec![b'B'; 500]);
    assert!(rb.truncated());
    assert_eq!(rb.len(), 1024);
    assert_eq!(rb.total_written(), 1300);
    let tail = rb.read_tail(500);
    assert!(tail.iter().all(|&b| b == b'B'));

    let mut cur = 0u64;
    let unread = rb.drain_unread(&mut cur, 2000);
    assert_eq!(unread.len(), 1024);
    assert_eq!(cur, 1300);
    assert!(rb.drain_unread(&mut cur, 100).is_empty());

    let (cp866_bytes, _, _) = IBM866.encode("Привет из cmd.exe");
    let (decoded, enc) = decode_console_bytes(cp866_bytes.as_ref());
    assert_eq!(enc, "cp866");
    assert_eq!(decoded, "Привет из cmd.exe");

    let (u8_dec, u8_enc) = decode_console_bytes("Привет UTF-8".as_bytes());
    assert_eq!(u8_enc, "utf-8");
    assert_eq!(u8_dec, "Привет UTF-8");
}

#[test]
fn pid_recycling_detection() {
    let self_pid = std::process::id();
    let ct = get_process_creation_time(self_pid).expect("self creation time");
    assert!(ct > 0);
    assert_eq!(
        is_same_process_alive(self_pid, Some(ct)),
        ProcessLiveness::Alive { creation_time: ct }
    );
    assert_eq!(
        is_same_process_alive(self_pid, Some(ct.wrapping_add(1))),
        ProcessLiveness::PidRecycled {
            actual_creation_time: ct
        }
    );
}

#[tokio::test]
async fn jobs_detached_and_conpty_work() {
    let td = tempfile::tempdir().unwrap();
    let (ctx, reg) = build_test_harness(td.path());

    // 1. Sync run_command
    let out = call_json(
        &ctx,
        &reg,
        "run_command",
        json!({ "command": "echo winsys-ok", "wait_seconds": 8 }),
    )
    .await;
    assert_eq!(out["status"], "finished");
    assert_eq!(out["exit_code"], 0);
    assert!(
        out["stdout"].as_str().unwrap_or("").contains("winsys-ok"),
        "{out}"
    );

    // 2. Background handoff + terminate
    let bg = call_json(
        &ctx,
        &reg,
        "run_command",
        json!({ "command": "ping -n 30 127.0.0.1 >nul", "wait_seconds": 1 }),
    )
    .await;
    let job_id = bg["job_id"].as_str().unwrap().to_string();
    assert_eq!(bg["handoff"], true, "{bg}");
    let term = call_json(&ctx, &reg, "job_terminate", json!({ "job_id": job_id })).await;
    assert_eq!(term["job_id"], job_id);

    // 3. Detached job start -> inspect -> terminate -> forget
    let det = call_json(
        &ctx,
        &reg,
        "detached_job_start",
        json!({ "command": "echo det-ok & ping -n 20 127.0.0.1 >nul" }),
    )
    .await;
    let det_id = det["id"].as_str().unwrap().to_string();
    assert!(det["creation_time"].as_i64().unwrap_or(0) > 0, "{det}");

    let insp = call_json(&ctx, &reg, "detached_job_inspect", json!({ "id": det_id })).await;
    assert_eq!(insp["status"], "running", "{insp}");
    let _ = call_json(
        &ctx,
        &reg,
        "detached_job_terminate",
        json!({ "id": det_id }),
    )
    .await;
    let fg = call_json(&ctx, &reg, "detached_job_forget", json!({ "id": det_id })).await;
    assert_eq!(fg["removed"], true);

    // 4. ConPTY terminal create -> write -> read -> close
    let pty = call_json(
        &ctx,
        &reg,
        "terminal_create",
        json!({ "shell": "cmd", "cols": 100, "rows": 24 }),
    )
    .await;
    let tid = pty["terminal_id"].as_str().unwrap().to_string();
    let _ = call_json(
        &ctx,
        &reg,
        "terminal_write",
        json!({ "terminal_id": tid, "data": "echo conpty-hello-42\r\n" }),
    )
    .await;

    let mut seen = String::new();
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let rd = call_json(
            &ctx,
            &reg,
            "terminal_read",
            json!({ "terminal_id": tid, "unread_only": true }),
        )
        .await;
        seen.push_str(rd["output"].as_str().unwrap_or(""));
        if seen.contains("conpty-hello-42") {
            break;
        }
    }
    let _ = call_json(&ctx, &reg, "terminal_close", json!({ "terminal_id": tid })).await;
    assert!(
        seen.contains("conpty-hello-42"),
        "ConPTY output missing marker: {seen}"
    );
}

#[tokio::test]
async fn process_pe_diagnostics_and_admin_tools() {
    let td = tempfile::tempdir().unwrap();
    let (ctx, reg) = build_test_harness(td.path());

    // Self process inspection
    let self_pid = std::process::id();
    let insp = call_json(
        &ctx,
        &reg,
        "process_inspect",
        json!({
            "pid": self_pid,
            "include_modules": true,
            "include_threads": true,
            "include_handles": true,
            "include_connections": true
        }),
    )
    .await;
    assert!(insp["modules"]["count"].as_u64().unwrap_or(0) > 0, "{insp}");
    assert!(insp["threads"]["count"].as_u64().unwrap_or(0) > 0, "{insp}");
    assert!(
        insp["handles"]["handle_count"].as_u64().unwrap_or(0) > 0,
        "{insp}"
    );

    // Protected PID 4 must return gracefully (never panic/abort)
    let sys_proc = call_json(
        &ctx,
        &reg,
        "process_inspect",
        json!({ "pid": 4, "include_modules": true, "include_handles": true }),
    )
    .await;
    assert_eq!(sys_proc["pid"], 4);

    // PE inspection on cmd.exe
    let cmd_exe = format!(
        "{}\\System32\\cmd.exe",
        std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string())
    );
    let pe = call_json(&ctx, &reg, "inspect_pe", json!({ "path": cmd_exe })).await;
    assert!(
        pe["architecture"].as_str().unwrap_or("").contains("x64"),
        "{pe}"
    );

    // Resource snapshot with DXGI GPUs
    let snap = call_json(
        &ctx,
        &reg,
        "resource_snapshot",
        json!({ "sample_ms": 100, "top_n": 5 }),
    )
    .await;
    assert!(snap["total_memory_mb"].as_u64().unwrap_or(0) > 0, "{snap}");
    assert!(snap["processes"].as_array().is_some_and(|a| !a.is_empty()));

    // Network info
    let net = call_json(&ctx, &reg, "network_info", json!({})).await;
    assert!(net["interfaces"].as_array().is_some());

    // Registry read (HKCU\Environment)
    let reg_out = call_json(
        &ctx,
        &reg,
        "registry_query",
        json!({ "hive": "HKCU", "path": "Environment" }),
    )
    .await;
    assert!(reg_out["values"].is_object(), "{reg_out}");

    // Service query
    let svc = call_json(&ctx, &reg, "service_query", json!({ "max_results": 5 })).await;
    assert!(svc["count"].as_u64().unwrap_or(0) > 0, "{svc}");

    // Event log query (Application)
    let evt = call_json(
        &ctx,
        &reg,
        "event_log_query",
        json!({ "channel": "Application", "max_events": 3 }),
    )
    .await;
    assert!(
        evt["events_xml"].is_array() || evt["access_denied"] == true,
        "{evt}"
    );
}
