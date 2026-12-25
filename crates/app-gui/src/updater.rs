//! 1-click GitHub Release self-updater with streaming SHA-256 verification
//! and detached PowerShell atomic binary replacement on Windows.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::StreamExt;
use mcp_core::config::{APP_VERSION, AppPaths};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const GITHUB_LATEST_API: &str =
    "https://api.github.com/repos/nnnnllop/universal-os-mcp-rs/releases/latest";
pub const REPO_RELEASE_URL_PREFIX: &str = "https://github.com/nnnnllop/universal-os-mcp-rs";
/// Web page that redirects to the newest tag. Not subject to the REST API's
/// 60 requests/hour per-IP limit for anonymous clients.
pub const GITHUB_LATEST_PAGE: &str =
    "https://github.com/nnnnllop/universal-os-mcp-rs/releases/latest";
const RELEASE_TAG_PREFIX: &str = "https://github.com/nnnnllop/universal-os-mcp-rs/releases/tag/";
pub const TRUSTED_RELEASE_PREFIX: &str =
    "https://github.com/nnnnllop/universal-os-mcp-rs/releases/download/";
pub const EXE_ASSET_NAME: &str = "universal-os-mcp.exe";
pub const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

const MIN_VALID_EXE_BYTES: u64 = 1024 * 1024;
const PROGRESS_BYTE_STEP: u64 = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub tag_name: String,
    pub update_available: bool,
    pub release_url: String,
    pub release_notes: String,
    pub download_url: Option<String>,
    pub checksum_url: Option<String>,
    pub asset_size: Option<u64>,
    pub can_self_update: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateProgress {
    pub stage: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub percent: u8,
    pub message: String,
}

pub fn parse_semver(tag: &str) -> Option<(u64, u64, u64)> {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let core = clean.split('-').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

pub fn is_trusted_release_asset_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with(TRUSTED_RELEASE_PREFIX)
        && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub fn parse_sha256sums(content: &str, filename: &str) -> Option<String> {
    let target = filename.trim().to_ascii_lowercase();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let rest = parts.next()?;
        let name = rest.trim_start_matches('*').to_ascii_lowercase();
        let hash_ok = hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit());
        if hash_ok && name == target {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn has_pe_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 2 && bytes[0] == b'M' && bytes[1] == b'Z'
}

pub fn escape_ps_single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn update_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(format!("UniversalOSMCP/{APP_VERSION}"))
}

fn is_newer_than_current(tag: &str) -> bool {
    match (parse_semver(APP_VERSION), parse_semver(tag)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    }
}

/// Extract the tag from the `Location` header of the `releases/latest` page.
pub fn parse_tag_from_release_location(location: &str) -> Option<String> {
    let tag = location.trim().strip_prefix(RELEASE_TAG_PREFIX)?;
    let safe = tag
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    (safe && parse_semver(tag).is_some()).then(|| tag.to_string())
}

/// Ask the REST API first (it has release notes); if it refuses or is
/// unreachable, read the latest tag from the public release page instead.
pub async fn check_latest_release() -> Result<UpdateInfo> {
    let api_error = match fetch_from_api(GITHUB_LATEST_API).await {
        Ok(info) => return Ok(info),
        Err(err) => err,
    };
    tracing::warn!("{api_error:#}; falling back to the release page");
    check_via_release_page().await.map_err(|page_error| {
        anyhow::anyhow!("{api_error:#}; release page fallback failed: {page_error:#}")
    })
}

async fn fetch_latest_tag(page_url: &str) -> Result<String> {
    let client = update_client()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let resp = client
        .head(page_url)
        .send()
        .await
        .context("GitHub release page is unreachable")?;
    resp.headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_tag_from_release_location)
        .with_context(|| format!("no release tag found (HTTP {})", resp.status()))
}

