//! Multi-method constant-time authentication middleware for Axum.
//!
//! Supports:
//! - `Authorization: Bearer <token>` (case-insensitive, tolerates accidental `Bearer Bearer`)
//! - `Authorization: ApiKey <token>` / `Api-Key` / `Token` / `MCP`
//! - `Authorization: Basic <base64(user:pass)>` (checks both `pass` and `user`)
//! - Raw `Authorization: <token>`
//! - API-key headers: `X-API-Key`, `Api-Key`, `X-API-Token`, `X-Auth-Token`,
//!   `X-Access-Token`, `X-MCP-API-Key`, `MCP-API-Key`, plus optional custom header
//! - URL query tokens (optional): `?api_key=`, `?apikey=`, `?token=`, `?access_token=`, `?key=`, `?auth=`
//! - Scoped API keys (Full Access or Read-Only) alongside the master token.

use std::sync::{Arc, RwLock};

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use serde_json::json;
use subtle::ConstantTimeEq;

use crate::config::{ApiKeyEntry, AppConfig};

const STANDARD_API_KEY_HEADERS: &[&str] = &[
    "x-api-key",
    "api-key",
    "x-api-token",
    "x-auth-token",
    "x-access-token",
    "x-mcp-api-key",
    "mcp-api-key",
];

const QUERY_AUTH_KEYS: &[&str] = &["api_key", "apikey", "token", "access_token", "key", "auth"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthMatch {
    pub read_only: bool,
    pub key_name: String,
}

#[derive(Debug, Clone)]
pub struct AuthState {
    pub enabled: bool,
    pub token: String,
    pub allow_query_token: bool,
    pub custom_header: String,
    pub api_keys: Vec<ApiKeyEntry>,
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    bool::from(ab.ct_eq(bb))
}

impl AuthState {
    pub fn new(enabled: bool, token: impl Into<String>) -> Self {
        Self {
            enabled,
            token: token.into().trim().to_string(),
            allow_query_token: true,
            custom_header: String::new(),
            api_keys: Vec::new(),
        }
    }

    pub fn from_config(cfg: &AppConfig, master_token: impl Into<String>) -> Self {
        Self {
            enabled: cfg.auth_enabled,
            token: master_token.into().trim().to_string(),
            allow_query_token: cfg.allow_query_token,
            custom_header: cfg.custom_auth_header.trim().to_ascii_lowercase(),
            api_keys: cfg.api_keys.clone(),
        }
    }

    pub fn sync_from_config(&mut self, cfg: &AppConfig) {
        self.enabled = cfg.auth_enabled;
        self.allow_query_token = cfg.allow_query_token;
        self.custom_header = cfg.custom_auth_header.trim().to_ascii_lowercase();
        self.api_keys = cfg.api_keys.clone();
    }

    pub fn authenticate(&self, candidates: &[String]) -> Option<AuthMatch> {
        if !self.enabled {
            return Some(AuthMatch {
                read_only: false,
                key_name: "open".to_string(),
            });
        }
        let has_any_secret = !self.token.is_empty()
            || self
                .api_keys
                .iter()
                .any(|k| k.enabled && !k.key.trim().is_empty());
        if !has_any_secret {
            return Some(AuthMatch {
                read_only: false,
                key_name: "open".to_string(),
            });
        }

        for candidate in candidates {
            let trimmed = candidate.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !self.token.is_empty() && ct_eq_str(trimmed, &self.token) {
                return Some(AuthMatch {
                    read_only: false,
                    key_name: "master".to_string(),
                });
            }
            for entry in &self.api_keys {
                if entry.enabled {
                    let k = entry.key.trim();
                    if !k.is_empty() && ct_eq_str(trimmed, k) {
                        return Some(AuthMatch {
                            read_only: entry.read_only,
                            key_name: entry.name.clone(),
                        });
                    }
                }
            }
        }
        None
    }

    pub fn verify(&self, provided: &str) -> bool {
        self.authenticate(&[provided.to_string()]).is_some()
    }
}

fn split_auth_scheme(raw: &str) -> Option<(&str, &str)> {
    let idx = raw.find(char::is_whitespace)?;
    let (scheme, rest) = raw.split_at(idx);
    Some((scheme, rest.trim()))
}

fn pct_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn extract_query_auth_pair(query: Option<&str>) -> Option<(String, String)> {
    let q = query?;
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=')?;
        let key_lower = k.trim().to_ascii_lowercase();
        let val_trimmed = v.trim();
        if !val_trimmed.is_empty() && QUERY_AUTH_KEYS.contains(&key_lower.as_str()) {
            return Some((key_lower, val_trimmed.to_string()));
        }
    }
    None
}

