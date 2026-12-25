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

fn split_auth_scheme(raw: &str) -> Option<(&str, &str)> {
    let idx = raw.find(char::is_whitespace)?;
    let (scheme, rest) = raw.split_at(idx);
    Some((scheme, rest.trim()))
}

pub fn extract_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(raw) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = raw.trim();
        if let Some((scheme, rest)) = split_auth_scheme(trimmed) {
            if scheme.eq_ignore_ascii_case("bearer") {
                // Gracefully handle accidental doubled prefix: "Bearer Bearer <token>".
                let tok = match split_auth_scheme(rest) {
                    Some((inner_scheme, inner_rest))
                        if inner_scheme.eq_ignore_ascii_case("bearer") =>
                    {
                        inner_rest
                    }
                    _ => rest,
                };
                if !tok.is_empty() {
                    return Some(tok);
                }
            }
        } else if !trimmed.is_empty() {
            // Clients that paste raw token into Authorization without "Bearer ".
            return Some(trimmed);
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
    let snapshot = match auth.read() {
        Ok(guard) => guard.clone(),
        Err(_) => {
            tracing::error!("auth state lock poisoned; failing closed");
            return unauthorized_response();
        }
    };
    if !snapshot.enabled || snapshot.token.is_empty() {
        return next.run(request).await;
    }
    match extract_token(request.headers()) {
        Some(tok) if snapshot.verify(tok) => next.run(request).await,
        _ => unauthorized_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers_with(name: axum::http::HeaderName, value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(name, HeaderValue::from_str(value).unwrap());
        h
    }

    #[test]
    fn extracts_flexible_bearer_and_api_key_headers() {
        assert_eq!(
            extract_token(&headers_with(header::AUTHORIZATION, "Bearer abc123")),
            Some("abc123")
        );
        assert_eq!(
            extract_token(&headers_with(header::AUTHORIZATION, "bearer abc123")),
            Some("abc123")
        );
        assert_eq!(
            extract_token(&headers_with(header::AUTHORIZATION, "BEARER abc123")),
            Some("abc123")
        );
        assert_eq!(
            extract_token(&headers_with(header::AUTHORIZATION, "Bearer Bearer abc123")),
            Some("abc123")
        );
        assert_eq!(
            extract_token(&headers_with(header::AUTHORIZATION, "abc123")),
            Some("abc123")
        );
        assert_eq!(
            extract_token(&headers_with(
                axum::http::HeaderName::from_static("x-api-key"),
                "abc123"
            )),
            Some("abc123")
        );
        assert_eq!(
            extract_token(&headers_with(header::AUTHORIZATION, "Basic abc123")),
            None
        );
        assert!(!AuthState::new(true, "abc123").verify("wrong"));
        assert!(AuthState::new(true, "abc123").verify("abc123"));
    }
}