async fn check_via_release_page() -> Result<UpdateInfo> {
    let tag_name = fetch_latest_tag(GITHUB_LATEST_PAGE).await?;
    let asset_base = format!("{TRUSTED_RELEASE_PREFIX}{tag_name}");
    let exe_url = format!("{asset_base}/{EXE_ASSET_NAME}");

    // Only offer 1-click install if the binary is really attached to the release.
    let probe = update_client().build()?.head(&exe_url).send().await;
    let exe = probe.ok().filter(|r| r.status().is_success());
    let asset_size = exe.as_ref().and_then(|r| {
        r.headers()
            .get(reqwest::header::CONTENT_LENGTH)?
            .to_str()
            .ok()?
            .parse()
            .ok()
    });
    let has_exe = exe.is_some();

    Ok(UpdateInfo {
        current_version: APP_VERSION.to_string(),
        latest_version: tag_name.trim_start_matches(['v', 'V']).to_string(),
        update_available: is_newer_than_current(&tag_name),
        release_url: format!("{RELEASE_TAG_PREFIX}{tag_name}"),
        release_notes: String::new(),
        download_url: has_exe.then_some(exe_url),
        checksum_url: has_exe.then(|| format!("{asset_base}/{CHECKSUMS_ASSET_NAME}")),
        asset_size,
        can_self_update: cfg!(windows) && has_exe,
        tag_name,
    })
}

async fn fetch_from_api(api_url: &str) -> Result<UpdateInfo> {
    let client = update_client().build()?;
    let resp = client
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("GitHub update check failed")?;
    if !resp.status().is_success() {
        bail!("GitHub API returned HTTP {}", resp.status());
    }
    let data: serde_json::Value = resp.json().await.context("invalid GitHub response")?;
    let tag_name = data
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let latest_version = tag_name.trim_start_matches(['v', 'V']).to_string();
    let release_url = data
        .get("html_url")
        .and_then(|v| v.as_str())
        .filter(|u| u.starts_with(REPO_RELEASE_URL_PREFIX))
        .unwrap_or("https://github.com/nnnnllop/universal-os-mcp-rs/releases/latest")
        .to_string();
    let release_notes: String = data
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(2_400)
        .collect();

    let mut download_url = None;
    let mut checksum_url = None;
    let mut asset_size = None;
    if let Some(assets) = data.get("assets").and_then(|v| v.as_array()) {
        for asset in assets {
            let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let url = asset
                .get("browser_download_url")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !is_trusted_release_asset_url(url) {
                continue;
            }
            if name.eq_ignore_ascii_case(EXE_ASSET_NAME) {
                download_url = Some(url.to_string());
                asset_size = asset.get("size").and_then(|v| v.as_u64());
            } else if name.eq_ignore_ascii_case(CHECKSUMS_ASSET_NAME) {
                checksum_url = Some(url.to_string());
            }
        }
    }

    let update_available = is_newer_than_current(&tag_name);
    let can_self_update = cfg!(windows) && download_url.is_some() && checksum_url.is_some();

    Ok(UpdateInfo {
        current_version: APP_VERSION.to_string(),
        latest_version,
        tag_name,
        update_available,
        release_url,
        release_notes,
        download_url,
        checksum_url,
        asset_size,
        can_self_update,
    })
}