pub fn extract_token_candidates(
    headers: &HeaderMap,
    query: Option<&str>,
    allow_query_token: bool,
    custom_header: &str,
) -> Vec<String> {
    let mut out = Vec::new();

    if let Some(raw) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = raw.trim();
        if let Some((scheme, rest)) = split_auth_scheme(trimmed) {
            let lower = scheme.to_ascii_lowercase();
            match lower.as_str() {
                "bearer" => {
                    let tok = match split_auth_scheme(rest) {
                        Some((inner, inner_rest)) if inner.eq_ignore_ascii_case("bearer") => {
                            inner_rest
                        }
                        _ => rest,
                    };
                    if !tok.is_empty() {
                        out.push(tok.to_string());
                    }
                }
                "apikey" | "api-key" | "token" | "mcp" => {
                    if !rest.is_empty() {
                        out.push(rest.to_string());
                    }
                }
                "basic" => {
                    let decoded = STANDARD
                        .decode(rest)
                        .or_else(|_| STANDARD_NO_PAD.decode(rest));
                    if let Ok(bytes) = decoded
                        && let Ok(text) = std::str::from_utf8(&bytes)
                    {
                        if let Some((user, pass)) = text.split_once(':') {
                            if !pass.trim().is_empty() {
                                out.push(pass.trim().to_string());
                            }
                            if !user.trim().is_empty() {
                                out.push(user.trim().to_string());
                            }
                        } else if !text.trim().is_empty() {
                            out.push(text.trim().to_string());
                        }
                    }
                }
                _ => {}
            }
        } else if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }

    for &name in STANDARD_API_KEY_HEADERS {
        if let Some(val) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push(val.to_string());
        }
    }

    let custom_clean = custom_header.trim().to_ascii_lowercase();
    if !custom_clean.is_empty()
        && let Some(val) = headers
            .get(custom_clean.as_str())
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        out.push(val.to_string());
    }

    if allow_query_token && let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                let key_lower = k.trim().to_ascii_lowercase();
                if QUERY_AUTH_KEYS.contains(&key_lower.as_str()) {
                    let decoded = pct_decode(v.trim());
                    if !decoded.trim().is_empty() {
                        out.push(decoded.trim().to_string());
                    }
                }
            }
        }
    }

    out
}

/// Legacy single-header helper kept for backwards compatibility.
pub fn extract_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(raw) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = raw.trim();
        if let Some((scheme, rest)) = split_auth_scheme(trimmed) {
            if scheme.eq_ignore_ascii_case("bearer") {
                let tok = match split_auth_scheme(rest) {
                    Some((inner, inner_rest)) if inner.eq_ignore_ascii_case("bearer") => inner_rest,
                    _ => rest,
                };
                if !tok.is_empty() {
                    return Some(tok);
                }
            } else if matches!(
                scheme.to_ascii_lowercase().as_str(),
                "apikey" | "api-key" | "token" | "mcp"
            ) && !rest.is_empty()
            {
                return Some(rest);
            }
        } else if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    for &name in STANDARD_API_KEY_HEADERS {
        if let Some(val) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(val);
        }
    }
    None
}

fn is_exempt(method: &Method, path: &str) -> bool {
    if method == Method::OPTIONS {
        return true;
    }
    matches!(*method, Method::GET | Method::HEAD)
        && (path == "/health" || path.starts_with("/_vision/"))
}

