//! Pure-Rust archive (`.zip`, `.tar.gz`) and client-safe Git inspection tools.

use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::process::Command;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::config::ToolGroup;
use crate::registry::{
    ToolContext, ToolRegistry, destructive_ann, json_ok, read_only_ann, text_ok,
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ArchiveCreateParams {
    /// Source file or directory.
    pub src: String,
    /// Output archive path (`.zip` or `.tar.gz`/`.tgz`).
    pub dst: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ArchiveExtractParams {
    /// Archive path (`.zip` or `.tar.gz`/`.tgz`).
    pub src: String,
    /// Destination directory.
    pub dst: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GitStatusParams {
    /// Repository directory (defaults to current dir).
    pub cwd: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GitDiffParams {
    pub cwd: Option<String>,
    #[serde(default)]
    pub staged: bool,
    #[serde(default)]
    pub stat_only: bool,
    pub path: Option<String>,
}

fn safe_join(root: &Path, entry_path: &Path) -> Result<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in entry_path.components() {
        match comp {
            Component::Normal(c) => clean.push(c),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!(
                    "Archive entry escapes destination: {}",
                    entry_path.display()
                );
            }
        }
    }
    Ok(root.join(clean))
}

fn add_path_to_zip(zip: &mut ZipWriter<File>, base: &Path, current: &Path) -> Result<usize> {
    let mut count = 0usize;
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    if current.is_file() {
        let rel = current
            .strip_prefix(base)
            .unwrap_or_else(|_| Path::new(current.file_name().unwrap_or_default()));
        let name = rel.to_string_lossy().replace('\\', "/");
        zip.start_file(name, opts)?;
        let mut f = File::open(current)?;
        io::copy(&mut f, zip)?;
        return Ok(1);
    }
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        count += add_path_to_zip(zip, base, &entry.path())?;
    }
    Ok(count)
}

async fn run_git(cwd: Option<&str>, args: &[&str], timeout_secs: u64) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("--no-pager").args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let output = tokio::time::timeout(Duration::from_secs(timeout_secs.max(1)), cmd.output())
        .await
        .with_context(|| format!("git timed out after {timeout_secs}s"))?
        .context("failed to execute git")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        bail!("git exited with {}: {}", output.status, stderr.trim());
    }
    if stdout.trim().is_empty() && !stderr.trim().is_empty() {
        return Ok(stderr.into_owned());
    }
    Ok(stdout.into_owned())
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::GitArchive,
        "archive_create",
        "Create a `.zip` or `.tar.gz` archive from a file or directory.",
        destructive_ann(),
        |_ctx, p: ArchiveCreateParams| {
            let src = Path::new(&p.src);
            let dst = Path::new(&p.dst);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            let lower = p.dst.to_lowercase();
            let base = if src.is_file() {
                src.parent().unwrap_or_else(|| Path::new("."))
            } else {
                src
            };

            if lower.ends_with(".zip") {
                let file = File::create(dst)?;
                let mut zip = ZipWriter::new(file);
                let count = add_path_to_zip(&mut zip, base, src)?;
                zip.finish()?;
                Ok(text_ok(format!(
                    "Created ZIP archive {} ({count} file(s))",
                    p.dst
                )))
            } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
                let file = File::create(dst)?;
                let enc = GzEncoder::new(file, Compression::default());
                let mut tar = tar::Builder::new(enc);
                if src.is_file() {
                    let name = src.file_name().unwrap_or_default();
                    tar.append_path_with_name(src, name)?;
                } else {
                    tar.append_dir_all(".", src)?;
                }
                let enc = tar.into_inner()?;
                enc.finish()?;
                Ok(text_ok(format!("Created tar.gz archive {}", p.dst)))
            } else {
                bail!("Unsupported archive format. Use .zip, .tar.gz, or .tgz");
            }
        },
    );

    registry.register_sync(
        ToolGroup::GitArchive,
        "archive_extract",
        "Extract a `.zip` or `.tar.gz` archive with Zip Slip path-traversal protection.",
        destructive_ann(),
        |_ctx, p: ArchiveExtractParams| {
            let dst = Path::new(&p.dst);
            fs::create_dir_all(dst)?;
            let lower = p.src.to_lowercase();
            let mut extracted = 0usize;

            if lower.ends_with(".zip") {
                let file = File::open(&p.src)?;
                let mut archive = ZipArchive::new(file)?;
                for idx in 0..archive.len() {
                    let mut entry = archive.by_index(idx)?;
                    let Some(enclosed) = entry.enclosed_name() else {
                        bail!("Archive contains unsafe path entry: {}", entry.name());
                    };
                    let out_path = safe_join(dst, &enclosed)?;
                    if entry.is_dir() {
                        fs::create_dir_all(&out_path)?;
                    } else {
                        if let Some(parent) = out_path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        let mut out_file = File::create(&out_path)?;
                        io::copy(&mut entry, &mut out_file)?;
                        extracted += 1;
                    }
                }
            } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
                let file = File::open(&p.src)?;
                let dec = GzDecoder::new(file);
                let mut archive = tar::Archive::new(dec);
                for entry in archive.entries()? {
                    let mut entry = entry?;
                    let rel = entry.path()?.into_owned();
                    let out_path = safe_join(dst, &rel)?;
                    if entry.header().entry_type().is_dir() {
                        fs::create_dir_all(&out_path)?;
                    } else {
                        if let Some(parent) = out_path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        entry.unpack(&out_path)?;
                        extracted += 1;
                    }
                }
            } else {
                bail!("Unsupported archive format. Use .zip, .tar.gz, or .tgz");
            }
            Ok(text_ok(format!(
                "Extracted {extracted} file(s) from {} to {}",
                p.src, p.dst
            )))
        },
    );

    registry.register_async(
        ToolGroup::GitArchive,
        "git_status",
        "Show git branch, short status, and changed files list with a client-safe timeout.",
        read_only_ann(),
        |ctx: ToolContext, p: GitStatusParams| async move {
            let timeout = ctx.config_snapshot().limits.git_timeout_secs;
            let raw = run_git(
                p.cwd.as_deref(),
                &["status", "--short", "--branch"],
                timeout,
            )
            .await?;
            let changed: Vec<String> = raw
                .lines()
                .filter(|l| !l.starts_with("##"))
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            json_ok(&json!({
                "status": raw,
                "changed_count": changed.len(),
                "changed_files": changed,
            }))
        },
    );

    registry.register_async(
        ToolGroup::GitArchive,
        "git_diff",
        "Show git diff (supports staged, stat_only, and path filter) with a client-safe timeout.",
        read_only_ann(),
        |ctx: ToolContext, p: GitDiffParams| async move {
            let timeout = ctx.config_snapshot().limits.git_timeout_secs;
            let mut args = vec!["diff"];
            if p.staged {
                args.push("--staged");
            }
            if p.stat_only {
                args.push("--stat");
            }
            if let Some(ref target) = p.path {
                args.push("--");
                args.push(target.as_str());
            }
            let raw = run_git(p.cwd.as_deref(), &args, timeout).await?;
            let max_chars = 60_000;
            if raw.len() > max_chars {
                let slice: String = raw.chars().take(max_chars).collect();
                Ok(text_ok(format!("{slice}\n... (truncated)")))
            } else {
                Ok(text_ok(if raw.is_empty() {
                    "(no diff)".to_string()
                } else {
                    raw
                }))
            }
        },
    );
}
