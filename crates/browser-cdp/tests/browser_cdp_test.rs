#[cfg(feature = "browser")]
mod live_tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use axum::Router;
    use axum::response::Html;
    use axum::routing::get;
    use browser_cdp::{BrowserState, register_all};
    use mcp_core::config::{AppConfig, AppPaths};
    use mcp_core::registry::{ToolContext, ToolRegistry};
    use mcp_core::state::StateDb;
    use mcp_core::tools::watchers::WatcherManager;
    use mcp_core::vision_store::VisionStore;
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use win_sys::JobObjectGuard;

    const FIXTURE_HTML: &str = r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>CDP Actionability Fixture</title>
<style>
  body { font-family: Arial, sans-serif; margin: 24px; background: #111827; color: #f9fafb; }
  #wrap { position: relative; display: inline-block; }
  #overlay { position: fixed; inset: 0; background: rgba(0,0,0,0.65); z-index: 999; display: flex; align-items: center; justify-content: center; }
  button, input, select { font-size: 16px; padding: 8px 12px; margin: 6px 0; }
</style>
</head>
<body>
  <h1>CDP Test Page</h1>
  <div id="overlay">Loading overlay...</div>
  <div>
    <label for="name">Name</label>
    <input id="name" aria-label="Name Input" placeholder="Enter name" />
  </div>
  <div>
    <label for="role">Role</label>
    <select id="role" aria-label="Role Select">
      <option value="user">User</option>
      <option value="admin">Admin</option>
    </select>
  </div>
  <div id="wrap">
    <button id="go-btn">Submit Action</button>
  </div>
  <div>
    <button id="ephemeral">Ephemeral Button</button>
    <button id="replace-btn">Replace Ephemeral</button>
  </div>
  <div id="status">idle</div>
  <script>
    setTimeout(() => {
      const ov = document.getElementById('overlay');
      if (ov) ov.remove();
    }, 550);
    document.getElementById('go-btn').addEventListener('click', () => {
      const n = document.getElementById('name').value;
      const r = document.getElementById('role').value;
      document.getElementById('status').textContent = 'submitted:' + n + ':' + r;
    });
    document.getElementById('replace-btn').addEventListener('click', () => {
      const old = document.getElementById('ephemeral');
      if (old) {
        const fresh = document.createElement('button');
        fresh.id = 'ephemeral-new';
        fresh.textContent = 'Brand New Button';
        old.replaceWith(fresh);
      }
    });
  </script>
</body>
</html>"#;

    async fn start_fixture() -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route("/", get(|| async { Html(FIXTURE_HTML) }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/"), task)
    }

    async fn call_tool(
        ctx: &ToolContext,
        reg: &ToolRegistry,
        name: &str,
        args: Value,
    ) -> rmcp::model::CallToolResult {
        let entry = reg
            .get(name)
            .unwrap_or_else(|| panic!("missing tool {name}"));
        (entry.handler)(ctx.clone(), args)
            .await
            .unwrap_or_else(|e| panic!("tool {name} returned Err: {e:#}"))
    }

    fn find_ref(ax_text: &str, needle: &str) -> String {
        for line in ax_text.lines() {
            if line.contains(needle)
                && let Some(start) = line.find("@e")
            {
                let rest = &line[start..];
                let id: String = rest
                    .chars()
                    .take_while(|c| *c == '@' || c.is_ascii_alphanumeric())
                    .collect();
                return id;
            }
        }
        panic!("Ref containing '{needle}' not found in AX tree:\n{ax_text}");
    }

    #[tokio::test]
    async fn live_edge_cdp_ax_actionability_stale_ref_and_cleanup() {
        let td = tempfile::tempdir().unwrap();
        let paths = AppPaths::from_root(td.path());
        paths.ensure_dirs().unwrap();
        let ctx = ToolContext {
            paths,
            config: Arc::new(std::sync::RwLock::new(AppConfig::default())),
            db: Arc::new(StateDb::open_in_memory().unwrap()),
            vision: Arc::new(VisionStore::from_mb(16, 60)),
            watchers: Arc::new(WatcherManager::new()),
            started_at: std::time::Instant::now(),
        };
        let mut reg = ToolRegistry::new();
        let job_obj = Arc::new(JobObjectGuard::new().unwrap());
        let state = BrowserState::new(job_obj);
        register_all(&mut reg, state);

        let (url, srv_task) = start_fixture().await;

        // 1. Open page in real system Edge/Chrome
        let open_res = call_tool(
            &ctx,
            &reg,
            "browser_open",
            json!({ "url": url, "headless": true }),
        )
        .await;
        let open_txt = open_res.content[0].as_text().unwrap().text.as_str();
        assert_ne!(
            open_res.is_error,
            Some(true),
            "browser_open failed: {open_txt}"
        );
        let open_json: Value = serde_json::from_str(open_txt).unwrap();
        let user_data_dir = PathBuf::from(open_json["user_data_dir"].as_str().unwrap());
        assert!(user_data_dir.exists(), "temp profile must exist while open");

        // 2. Snapshot with AX-tree + JPEG screenshot
        let snap_res = call_tool(
            &ctx,
            &reg,
            "browser_snapshot",
            json!({ "include_screenshot": true, "format": "jpeg", "max_nodes": 120 }),
        )
        .await;
        assert_ne!(snap_res.is_error, Some(true));
        let ax_text = snap_res.content[0].as_text().unwrap().text.clone();
        assert!(
            ax_text.contains("image/jpeg"),
            "expected JPEG screenshot: {ax_text}"
        );

        let name_ref = find_ref(&ax_text, "Name Input");
        let role_ref = find_ref(&ax_text, "Role Select");
        let submit_ref = find_ref(&ax_text, "Submit Action");
        let ephemeral_ref = find_ref(&ax_text, "Ephemeral Button");
        let replace_ref = find_ref(&ax_text, "Replace Ephemeral");

        // 3. Auto-wait through 550ms overlay occlusion & fill/select/click
        let fill_res = call_tool(
            &ctx,
            &reg,
            "browser_type",
            json!({ "target": name_ref, "action": "fill", "value": "Alex", "timeout_ms": 5000 }),
        )
        .await;
        assert_ne!(
            fill_res.is_error,
            Some(true),
            "fill failed: {:?}",
            fill_res.content[0].as_text()
        );

        let sel_res = call_tool(
            &ctx,
            &reg,
            "browser_type",
            json!({ "target": role_ref, "action": "select", "value": "admin" }),
        )
        .await;
        assert_ne!(sel_res.is_error, Some(true));

        let clk_res = call_tool(&ctx, &reg, "browser_click", json!({ "target": submit_ref })).await;
        assert_ne!(clk_res.is_error, Some(true));

        let eval_res = call_tool(
            &ctx,
            &reg,
            "browser_eval",
            json!({ "expression": "document.getElementById('status').textContent" }),
        )
        .await;
        let eval_json: Value =
            serde_json::from_str(eval_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert_eq!(eval_json["value"], "submitted:Alex:admin");

        // 4. Stale ref detection after DOM/SPA replacement
        let _ = call_tool(
            &ctx,
            &reg,
            "browser_click",
            json!({ "target": replace_ref }),
        )
        .await;
        let stale_entry = reg.get("browser_click").unwrap();
        let stale_err = (stale_entry.handler)(
            ctx.clone(),
            json!({ "target": ephemeral_ref, "timeout_ms": 2000 }),
        )
        .await
        .expect_err("clicking detached @eN must return an error")
        .to_string();
        assert!(
            stale_err.contains("browser_snapshot"),
            "stale ref error must suggest browser_snapshot: {stale_err}"
        );

        // 5. Performance snapshot
        let perf_res = call_tool(
            &ctx,
            &reg,
            "browser_performance",
            json!({ "sample_ms": 250 }),
        )
        .await;
        let perf_json: Value =
            serde_json::from_str(perf_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert!(
            perf_json["dom_nodes"].as_u64().unwrap_or(0) >= 5,
            "{perf_json}"
        );

        // 6. Close session -> temp --user-data-dir must be cleaned up
        let close_res = call_tool(&ctx, &reg, "browser_close", json!({})).await;
        assert_ne!(close_res.is_error, Some(true));
        assert!(
            !user_data_dir.exists(),
            "temp --user-data-dir should be removed on browser_close: {}",
            user_data_dir.display()
        );

        srv_task.abort();
    }
}