fn unauthorized_response() -> Response {
    let body = json!({
        "error": "Unauthorized",
        "accepted": [
            "Authorization: Bearer <token>",
            "X-API-Key: <token>",
            "Api-Key: <token>",
            "Authorization: ApiKey <token>",
            "Authorization: Basic <base64(mcp:token)>",
            "?api_key=<token>"
        ]
    })
    .to_string();
    let mut resp = (StatusCode::UNAUTHORIZED, body).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"UniversalOSMCP\", ApiKey"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub async fn bearer_auth_middleware(
    State(auth): State<Arc<RwLock<AuthState>>>,
    mut request: Request,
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
    if !snapshot.enabled {
        return next.run(request).await;
    }
    let candidates = extract_token_candidates(
        request.headers(),
        request.uri().query(),
        snapshot.allow_query_token,
        &snapshot.custom_header,
    );
    match snapshot.authenticate(&candidates) {
        Some(matched) => {
            request.extensions_mut().insert(matched);
            next.run(request).await
        }
        None => unauthorized_response(),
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
            extract_token(&headers_with(header::AUTHORIZATION, "BEARER abc123")),
            Some("abc123")
        );
        assert_eq!(
            extract_token(&headers_with(header::AUTHORIZATION, "Bearer Bearer abc123")),
            Some("abc123")
        );
        assert_eq!(
            extract_token(&headers_with(header::AUTHORIZATION, "ApiKey key_1")),
            Some("key_1")
        );
        assert_eq!(
            extract_token(&headers_with(header::AUTHORIZATION, "Token tok_2")),
            Some("tok_2")
        );
        assert_eq!(
            extract_token(&headers_with(header::AUTHORIZATION, "abc123")),
            Some("abc123")
        );
        for hdr in ["x-api-key", "api-key", "x-auth-token", "x-mcp-api-key"] {
            assert_eq!(
                extract_token(&headers_with(
                    axum::http::HeaderName::from_static(hdr),
                    "key_hdr"
                )),
                Some("key_hdr")
            );
        }
    }

    #[test]
    fn extracts_basic_custom_and_query_tokens() {
        let basic_pass = format!("Basic {}", STANDARD.encode("mcp:secret123"));
        let c1 = extract_token_candidates(
            &headers_with(header::AUTHORIZATION, &basic_pass),
            None,
            false,
            "",
        );
        assert!(c1.contains(&"secret123".to_string()));

        let basic_user = format!("Basic {}", STANDARD.encode("secret123:"));
        let c2 = extract_token_candidates(
            &headers_with(header::AUTHORIZATION, &basic_user),
            None,
            false,
            "",
        );
        assert!(c2.contains(&"secret123".to_string()));

        let c3 = extract_token_candidates(
            &headers_with(
                axum::http::HeaderName::from_static("x-my-custom"),
                "cust_77",
            ),
            None,
            false,
            "X-My-Custom",
        );
        assert!(c3.contains(&"cust_77".to_string()));

        let q_on =
            extract_token_candidates(&HeaderMap::new(), Some("foo=1&api_key=qtok"), true, "");
        assert!(q_on.contains(&"qtok".to_string()));

        let q_off =
            extract_token_candidates(&HeaderMap::new(), Some("foo=1&api_key=qtok"), false, "");
        assert!(q_off.is_empty());

        assert_eq!(
            extract_query_auth_pair(Some("session_id=1&token=xyz")),
            Some(("token".to_string(), "xyz".to_string()))
        );
    }

    #[test]
    fn scoped_read_only_api_key_returns_scope() {
        let mut st = AuthState::new(true, "master_secret");
        st.api_keys.push(ApiKeyEntry {
            id: "1".into(),
            name: "Bot".into(),
            key: "uos_ro_key".into(),
            read_only: true,
            enabled: true,
            created_at: "2026-12-25".into(),
        });
        st.api_keys.push(ApiKeyEntry {
            id: "2".into(),
            name: "Disabled".into(),
            key: "uos_off_key".into(),
            read_only: false,
            enabled: false,
            created_at: "2026-12-25".into(),
        });

        let m = st.authenticate(&["master_secret".into()]).unwrap();
        assert!(!m.read_only);
        assert_eq!(m.key_name, "master");

        let ro = st.authenticate(&["uos_ro_key".into()]).unwrap();
        assert!(ro.read_only);
        assert_eq!(ro.key_name, "Bot");

        assert!(st.authenticate(&["uos_off_key".into()]).is_none());
        assert!(st.authenticate(&["wrong".into()]).is_none());
    }
}
