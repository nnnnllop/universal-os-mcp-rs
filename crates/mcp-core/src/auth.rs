//! Constant-time Bearer / X-API-Key authentication middleware for Axum.

use std::sync::{Arc, RwLock};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use subtle::ConstantTimeEq;

#[derive(Debug, Clone)]
pub struct AuthState {
    pub enabled: bool,
    pub token: String,
}

impl AuthState {
    pub fn new(enabled: bool, token: impl Into<String>) -> Self {
        Self {
            enabled,
            token: token.into().trim().to_string(),
        }
    }

    pub fn verify(&self, provided: &str) -> bool {
        if !self.enabled || self.token.is_empty() {
            return true;
        }
        let a = provided.as_bytes();
        let b = self.token.as_bytes();
        if a.len() != b.len() {
            return false;
        }
        bool::from(a.ct_eq(b))
    }
}

pub fn extract_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(raw) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let tok = rest.trim();
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_exempt(method: &Method, path: &str) -> bool {
    if method == Method::OPTIONS {
        return true;
    }
    matches!(*method, Method::GET | Method::HEAD)
        && (path == "/health" || path.starts_with("/_vision/"))
}

fn unauthorized_response() -> Response {
    let body = json!({ "error": "Unauthorized" }).to_string();
    let mut resp = (StatusCode::UNAUTHORIZED, body).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"UniversalOSMCP\""),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub async fn bearer_auth_middleware(
    State(auth): State<Arc<RwLock<AuthState>>>,
    request: Request,
    next: Next,
) -> Response {
    if is_exempt(request.method(), request.uri().path()) {
        return next.run(request).await;
    }
    let snapshot = auth
        .read()
        .map(|g| g.clone())
        .unwrap_or_else(|_| AuthState::new(true, ""));
    if !snapshot.enabled || snapshot.token.is_empty() {
        return next.run(request).await;
    }
    match extract_token(request.headers()) {
        Some(tok) if snapshot.verify(tok) => next.run(request).await,
        _ => unauthorized_response(),
    }
}