pub async fn download_and_verify_update<F>(
    paths: &AppPaths,
    info: &UpdateInfo,
    is_ru: bool,
    on_progress: F,
) -> Result<PathBuf>
where
    F: Fn(UpdateProgress) + Send + Sync,
{
    let Some(download_url) = info.download_url.as_deref() else {
        bail!("Release does not include {EXE_ASSET_NAME}.");
    };
    if !is_trusted_release_asset_url(download_url) {
        bail!("Refusing to download update from untrusted URL.");
    }

    // Never install a binary that cannot be verified.
    let Some(cs_url) = info.checksum_url.as_deref() else {
        bail!("Release does not include {CHECKSUMS_ASSET_NAME}; refusing an unverified update.");
    };
    if !is_trusted_release_asset_url(cs_url) {
        bail!("Refusing to download checksums from untrusted URL.");
    }

    let updates_dir = paths.root.join("updates");
    fs::create_dir_all(&updates_dir)
        .with_context(|| format!("failed to create {}", updates_dir.display()))?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .user_agent(format!("UniversalOSMCP/{APP_VERSION}"))
        .build()?;

    on_progress(UpdateProgress {
        stage: "fetching_checksum".to_string(),
        downloaded_bytes: 0,
        total_bytes: 0,
        percent: 2,
        message: if is_ru {
            "Загружаем SHA256SUMS.txt..."
        } else {
            "Fetching SHA256SUMS.txt..."
        }
        .to_string(),
    });
    let cs_resp = client
        .get(cs_url)
        .send()
        .await
        .context("failed to download SHA256SUMS.txt")?;
    if !cs_resp.status().is_success() {
        bail!("Failed to fetch SHA256SUMS.txt (HTTP {})", cs_resp.status());
    }
    let cs_text = cs_resp.text().await.context("invalid SHA256SUMS.txt")?;
    let Some(expected_sha256) = parse_sha256sums(&cs_text, EXE_ASSET_NAME) else {
        bail!("SHA256SUMS.txt does not contain a valid SHA-256 entry for {EXE_ASSET_NAME}.");
    };

    let safe_ver: String = info
        .latest_version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    let ver_label = if safe_ver.is_empty() {
        "latest"
    } else {
        &safe_ver
    };
    let part_path = updates_dir.join(format!("universal-os-mcp-{ver_label}.exe.part"));
    let final_path = updates_dir.join(format!("universal-os-mcp-{ver_label}.exe"));
    let _ = fs::remove_file(&part_path);

    let resp = client
        .get(download_url)
        .send()
        .await
        .context("failed to start update download")?;
    if !resp.status().is_success() {
        bail!("Update download failed (HTTP {})", resp.status());
    }

    let total_bytes = resp.content_length().or(info.asset_size).unwrap_or(0);
    let mut file = File::create(&part_path)
        .with_context(|| format!("failed to create {}", part_path.display()))?;
    let mut hasher = Sha256::new();
    let mut downloaded: u64 = 0;
    let mut last_emit_bytes: u64 = 0;
    let mut last_emit_pct: u8 = 0;
    let mut magic_buf = Vec::with_capacity(2);

    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                return Err(err).context("update download stream interrupted");
            }
        };
        if magic_buf.len() < 2 {
            let need = 2 - magic_buf.len();
            magic_buf.extend_from_slice(&chunk[..chunk.len().min(need)]);
            if magic_buf.len() == 2 && !has_pe_magic(&magic_buf) {
                drop(file);
                let _ = fs::remove_file(&part_path);
                bail!("Downloaded file is not a valid Windows executable (missing MZ header).");
            }
        }
        if let Err(err) = file.write_all(&chunk) {
            let _ = fs::remove_file(&part_path);
            return Err(err).context("failed writing update chunk");
        }
        hasher.update(&chunk);
        downloaded = downloaded.saturating_add(chunk.len() as u64);

        let pct = downloaded
            .saturating_mul(90)
            .checked_div(total_bytes)
            .map_or(50, |v| v.min(90) as u8 + 5);
        if pct >= last_emit_pct.saturating_add(2)
            || downloaded >= last_emit_bytes.saturating_add(PROGRESS_BYTE_STEP)
            || (total_bytes > 0 && downloaded >= total_bytes)
        {
            last_emit_pct = pct;
            last_emit_bytes = downloaded;
            let dl_mb = downloaded as f64 / (1024.0 * 1024.0);
            let msg = if total_bytes > 0 {
                let tot_mb = total_bytes as f64 / (1024.0 * 1024.0);
                if is_ru {
                    format!("Скачивание: {dl_mb:.1} / {tot_mb:.1} МБ")
                } else {
                    format!("Downloading: {dl_mb:.1} / {tot_mb:.1} MB")
                }
            } else if is_ru {
                format!("Скачано: {dl_mb:.1} МБ")
            } else {
                format!("Downloaded: {dl_mb:.1} MB")
            };
            on_progress(UpdateProgress {
                stage: "downloading".to_string(),
                downloaded_bytes: downloaded,
                total_bytes,
                percent: pct,
                message: msg,
            });
        }
    }

    if let Err(err) = file.flush() {
        let _ = fs::remove_file(&part_path);
        return Err(err).context("failed to flush downloaded update");
    }
    drop(file);

    if downloaded < MIN_VALID_EXE_BYTES || !has_pe_magic(&magic_buf) {
        let _ = fs::remove_file(&part_path);
        bail!("Downloaded update is too small or corrupted ({downloaded} bytes).");
    }

    on_progress(UpdateProgress {
        stage: "verifying".to_string(),
        downloaded_bytes: downloaded,
        total_bytes,
        percent: 96,
        message: if is_ru {
            "Проверяем контрольную сумму SHA-256..."
        } else {
            "Verifying SHA-256 checksum..."
        }
        .to_string(),
    });

    let actual_sha256 = hex::encode(hasher.finalize());
    if !actual_sha256.eq_ignore_ascii_case(&expected_sha256) {
        let _ = fs::remove_file(&part_path);
        bail!("SHA-256 mismatch! Expected {expected_sha256}, got {actual_sha256}. Update aborted.");
    }

    let _ = fs::remove_file(&final_path);
    fs::rename(&part_path, &final_path)
        .with_context(|| format!("failed to finalize {}", final_path.display()))?;

    on_progress(UpdateProgress {
        stage: "installing".to_string(),
        downloaded_bytes: downloaded,
        total_bytes,
        percent: 98,
        message: if is_ru {
            "Подготовка к замене и перезапуску..."
        } else {
            "Preparing to install and restart..."
        }
        .to_string(),
    });

    Ok(final_path)
}

