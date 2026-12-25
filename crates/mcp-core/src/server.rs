//! Axum HTTP server (`/mcp`, `/sse`, `/messages/`, `/health`, `/_vision/{token}`)
//! strictly bound to `127.0.0.1:<port>`, plus pure `--stdio` runner.

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use rmcp::serve_server;
use rmcp::transport::io::stdio;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tower_http::cors::{Any, CorsLayer};

use crate::auth::{AuthState, bearer_auth_middleware};
use crate::config::{APP_VERSION, resolve_public_base_url};
use crate::handler::UniversalMcpHandler;
use crate::sse_compat::{SseCompatState, handle_post_message, handle_sse};
use crate::vision_store::VisionStore;

#[derive(Clone)]
pub struct HttpServerState {
    pub handler: UniversalMcpHandler,
    pub auth: Arc<RwLock<AuthState>>,
    pub vision: Arc<VisionStore>,
}

async fn handle_health(State(state): State<HttpServerState>) -> Response {
    let auth_enabled = state.auth.read().map(|a| a.enabled).unwrap_or(true);
    let tools_enabled = state.handler.enabled_tool_count();
    let vision_stats = state.vision.stats();
    Json(json!({
        "ok": true,
        "version": APP_VERSION,
        "auth_enabled": auth_enabled,
        "tools_enabled": tools_enabled,
        "vision_items": vision_stats.items,
        "vision_used_bytes": vision_stats.used_bytes,
    }))
    .into_response()
}

async fn handle_vision_get(
    State(state): State<HttpServerState>,
    method: Method,
    AxumPath(token): AxumPath<String>,
) -> Response {
    let cleaned = token.trim_matches('/');
    if cleaned.is_empty() || cleaned.contains('/') || cleaned.contains("..") {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }
    let Some(item) = state.vision.get(cleaned) else {
        return (StatusCode::NOT_FOUND, "Image link expired or not found").into_response();
    };

    let len = item.data.len();
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(item.data)
    };
    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    let h = resp.headers_mut();
    if let Ok(ct) = HeaderValue::from_str(&item.mime) {
        h.insert(header::CONTENT_TYPE, ct);
    }
    if let Ok(cl) = HeaderValue::from_str(&len.to_string()) {
        h.insert(header::CONTENT_LENGTH, cl);
    }
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store, max-age=0"),
    );
    h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    resp
}

/// Extract normalized lowercase hostname (without port or IPv6 brackets) from `Host` or URI.
fn extract_request_hostname(request: &Request) -> Option<String> {
    let raw = request
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| request.uri().host())?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let host_only = if let Some(rest) = raw.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else if raw.matches(':').count() == 1 {
        raw.split(':').next().unwrap_or(raw)
    } else {
        raw
    };
    Some(host_only.trim().to_ascii_lowercase())
}

fn strip_url_to_host(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    let no_scheme = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let no_path = no_scheme.split('/').next().unwrap_or(no_scheme);
    if let Some(rest) = no_path.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest).to_string()
    } else if no_path.matches(':').count() == 1 {
        no_path.split(':').next().unwrap_or(no_path).to_string()
    } else {
        no_path.to_string()
    }
}

/// DNS-rebinding guard supporting loopback, `*.trycloudflare.com` Quick Tunnels,
/// configured custom hostnames, and the active `public_url.txt` hostname.
async fn host_guard_middleware(
    State(state): State<HttpServerState>,
    request: Request,
    next: Next,
) -> Response {
    if request.method() == Method::OPTIONS || request.uri().path() == "/health" {
        return next.run(request).await;
    }
    let Some(host) = extract_request_hostname(&request) else {
        return (StatusCode::BAD_REQUEST, "Bad Request: missing Host header").into_response();
    };
    let is_local = matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1");
    let is_quick_tunnel =
        host.ends_with(".trycloudflare.com") && host.len() > ".trycloudflare.com".len();
    let cfg = state.handler.ctx.config_snapshot();
    let custom_host = strip_url_to_host(&cfg.hostname);
    let is_custom = !custom_host.is_empty() && host == custom_host;
    let is_active_public = resolve_public_base_url(&state.handler.ctx.paths, &cfg)
        .map(|u| strip_url_to_host(&u))
        .is_some_and(|pub_host| !pub_host.is_empty() && host == pub_host);

    if is_local || is_quick_tunnel || is_custom || is_active_public {
        next.run(request).await
    } else {
        tracing::warn!(host = %host, "rejected request with disallowed Host header");
        (
            StatusCode::FORBIDDEN,
            "Forbidden: Host header is not allowed",
        )
            .into_response()
    }
}

