//! Discovery and installation of `cloudflared.exe` (zero-console-flash).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use mcp_core::config::AppPaths;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Official Cloudflare Windows x64 binary download URL.
pub const CLOUDFLARED_DOWNLOAD_URL: &str = "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe";

/// Win32 flag preventing console window flicker when spawning CLI helpers from GUI mode.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Search `PATH` for an executable without spawning a subprocess.
pub fn find_in_path(exe_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        if !exe_name.to_ascii_lowercase().ends_with(".exe") {
            let with_exe = dir.join(format!("{exe_name}.exe"));
            if with_exe.is_file() {
                return Some(with_exe);
            }
        }
    }
    None
}

/// Locate `cloudflared.exe` across env override, app dirs, standard install locations, and `PATH`.
pub fn find_cloudflared(paths: &AppPaths) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Ok(env_exe) = std::env::var("CLOUDFLARED_EXE") {
        let trimmed = env_exe.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }

    if let Ok(current_exe) = std::env::current_exe()
        && let Some(exe_dir) = current_exe.parent()
    {
        candidates.push(exe_dir.join(cloudflared_filename()));
    }

    candidates.push(paths.bin_dir.join(cloudflared_filename()));

    #[cfg(windows)]
    {
        for env_key in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(base) = std::env::var_os(env_key) {
                candidates.push(
                    PathBuf::from(base)
                        .join("cloudflared")
                        .join("cloudflared.exe"),
                );
            }
        }
    }

    for candidate in candidates {
        if is_existing_file(&candidate) {
            return Some(candidate);
        }
    }

    find_in_path(cloudflared_filename())
}

fn cloudflared_filename() -> &'static str {
    if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    }
}

fn is_existing_file(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.is_file()
}

/// Ensure `cloudflared.exe` is available, trying `winget` first (with `CREATE_NO_WINDOW`)
/// and falling back to a streaming HTTPS download into `paths.bin_dir/cloudflared.exe`.
pub async fn install_cloudflared<F>(paths: &AppPaths, mut on_log: F) -> Result<PathBuf>
where
    F: FnMut(&str) + Send,
{
    if let Some(existing) = find_cloudflared(paths) {
        on_log(&format!(
            "cloudflared already installed: {}",
            existing.display()
        ));
        return Ok(existing);
    }

    #[cfg(windows)]
    if let Some(winget) = find_in_path("winget.exe") {
        on_log("Installing cloudflared via winget...");
        let mut cmd = Command::new(winget);
        cmd.args([
            "install",
            "--id",
            "Cloudflare.cloudflared",
            "-e",
            "--accept-source-agreements",
            "--accept-package-agreements",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);

        match tokio::time::timeout(Duration::from_secs(180), cmd.output()).await {
            Ok(Ok(out)) => {
                if out.status.success() {
                    if let Some(found) = find_cloudflared(paths) {
                        on_log(&format!(
                            "cloudflared installed via winget: {}",
                            found.display()
                        ));
                        return Ok(found);
                    }
                    on_log(
                        "winget succeeded but cloudflared.exe was not found; falling back to direct download.",
                    );
                } else {
                    on_log(&format!(
                        "winget exited with {}; falling back to direct download.",
                        out.status
                    ));
                }
            }
            Ok(Err(err)) => {
                on_log(&format!(
                    "winget launch error ({err}); falling back to direct download."
                ));
            }
            Err(_) => {
                on_log("winget timed out after 180s; falling back to direct download.");
            }
        }
    }

    if !cfg!(windows) {
        bail!("Automatic cloudflared download is currently supported on Windows only.");
    }

    paths.ensure_dirs()?;
    let dest = paths.bin_dir.join("cloudflared.exe");
    let tmp_dest = paths.bin_dir.join("cloudflared.exe.part");
    on_log(&format!(
        "Downloading cloudflared from {CLOUDFLARED_DOWNLOAD_URL}..."
    ));

    let download_res = stream_download(CLOUDFLARED_DOWNLOAD_URL, &tmp_dest, &mut on_log).await;
    if let Err(err) = download_res {
        let _ = tokio::fs::remove_file(&tmp_dest).await;
        return Err(err);
    }

    if dest.exists() {
        let _ = tokio::fs::remove_file(&dest).await;
    }
    tokio::fs::rename(&tmp_dest, &dest).await.with_context(|| {
        format!(
            "failed to rename {} -> {}",
            tmp_dest.display(),
            dest.display()
        )
    })?;

    on_log(&format!("cloudflared downloaded to {}", dest.display()));
    Ok(dest)
}

async fn stream_download<F>(url: &str, tmp_dest: &Path, on_log: &mut F) -> Result<()>
where
    F: FnMut(&str) + Send,
{
    let client = reqwest::Client::builder()
        .user_agent(format!("UniversalOSMCP/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(300))
        .build()
        .context("failed to build HTTP client for cloudflared download")?;

    let resp = client
        .get(url)
        .send()
        .await
        .context("failed to start cloudflared download")?
        .error_for_status()
        .context("cloudflared download returned non-success status")?;

    let total = resp.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(tmp_dest)
        .await
        .with_context(|| format!("failed to create temp file {}", tmp_dest.display()))?;

    let mut downloaded: u64 = 0;
    let mut last_pct: i64 = -20;
    let mut stream = resp.bytes_stream();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.context("error reading cloudflared download stream")?;
        file.write_all(&chunk)
            .await
            .context("error writing cloudflared binary")?;
        downloaded += chunk.len() as u64;

        if let Some(pct) = downloaded
            .saturating_mul(100)
            .checked_div(total)
            .map(|v| v as i64)
            && pct >= last_pct + 20
        {
            last_pct = pct;
            on_log(&format!(
                "Download progress: {pct}% ({} MB)",
                downloaded / (1024 * 1024)
            ));
        }
    }

    file.flush()
        .await
        .context("failed to flush downloaded cloudflared binary")?;
    if downloaded == 0 {
        bail!("downloaded cloudflared binary is empty");
    }
    Ok(())
}