/// Fail early, while the server is still running, if the exe cannot be replaced.
pub fn ensure_install_dir_writable() -> Result<()> {
    let target_exe = std::env::current_exe().context("failed to resolve current exe path")?;
    let target_dir = target_exe
        .parent()
        .ok_or_else(|| anyhow::anyhow!("cannot determine executable parent directory"))?;
    let probe = target_dir.join(format!(".uos_mcp_write_probe_{}", std::process::id()));
    if let Err(err) = fs::write(&probe, b"ok") {
        bail!(
            "Cannot write to {} ({err}). Move universal-os-mcp.exe to a writable folder or run as Administrator.",
            target_dir.display()
        );
    }
    let _ = fs::remove_file(&probe);
    Ok(())
}

pub fn spawn_windows_self_replace(
    staged_exe: &Path,
    paths: &AppPaths,
    launch_minimized: bool,
) -> Result<()> {
    let target_exe = std::env::current_exe().context("failed to resolve current exe path")?;
    spawn_replace_script(
        staged_exe,
        &target_exe,
        &paths.root.join("updates"),
        std::process::id(),
        launch_minimized,
    )
}

/// Start a detached script that waits for `pid` to exit, then swaps the binary.
fn spawn_replace_script(
    staged_exe: &Path,
    target_exe: &Path,
    updates_dir: &Path,
    pid: u32,
    launch_minimized: bool,
) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let backup_exe = target_exe.with_file_name(format!(
            "{}.old",
            target_exe
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(EXE_ASSET_NAME)
        ));
        fs::create_dir_all(updates_dir)?;
        let script_path = updates_dir.join("apply_update.ps1");

        let target_lit = escape_ps_single_quoted(&target_exe.to_string_lossy());
        let staged_lit = escape_ps_single_quoted(&staged_exe.to_string_lossy());
        let backup_lit = escape_ps_single_quoted(&backup_exe.to_string_lossy());
        let start_cmd = if launch_minimized {
            "Start-Process -FilePath $TargetExe -ArgumentList '--minimized'"
        } else {
            "Start-Process -FilePath $TargetExe"
        };

        let script = format!(
            concat!(
                "$ErrorActionPreference = 'Stop'\r\n",
                "$TargetExe = {target_lit}\r\n",
                "$StagedExe = {staged_lit}\r\n",
                "$BackupExe = {backup_lit}\r\n",
                "Wait-Process -Id {pid} -Timeout 25 -ErrorAction SilentlyContinue\r\n",
                "$swapped = $false\r\n",
                "for ($i = 0; $i -lt 20; $i++) {{\r\n",
                "  try {{\r\n",
                "    if (Test-Path -LiteralPath $BackupExe) {{ Remove-Item -LiteralPath $BackupExe -Force -ErrorAction SilentlyContinue }}\r\n",
                "    if (Test-Path -LiteralPath $TargetExe) {{ Move-Item -LiteralPath $TargetExe -Destination $BackupExe -Force }}\r\n",
                "    Move-Item -LiteralPath $StagedExe -Destination $TargetExe -Force\r\n",
                "    $swapped = $true\r\n",
                "    break\r\n",
                "  }} catch {{\r\n",
                "    if ((Test-Path -LiteralPath $BackupExe) -and -not (Test-Path -LiteralPath $TargetExe)) {{\r\n",
                "      Move-Item -LiteralPath $BackupExe -Destination $TargetExe -Force -ErrorAction SilentlyContinue\r\n",
                "    }}\r\n",
                "    Start-Sleep -Milliseconds 300\r\n",
                "  }}\r\n",
                "}}\r\n",
                "if (-not $swapped) {{\r\n",
                "  if ((Test-Path -LiteralPath $BackupExe) -and -not (Test-Path -LiteralPath $TargetExe)) {{\r\n",
                "    Move-Item -LiteralPath $BackupExe -Destination $TargetExe -Force -ErrorAction SilentlyContinue\r\n",
                "  }}\r\n",
                // The app has already quit: bring the old version back up.
                "  {start_cmd}\r\n",
                "  exit 1\r\n",
                "}}\r\n",
                "{start_cmd}\r\n",
                "Start-Sleep -Seconds 2\r\n",
                "Remove-Item -LiteralPath $BackupExe -Force -ErrorAction SilentlyContinue\r\n",
                "Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue\r\n"
            ),
            target_lit = target_lit,
            staged_lit = staged_lit,
            backup_lit = backup_lit,
            pid = pid,
            start_cmd = start_cmd,
        );

        // Prepend UTF-8 BOM so Windows PowerShell 5.1 parses Cyrillic/Unicode paths cleanly.
        let mut bom_bytes = Vec::with_capacity(script.len() + 3);
        bom_bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
        bom_bytes.extend_from_slice(script.as_bytes());
        fs::write(&script_path, bom_bytes)
            .with_context(|| format!("failed to write {}", script_path.display()))?;

        // Crucially NOT attached to JobObjectGuard so the updater survives our exit.
        std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-WindowStyle",
                "Hidden",
                "-File",
            ])
            .arg(&script_path)
            // Not DETACHED_PROCESS: powershell.exe then has no console and exits
            // without running the script. A hidden console is enough to outlive us.
            .creation_flags(tunnel_mgr::CREATE_NO_WINDOW)
            .spawn()
            .context("failed to launch detached updater script")?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (staged_exe, target_exe, updates_dir, pid, launch_minimized);
        bail!("Self-update is only supported on Windows.");
    }
}