/// Normalize `Accept` header on `/mcp` so clients sending only `application/json`
/// or `*/*` do not get rejected with `406 Not Acceptable` by `rmcp`.
async fn normalize_mcp_accept_middleware(mut request: Request, next: Next) -> Response {
    let path = request.uri().path();
    if path == "/mcp" || path == "/mcp/" {
        let accept = request
            .headers()
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if request.method() == Method::POST {
            if !(accept.contains("application/json") && accept.contains("text/event-stream")) {
                request.headers_mut().insert(
                    header::ACCEPT,
                    HeaderValue::from_static("application/json, text/event-stream"),
                );
            }
        } else if request.method() == Method::GET && !accept.contains("text/event-stream") {
            request.headers_mut().insert(
                header::ACCEPT,
                HeaderValue::from_static("text/event-stream"),
            );
        }
    }
    next.run(request).await
}

/// Build the complete Axum router with Streamable HTTP (`/mcp`), legacy SSE (`/sse`),
/// `/health`, `/_vision/{token}`, CORS, dynamic Host guard, and constant-time Bearer auth middleware.
pub fn build_router(state: HttpServerState, shutdown: CancellationToken) -> Router {
    let factory_handler = state.handler.clone();
    let streamable_cfg = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(true)
        .with_allowed_hosts(Vec::<String>::new())
        .with_cancellation_token(shutdown);
    let streamable_service = StreamableHttpService::new(
        move || Ok(factory_handler.clone()),
        Arc::new(LocalSessionManager::default()),
        streamable_cfg,
    );

    let sse_state = SseCompatState::new(state.handler.clone());
    let sse_router = Router::new()
        .route("/sse", get(handle_sse))
        .route("/messages/", post(handle_post_message))
        .route("/messages", post(handle_post_message))
        .with_state(sse_state);

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any)
        .expose_headers([
            axum::http::HeaderName::from_static("mcp-session-id"),
            axum::http::HeaderName::from_static("mcp-protocol-version"),
        ]);

    Router::new()
        .route("/health", get(handle_health).head(handle_health))
        .route(
            "/_vision/{token}",
            get(handle_vision_get).head(handle_vision_get),
        )
        .nest_service("/mcp", streamable_service)
        .merge(sse_router)
        .with_state(state.clone())
        .layer(middleware::from_fn(normalize_mcp_accept_middleware))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state.auth),
            bearer_auth_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            host_guard_middleware,
        ))
        .layer(cors)
}

/// Bind strictly to `127.0.0.1:<port>` (never `0.0.0.0`) and serve until `shutdown` fires.
pub async fn bind_localhost(port: u16) -> Result<tokio::net::TcpListener> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind strictly to {addr}"))
}

pub async fn serve_http(
    state: HttpServerState,
    listener: tokio::net::TcpListener,
    shutdown: CancellationToken,
) -> Result<()> {
    let local_addr = listener.local_addr()?;
    let app = build_router(state, shutdown.child_token());
    tracing::info!("Universal OS MCP v{APP_VERSION} listening on http://{local_addr}");
    tracing::info!("  Streamable HTTP : http://{local_addr}/mcp");
    tracing::info!("  Legacy SSE      : http://{local_addr}/sse");
    tracing::info!("  Health          : http://{local_addr}/health");
    tracing::info!("  Vision store    : http://{local_addr}/_vision/{{token}}");

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
        })
        .await
        .context("Axum HTTP server failed")
}

/// Serve MCP strictly over stdio. Callers MUST direct all tracing logs to stderr/file.
pub async fn serve_stdio(handler: UniversalMcpHandler) -> Result<()> {
    let running = serve_server(handler, stdio())
        .await
        .map_err(|e| anyhow::anyhow!("stdio server initialization failed: {e}"))?;
    running
        .waiting()
        .await
        .map_err(|e| anyhow::anyhow!("stdio server error: {e}"))?;
    Ok(())
}
