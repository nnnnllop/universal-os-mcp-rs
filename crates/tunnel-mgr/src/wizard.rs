//! Guided 4-step setup wizard for Cloudflare Named Tunnels (Custom Domain mode).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use mcp_core::config::{AppPaths, atomic_write};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::cloudflared::{CREATE_NO_WINDOW, find_cloudflared, install_cloudflared};
use crate::config_gen::{
    build_tunnel_config, cf_dir as default_cf_dir, clean_hostname, decode_tunnel_token,
};

/// Output produced by [`setup_custom_domain_tunnel`].
#[derive(Debug, Clone)]
pub struct SetupResult {
    pub config_path: PathBuf,
    pub tunnel_id: String,
    pub hostname: String,
}

/// Run the 4-step Cloudflare Named Tunnel wizard:
/// 1. `tunnel login` (if `cert.pem` does not exist)
/// 2. `tunnel list` / `tunnel create <name>`
/// 3. `tunnel token <name>` + `tunnel route dns <name> <hostname>`
/// 4. Write `<tunnel_id>.json` and single-port `config.yml`
pub async fn setup_custom_domain_tunnel<F>(
    paths: &AppPaths,
    hostname: &str,
    tunnel_name: &str,
    port: u16,
    region: &str,
    cf_dir_override: Option<&Path>,
    mut on_log: F,
) -> Result<SetupResult>
where
    F: FnMut(&str) + Send,
{
    let clean_host = clean_hostname(hostname)?;
    let clean_name = {
        let t = tunnel_name.trim();
        if t.is_empty() { "universal-os-mcp" } else { t }
    };

    let cf_exe = match find_cloudflared(paths) {
        Some(exe) => exe,
        None => {
            on_log("cloudflared not found; installing...");
            install_cloudflared(paths, &mut on_log).await?
        }
    };

    let cf_dir = cf_dir_override
        .map(PathBuf::from)
        .unwrap_or_else(default_cf_dir);
    tokio::fs::create_dir_all(&cf_dir)
        .await
        .with_context(|| format!("failed to create {}", cf_dir.display()))?;

    let cert_path = cf_dir.join("cert.pem");

    // [1/4] Login
    if !cert_path.is_file() {
        on_log("[1/4] Opening browser for Cloudflare login...");
        let mut cmd = Command::new(&cf_exe);
        cmd.args(["tunnel", "login"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .context("failed to spawn cloudflared tunnel login")?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();

        let out_task = stdout.map(|s| {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(s).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let _ = tx.send(line);
                }
            })
        });
        let err_task = stderr.map(|s| {
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(s).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let _ = tx.send(line);
                }
            })
        });
        drop(tx);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
        let status = loop {
            tokio::select! {
                maybe_line = rx.recv() => {
                    if let Some(line) = maybe_line {
                        let trimmed = line.trim();
                        if !trimmed.is_empty() {
                            on_log(trimmed);
                        }
                    } else {
                        break child.wait().await.context("failed waiting for cloudflared login")?;
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = child.kill().await;
                    bail!("Cloudflare login timed out after 300s.");
                }
            }
        };
        if let Some(t) = out_task {
            let _ = t.await;
        }
        if let Some(t) = err_task {
            let _ = t.await;
        }

        if !status.success() || !cert_path.is_file() {
            bail!(
                "Cloudflare login failed (exit {status}). Verify browser authorization completed."
            );
        }
    } else {
        on_log("[1/4] cert.pem already exists, skipping login.");
    }

    // [2/4] List / Create tunnel
    on_log(&format!("[2/4] Checking tunnel '{clean_name}'..."));
    let listed = run_cf_hidden(&cf_exe, &["tunnel", "list"], 30).await?;
    let name_lower = clean_name.to_ascii_lowercase();
    let exists = listed.lines().any(|line| {
        line.split_whitespace()
            .any(|col| col.eq_ignore_ascii_case(&name_lower))
    });

    if !exists {
        on_log(&format!("Creating tunnel '{clean_name}'..."));
        run_cf_hidden(&cf_exe, &["tunnel", "create", clean_name], 30)
            .await
            .context("failed to create Cloudflare tunnel")?;
    }

    // [3/4] Token + DNS route
    on_log("[3/4] Fetching connector token and configuring DNS...");
    let tok_out = run_cf_hidden(&cf_exe, &["tunnel", "token", clean_name], 30)
        .await
        .context("failed to fetch Cloudflare tunnel token")?;
    let token = tok_out
        .lines()
        .rev()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("cloudflared returned an empty tunnel token"))?;
    let cred = decode_tunnel_token(token)?;

    let token_path = cf_dir.join("tunnel_token.txt");
    atomic_write(&token_path, format!("{token}\n").as_bytes())?;

    match run_cf_hidden(
        &cf_exe,
        &["tunnel", "route", "dns", clean_name, &clean_host],
        30,
    )
    .await
    {
        Ok(_) => on_log(&format!("DNS route configured for {clean_host}.")),
        Err(err) => on_log(&format!(
            "DNS route notice: {err} (CNAME record may already exist)."
        )),
    }

    // [4/4] Write config.yml
    on_log("[4/4] Writing local Cloudflare ingress config.yml...");
    let config_path = build_tunnel_config(&clean_host, port, region, &cf_dir)?;
    on_log(&format!(
        "Tunnel setup complete! Config: {}",
        config_path.display()
    ));

    Ok(SetupResult {
        config_path,
        tunnel_id: cred.tunnel_id,
        hostname: clean_host,
    })
}

async fn run_cf_hidden(cf_exe: &Path, args: &[&str], timeout_secs: u64) -> Result<String> {
    let mut cmd = Command::new(cf_exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output())
        .await
        .with_context(|| format!("cloudflared {:?} timed out after {timeout_secs}s", args))?
        .with_context(|| format!("failed to run cloudflared {:?}", args))?;

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let tail: String = detail
            .chars()
            .rev()
            .take(400)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        bail!("cloudflared {:?} exited {}: {tail}", args, out.status);
    }
    Ok(stdout.into_owned())
}
