//! Legacy MCP HTTP+SSE compatibility transport (`GET /sse` + `POST /messages/?session_id=...`).
//!
//! Bridges SSE clients (e.g. Notion and older MCP hosts) into the exact same
//! `rmcp::ServerHandler` used by Streamable HTTP (`/mcp`) and `--stdio`.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Query, State};
use axum::http::{StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures::stream::Stream;
use rmcp::serve_server;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::{Mutex, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use crate::auth::{AuthMatch, extract_query_auth_pair};
use crate::handler::UniversalMcpHandler;

type SessionWriter = Arc<Mutex<tokio::io::WriteHalf<DuplexStream>>>;

#[derive(Clone)]
pub struct SseCompatState {
    pub handler: UniversalMcpHandler,
    sessions: Arc<Mutex<HashMap<String, SessionWriter>>>,
}

impl SseCompatState {
    pub fn new(handler: UniversalMcpHandler) -> Self {
        Self {
            handler,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SessionQuery {
    pub session_id: String,
}

pub async fn handle_sse(
    State(state): State<SseCompatState>,
    auth_match: Option<Extension<AuthMatch>>,
    uri: Uri,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let session_id = Uuid::new_v4().to_string();
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (client_read, client_write) = tokio::io::split(client_io);

    let writer: SessionWriter = Arc::new(Mutex::new(client_write));
    state
        .sessions
        .lock()
        .await
        .insert(session_id.clone(), writer);

    let endpoint_url = match extract_query_auth_pair(uri.query()) {
        Some((k, v)) => format!("/messages/?session_id={session_id}&{k}={v}"),
        None => format!("/messages/?session_id={session_id}"),
    };

    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(64);
    let endpoint_event = Event::default().event("endpoint").data(endpoint_url);
    let _ = tx.send(Ok(endpoint_event)).await;

    let forced_ro = auth_match.is_some_and(|m| m.0.read_only);
    let handler = if forced_ro {
        state.handler.with_forced_read_only(true)
    } else {
        state.handler.clone()
    };
    let sessions_cleanup = Arc::clone(&state.sessions);
    let sid_cleanup = session_id.clone();

    tokio::spawn(async move {
        let server_task = tokio::spawn(async move {
            match serve_server(handler, server_io).await {
                Ok(running) => {
                    let _ = running.waiting().await;
                }
                Err(err) => {
                    tracing::debug!("sse_compat server session ended with error: {err}");
                }
            }
        });

        let mut lines = BufReader::new(client_read).lines();
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                res = lines.next_line() => {
                    match res {
                        Ok(Some(line)) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let evt = Event::default().event("message").data(trimmed);
                            if tx.send(Ok(evt)).await.is_err() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
            }
        }

        sessions_cleanup.lock().await.remove(&sid_cleanup);
        server_task.abort();
    });

    let stream = ReceiverStream::new(rx);
    Sse::new(stream).keep_alive(KeepAlive::default())
}

pub async fn handle_post_message(
    State(state): State<SseCompatState>,
    Query(query): Query<SessionQuery>,
    Json(payload): Json<Value>,
) -> Response {
    let maybe_writer = state.sessions.lock().await.get(&query.session_id).cloned();
    let Some(writer) = maybe_writer else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": "Unknown or closed session_id" })),
        )
            .into_response();
    };

    let Ok(mut encoded) = serde_json::to_string(&payload) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Invalid JSON payload" })),
        )
            .into_response();
    };
    encoded.push('\n');

    let mut guard = writer.lock().await;
    if let Err(err) = guard.write_all(encoded.as_bytes()).await {
        tracing::debug!("sse_compat write failed for {}: {err}", query.session_id);
        drop(guard);
        state.sessions.lock().await.remove(&query.session_id);
        return (
            StatusCode::GONE,
            Json(serde_json::json!({ "error": "Session stream closed" })),
        )
            .into_response();
    }
    let _ = guard.flush().await;

    (StatusCode::ACCEPTED, "Accepted").into_response()
}
