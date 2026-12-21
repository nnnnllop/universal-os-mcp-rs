//! Network tools: HTTP client, DNS lookup, TCP connectivity test, TLS cert inspection, and route trace.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use reqwest::Method;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::net::{TcpStream, lookup_host};
use tokio::process::Command;
use tokio_rustls::TlsConnector;
use x509_parser::prelude::{FromDer, GeneralName, ParsedExtension, X509Certificate};

use crate::config::ToolGroup;
use crate::registry::{ToolContext, ToolRegistry, json_ok, read_only_ann, text_ok};
use crate::tools::files::looks_binary;

static RUSTLS_INIT: Once = Once::new();

fn ensure_rustls_provider() {
    RUSTLS_INIT.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HttpRequestParams {
    pub url: String,
    /// HTTP method (default `GET`).
    pub method: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    pub body: Option<String>,
    pub timeout_secs: Option<u64>,
    pub max_response_bytes: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DnsLookupParams {
    pub host: String,
    pub port: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TcpTestParams {
    pub host: String,
    pub port: u16,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TlsInspectParams {
    pub host: String,
    pub port: Option<u16>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RouteTraceParams {
    pub host: String,
    pub max_hops: Option<u8>,
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_async(
        ToolGroup::Network,
        "http_request",
        "Perform an HTTP/HTTPS request with timeout and safe binary handling.",
        read_only_ann(),
        |_ctx: ToolContext, p: HttpRequestParams| async move {
            ensure_rustls_provider();
            let method = p
                .method
                .as_deref()
                .unwrap_or("GET")
                .parse::<Method>()
                .context("invalid HTTP method")?;
            let timeout = Duration::from_secs(p.timeout_secs.unwrap_or(15).clamp(1, 120));
            let client = reqwest::Client::builder().timeout(timeout).build()?;
            let mut req = client.request(method, &p.url);
            if let Some(hdrs) = p.headers {
                for (k, v) in hdrs {
                    req = req.header(&k, &v);
                }
            }
            if let Some(body) = p.body {
                req = req.body(body);
            }
            let started = Instant::now();
            let resp = req.send().await.context("HTTP request failed")?;
            let status = resp.status();
            let headers: HashMap<String, String> = resp
                .headers()
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string(),
                        v.to_str().unwrap_or("<non-utf8>").to_string(),
                    )
                })
                .collect();
            let bytes = resp.bytes().await?;
            let cap = p.max_response_bytes.unwrap_or(64 * 1024).min(512 * 1024);
            let truncated = bytes.len() > cap;
            let slice = &bytes[..bytes.len().min(cap)];
            let body_val = if looks_binary(slice) {
                format!("<binary payload: {} bytes>", bytes.len())
            } else {
                String::from_utf8_lossy(slice).into_owned()
            };
            json_ok(&json!({
                "status": status.as_u16(),
                "status_text": status.canonical_reason().unwrap_or(""),
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "headers": headers,
                "content_length": bytes.len(),
                "truncated": truncated,
                "body": body_val,
            }))
        },
    );

    registry.register_async(
        ToolGroup::Network,
        "dns_lookup",
        "Resolve a hostname to IPv4/IPv6 addresses.",
        read_only_ann(),
        |_ctx: ToolContext, p: DnsLookupParams| async move {
            let port = p.port.unwrap_or(80);
            let addrs: Vec<String> = lookup_host((p.host.as_str(), port))
                .await
                .with_context(|| format!("DNS lookup failed for {}", p.host))?
                .map(|a| a.ip().to_string())
                .collect();
            json_ok(&json!({ "host": p.host, "addresses": addrs }))
        },
    );

    registry.register_async(
        ToolGroup::Network,
        "tcp_test",
        "Test TCP connectivity to host:port and measure connect latency.",
        read_only_ann(),
        |_ctx: ToolContext, p: TcpTestParams| async move {
            let timeout = Duration::from_secs(p.timeout_secs.unwrap_or(5).clamp(1, 30));
            let started = Instant::now();
            match tokio::time::timeout(timeout, TcpStream::connect((p.host.as_str(), p.port))).await
            {
                Ok(Ok(stream)) => {
                    let peer = stream.peer_addr().ok().map(|a| a.to_string());
                    json_ok(&json!({
                        "ok": true,
                        "host": p.host,
                        "port": p.port,
                        "peer": peer,
                        "latency_ms": started.elapsed().as_millis() as u64,
                    }))
                }
                Ok(Err(err)) => json_ok(&json!({
                    "ok": false,
                    "host": p.host,
                    "port": p.port,
                    "error": err.to_string(),
                })),
                Err(_) => json_ok(&json!({
                    "ok": false,
                    "host": p.host,
                    "port": p.port,
                    "error": format!("timed out after {}s", timeout.as_secs()),
                })),
            }
        },
    );

    registry.register_async(
        ToolGroup::Network,
        "tls_inspect",
        "Inspect a remote server's TLS certificate (subject, issuer, SANs, validity dates).",
        read_only_ann(),
        |_ctx: ToolContext, p: TlsInspectParams| async move {
            ensure_rustls_provider();
            let port = p.port.unwrap_or(443);
            let timeout = Duration::from_secs(p.timeout_secs.unwrap_or(10).clamp(1, 30));

            let mut root_store = RootCertStore::empty();
            root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let provider = rustls::crypto::CryptoProvider::get_default()
                .cloned()
                .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
            let config = ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .context("invalid TLS protocol versions")?
                .with_root_certificates(root_store)
                .with_no_client_auth();
            let connector = TlsConnector::from(Arc::new(config));
            let server_name = ServerName::try_from(p.host.clone())
                .map_err(|_| anyhow::anyhow!("Invalid DNS server name: {}", p.host))?;

            let tcp = tokio::time::timeout(timeout, TcpStream::connect((p.host.as_str(), port)))
                .await
                .context("TCP connect timed out")?
                .context("TCP connect failed")?;
            let tls = tokio::time::timeout(timeout, connector.connect(server_name, tcp))
                .await
                .context("TLS handshake timed out")?
                .context("TLS handshake failed")?;

            let (_, conn) = tls.get_ref();
            let certs = conn
                .peer_certificates()
                .context("server returned no TLS certificates")?;
            let leaf_der = certs.first().context("empty certificate chain")?;
            let (_, cert) = X509Certificate::from_der(leaf_der.as_ref())
                .context("failed to parse X.509 certificate")?;

            let mut sans = Vec::new();
            for ext in cert.extensions() {
                if let ParsedExtension::SubjectAlternativeName(san) = ext.parsed_extension() {
                    for name in &san.general_names {
                        if let GeneralName::DNSName(dns) = name {
                            sans.push((*dns).to_string());
                        }
                    }
                }
            }

            json_ok(&json!({
                "host": p.host,
                "port": port,
                "subject": cert.subject().to_string(),
                "issuer": cert.issuer().to_string(),
                "not_before": cert.validity().not_before.to_rfc2822().unwrap_or_default(),
                "not_after": cert.validity().not_after.to_rfc2822().unwrap_or_default(),
                "is_valid_now": cert.validity().is_valid(),
                "san_dns": sans,
                "chain_len": certs.len(),
            }))
        },
    );

    registry.register_async(
        ToolGroup::Network,
        "route_trace",
        "Trace the network route to a host using system tracert/traceroute with a timeout.",
        read_only_ann(),
        |_ctx: ToolContext, p: RouteTraceParams| async move {
            let hops = p.max_hops.unwrap_or(15).clamp(1, 30);
            #[cfg(windows)]
            let mut cmd = {
                let mut c = Command::new("tracert");
                c.args(["-d", "-h", &hops.to_string(), "-w", "1000", &p.host]);
                c.creation_flags(0x0800_0000);
                c
            };
            #[cfg(not(windows))]
            let mut cmd = {
                let mut c = Command::new("traceroute");
                c.args(["-n", "-m", &hops.to_string(), &p.host]);
                c
            };
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
                .await
                .context("route_trace timed out after 30s")?
                .context("failed to spawn traceroute")?;
            let text = String::from_utf8_lossy(&out.stdout).into_owned();
            if text.trim().is_empty() {
                bail!(
                    "route_trace produced no output: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(text_ok(text))
        },
    );
}