pub fn cleanup_old_update_artifacts(paths: &AppPaths) {
    if let Ok(exe) = std::env::current_exe() {
        let old = exe.with_file_name(format!(
            "{}.old",
            exe.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(EXE_ASSET_NAME)
        ));
        let _ = fs::remove_file(old);
    }

    let updates_dir = paths.root.join("updates");
    let Ok(entries) = fs::read_dir(&updates_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(ext.as_str(), "part" | "ps1" | "exe") {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_handles_prefixes_and_prerelease() {
        assert_eq!(parse_semver("v3.2.0"), Some((3, 2, 0)));
        assert_eq!(parse_semver("V10.1.4-beta.1"), Some((10, 1, 4)));
        assert_eq!(parse_semver("3.5"), Some((3, 5, 0)));
        assert_eq!(parse_semver("invalid"), None);
    }

    #[test]
    fn sha256sums_parser_matches_standard_and_binary_formats() {
        let hash = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let content = format!(
            "# comment\n\
             0000000000000000000000000000000000000000000000000000000000000000  other.exe\n\
             {}  universal-os-mcp.exe\n",
            hash.to_ascii_uppercase()
        );
        assert_eq!(
            parse_sha256sums(&content, "universal-os-mcp.exe").as_deref(),
            Some(hash)
        );
        let star = format!("{hash} *Universal-OS-MCP.exe\n");
        assert_eq!(
            parse_sha256sums(&star, "universal-os-mcp.exe").as_deref(),
            Some(hash)
        );
        assert_eq!(
            parse_sha256sums("deadbeef  universal-os-mcp.exe", "universal-os-mcp.exe"),
            None
        );
        assert_eq!(parse_sha256sums(&content, "missing.exe"), None);
    }

    #[test]
    fn trusted_url_and_pe_magic_checks() {
        assert!(is_trusted_release_asset_url(
            "https://github.com/nnnnllop/universal-os-mcp-rs/releases/download/v3.2.0/universal-os-mcp.exe"
        ));
        assert!(!is_trusted_release_asset_url(
            "https://evil.example/universal-os-mcp.exe"
        ));
        assert!(!is_trusted_release_asset_url(
            "https://github.com/nnnnllop/universal-os-mcp-rs/releases/download/v3.2.0/a b.exe"
        ));
        assert!(has_pe_magic(b"MZ\x90\x00"));
        assert!(!has_pe_magic(b"<!"));
        assert!(!has_pe_magic(b"M"));
    }

    #[test]
    fn release_location_yields_only_safe_tags_from_this_repo() {
        let base = "https://github.com/nnnnllop/universal-os-mcp-rs/releases";
        assert_eq!(
            parse_tag_from_release_location(&format!("{base}/tag/v3.2.1")).as_deref(),
            Some("v3.2.1")
        );
        // No releases yet: GitHub redirects to the list page.
        assert_eq!(parse_tag_from_release_location(base), None);
        assert_eq!(
            parse_tag_from_release_location(&format!("{base}/tag/v3.2.1/../../x")),
            None
        );
        assert_eq!(
            parse_tag_from_release_location("https://github.com/someone/else/releases/tag/v9.0.0"),
            None
        );
    }

    /// One-shot local HTTP server replying with a fixed status line and headers.
    fn serve_once(response_head: &'static str) -> String {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = write!(
                stream,
                "{response_head}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        });
        url
    }

    #[tokio::test]
    async fn rate_limited_api_is_an_error_so_the_fallback_runs() {
        let url = serve_once("HTTP/1.1 403 Forbidden");
        let err = fetch_from_api(&url).await.expect_err("403 must fail");
        assert!(err.to_string().contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn latest_tag_is_read_from_the_redirect() {
        let url = serve_once(
            "HTTP/1.1 302 Found\r\nLocation: https://github.com/nnnnllop/universal-os-mcp-rs/releases/tag/v4.0.0",
        );
        assert_eq!(fetch_latest_tag(&url).await.expect("tag"), "v4.0.0");
    }

    #[tokio::test]
    #[ignore = "hits github.com; run with `cargo test -p app-gui -- --ignored`"]
    async fn live_release_page_fallback_downloads_a_verified_binary() {
        let info = check_via_release_page().await.expect("fallback");
        assert!(parse_semver(&info.tag_name) >= Some((3, 2, 0)));
        assert!(info.can_self_update);
        assert!(info.asset_size.unwrap_or(0) > MIN_VALID_EXE_BYTES);
        assert!(info.checksum_url.is_some());

        let root = std::env::temp_dir().join(format!("uos_download_test_{}", std::process::id()));
        let paths = AppPaths::from_root(&root);
        let staged = download_and_verify_update(&paths, &info, false, |_| {}).await;
        let size = staged.as_ref().ok().and_then(|p| fs::metadata(p).ok());
        let _ = fs::remove_dir_all(&root);
        staged.expect("download and SHA-256 verification");
        assert_eq!(size.map(|m| m.len()), info.asset_size);
    }

    #[cfg(windows)]
    #[test]
    fn self_replace_script_swaps_the_executable() {
        let root = std::env::temp_dir().join(format!("uos_update_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp dir");
        let target = root.join("app.exe");
        let staged = root.join("staged.exe");
        fs::write(&target, b"old").expect("target");
        // rundll32 without arguments exits silently when the script relaunches it.
        let system_root = std::env::var("SystemRoot").expect("SystemRoot");
        fs::copy(
            Path::new(&system_root).join("System32\\rundll32.exe"),
            &staged,
        )
        .expect("staged");
        let expected = fs::read(&staged).expect("read staged");

        let mut exited = std::process::Command::new("cmd")
            .args(["/C", "exit"])
            .spawn()
            .expect("cmd");
        exited.wait().expect("wait");

        spawn_replace_script(&staged, &target, &root, exited.id(), false).expect("spawn");

        let script = root.join("apply_update.ps1");
        let deadline = std::time::Instant::now() + Duration::from_secs(45);
        while std::time::Instant::now() < deadline
            && (script.exists() || fs::read(&target).ok().as_ref() != Some(&expected))
        {
            std::thread::sleep(Duration::from_millis(250));
        }
        let swapped = fs::read(&target).ok().as_ref() == Some(&expected);
        let _ = fs::remove_dir_all(&root);
        assert!(swapped, "the updater script never replaced the executable");
    }

    #[test]
    fn escapes_powershell_single_quotes() {
        assert_eq!(
            escape_ps_single_quoted(r"C:\Apps\O'Brien\Universal OS MCP\app.exe"),
            r"'C:\Apps\O''Brien\Universal OS MCP\app.exe'"
        );
    }
}
