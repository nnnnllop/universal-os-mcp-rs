//! Consolidated file, patch, ripgrep-speed search, disk usage, and batch tools.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use encoding_rs::{IBM866, UTF_8, UTF_16LE, WINDOWS_1251};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sysinfo::Disks;

use crate::config::{ToolGroup, atomic_write};
use crate::registry::{ToolRegistry, destructive_ann, json_ok, read_only_ann, text_ok};

/// Detect whether raw bytes look like a binary file rather than text.
pub fn looks_binary(bytes: &[u8]) -> bool {
    let sample = &bytes[..bytes.len().min(8192)];
    if sample.is_empty() {
        return false;
    }
    if sample.starts_with(b"\xFF\xFE") || sample.starts_with(b"\xFE\xFF") {
        return false;
    }
    if sample.contains(&0) {
        return true;
    }
    let ctrl = sample
        .iter()
        .filter(|&&b| b < 0x20 && b != b'\n' && b != b'\r' && b != b'\t')
        .count();
    ctrl * 10 > sample.len()
}

/// Auto-decode text bytes (UTF-8 / UTF-16LE / CP1251 / IBM866).
pub fn decode_text_auto(bytes: &[u8]) -> (String, &'static str) {
    if bytes.starts_with(b"\xEF\xBB\xBF") {
        let (cow, _, _) = UTF_8.decode(&bytes[3..]);
        return (cow.into_owned(), "utf-8-bom");
    }
    if bytes.starts_with(b"\xFF\xFE") {
        let (cow, _, _) = UTF_16LE.decode(&bytes[2..]);
        return (cow.into_owned(), "utf-16le");
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return (s.to_string(), "utf-8");
    }
    // Check CP1251 vs IBM866 heuristic for Cyrillic text.
    let (cp1251_cow, _, cp1251_err) = WINDOWS_1251.decode(bytes);
    let cp1251_cyr = cp1251_cow
        .chars()
        .filter(|c| ('\u{0400}'..='\u{04FF}').contains(c))
        .count();
    let (dos_cow, _, _) = IBM866.decode(bytes);
    let dos_cyr = dos_cow
        .chars()
        .filter(|c| ('\u{0400}'..='\u{04FF}').contains(c))
        .count();
    if dos_cyr > cp1251_cyr && dos_cyr > 0 {
        return (dos_cow.into_owned(), "cp866");
    }
    if !cp1251_err || cp1251_cyr > 0 {
        return (cp1251_cow.into_owned(), "cp1251");
    }
    (String::from_utf8_lossy(bytes).into_owned(), "lossy-utf8")
}

fn system_time_iso(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| secs.to_string())
}

fn format_hexdump(bytes: &[u8]) -> String {
    let mut out = String::new();
    for (i, chunk) in bytes.chunks(16).enumerate() {
        out.push_str(&format!("{:08x}  ", i * 16));
        for b in chunk {
            out.push_str(&format!("{b:02x} "));
        }
        for _ in chunk.len()..16 {
            out.push_str("   ");
        }
        out.push(' ');
        for &b in chunk {
            let ch = if (0x20..0x7F).contains(&b) {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push('\n');
    }
    out
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFileParams {
    /// Absolute or relative file path.
    pub path: String,
    /// Optional 1-based start line (line mode).
    pub start_line: Option<usize>,
    /// Optional max lines to return (default 400).
    pub max_lines: Option<usize>,
    /// Optional byte offset for chunk mode (returns base64 or text slice).
    pub offset: Option<u64>,
    /// Optional byte length for chunk mode (max 1 MiB).
    pub length: Option<usize>,
    /// When true in chunk mode, return base64 bytes.
    pub base64: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteFileParams {
    /// Target file path.
    pub path: String,
    /// Text content (or base64 when `is_base64` is true).
    pub content: String,
    /// Write mode: `overwrite` (default), `append`, or `chunk`.
    pub mode: Option<String>,
    /// Byte offset used when `mode` is `chunk`.
    pub offset: Option<u64>,
    /// Decode `content` from base64 before writing.
    pub is_base64: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditOp {
    pub old_text: String,
    pub new_text: String,
    /// Optional exact number of expected occurrences.
    pub expected_occurrences: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditFileParams {
    pub path: String,
    pub edits: Vec<EditOp>,
    #[serde(default = "default_true")]
    pub create_backup: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ApplyPatchParams {
    /// Unified diff text containing `---`/`+++`/`@@` hunks.
    pub patch_text: String,
    /// Base directory for relative patch paths.
    pub cwd: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default = "default_true")]
    pub create_backup: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CopyMoveParams {
    pub src: String,
    pub dst: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeleteFileParams {
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    /// Send to Windows Recycle Bin instead of permanent deletion.
    #[serde(default)]
    pub to_trash: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PathOnlyParams {
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListDirParams {
    pub path: String,
    pub max_entries: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileInfoParams {
    pub path: String,
    /// Optional hash algorithm: `sha256`.
    pub hash: Option<String>,
    /// Optional number of leading bytes to return as hexdump (max 4096).
    pub hexdump_bytes: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TailFileParams {
    pub path: String,
    pub lines: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchGrepParams {
    pub root: String,
    pub pattern: String,
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    pub max_matches: Option<usize>,
    pub max_files: Option<usize>,
    pub deadline_secs: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindFilesParams {
    pub root: String,
    pub name_contains: Option<String>,
    pub extension: Option<String>,
    pub max_results: Option<usize>,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DiskUsageParams {
    /// If omitted, returns mounted system volume usage. If provided, computes directory size.
    pub path: Option<String>,
    pub max_files: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BatchOp {
    /// `mkdir`, `copy`, `move`, or `delete`.
    pub op: String,
    pub path: String,
    pub dst: Option<String>,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub to_trash: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BatchFileOpsParams {
    pub operations: Vec<BatchOp>,
}

#[derive(Debug, Serialize)]
struct MatchItem {
    path: String,
    line: usize,
    text: String,
}

fn copy_recursive(src: &Path, dst: &Path) -> Result<u64> {
    if src.is_file() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        return fs::copy(src, dst)
            .with_context(|| format!("copy {} -> {}", src.display(), dst.display()));
    }
    fs::create_dir_all(dst)?;
    let mut total = 0u64;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        total += copy_recursive(&entry.path(), &target)?;
    }
    Ok(total)
}

fn apply_unified_patch(
    patch_text: &str,
    cwd: Option<&str>,
    dry_run: bool,
    backup: bool,
) -> Result<String> {
    let base = cwd
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let base_canon = base.canonicalize().unwrap_or_else(|_| base.clone());
    let lines: Vec<&str> = patch_text.lines().collect();
    let mut i = 0usize;
    let mut results = Vec::new();
    let mut files_touched = 0usize;

    while i < lines.len() {
        if !lines[i].starts_with("--- ") {
            i += 1;
            continue;
        }
        i += 1;
        if i >= lines.len() || !lines[i].starts_with("+++ ") {
            bail!("Malformed patch: expected '+++' after '---'");
        }
        let raw_path = lines[i][4..]
            .split('\t')
            .next()
            .unwrap_or("")
            .trim()
            .trim_start_matches("b/");
        i += 1;
        if raw_path.is_empty() || raw_path == "/dev/null" {
            continue;
        }
        let candidate = base_canon.join(raw_path);
        // Prevent path traversal outside cwd.
        let normalized_parent = candidate
            .parent()
            .and_then(|p| p.canonicalize().ok())
            .unwrap_or_else(|| base_canon.clone());
        if !normalized_parent.starts_with(&base_canon) {
            bail!("Patch target escapes cwd: {raw_path}");
        }

        let original = if candidate.exists() {
            fs::read_to_string(&candidate)
                .with_context(|| format!("failed reading {}", candidate.display()))?
        } else {
            String::new()
        };
        let uses_crlf = original.contains("\r\n");
        let mut content_lines: Vec<String> = original.lines().map(ToString::to_string).collect();
        let mut offset: isize = 0;

        while i < lines.len() && !lines[i].starts_with("--- ") {
            if !lines[i].starts_with("@@") {
                i += 1;
                continue;
            }
            let header = lines[i];
            i += 1;
            let old_start = header
                .split('-')
                .nth(1)
                .and_then(|s| s.split([',', ' ']).next())
                .and_then(|n| n.parse::<usize>().ok())
                .unwrap_or(1)
                .saturating_sub(1);

            let mut hunk = Vec::new();
            while i < lines.len() && !lines[i].starts_with("@@") && !lines[i].starts_with("--- ") {
                if lines[i].starts_with('\\') {
                    i += 1;
                    continue;
                }
                hunk.push(lines[i]);
                i += 1;
            }

            let pos = (old_start as isize + offset).max(0) as usize;
            let mut cursor = pos;
            let mut replacement = Vec::new();
            let mut consumed = 0usize;
            for hl in hunk {
                if let Some(rest) = hl.strip_prefix(' ') {
                    if cursor >= content_lines.len() || content_lines[cursor] != rest {
                        bail!("Hunk context mismatch in {raw_path} at line {}", cursor + 1);
                    }
                    replacement.push(content_lines[cursor].clone());
                    cursor += 1;
                    consumed += 1;
                } else if let Some(rest) = hl.strip_prefix('-') {
                    if cursor >= content_lines.len() || content_lines[cursor] != rest {
                        bail!("Hunk delete mismatch in {raw_path} at line {}", cursor + 1);
                    }
                    cursor += 1;
                    consumed += 1;
                } else if let Some(rest) = hl.strip_prefix('+') {
                    replacement.push(rest.to_string());
                }
            }
            let delta = replacement.len() as isize - consumed as isize;
            content_lines.splice(pos..cursor, replacement);
            offset += delta;
        }

        let sep = if uses_crlf { "\r\n" } else { "\n" };
        let mut rendered = content_lines.join(sep);
        if original.ends_with('\n') || !rendered.is_empty() {
            rendered.push_str(sep);
        }
        if !dry_run {
            if backup && candidate.exists() {
                let bak = candidate.with_extension(format!(
                    "{}.bak",
                    candidate
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("txt")
                ));
                let _ = fs::copy(&candidate, &bak);
            }
            atomic_write(&candidate, rendered.as_bytes())?;
        }
        files_touched += 1;
        results.push(format!(
            "{} {raw_path}",
            if dry_run { "DRY-RUN" } else { "PATCHED" }
        ));
    }

    if files_touched == 0 {
        bail!("No valid unified diff hunks found in patch_text.");
    }
    Ok(format!(
        "OK ({files_touched} file(s))\n{}",
        results.join("\n")
    ))
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::CoreFiles,
        "read_file",
        "Read a text file by line range or read arbitrary bytes in chunk mode. Auto-detects UTF-8/UTF-16/CP1251/CP866.",
        read_only_ann(),
        |_ctx, p: ReadFileParams| {
            let path = Path::new(&p.path);
            if p.offset.is_some() || p.length.is_some() {
                let offset = p.offset.unwrap_or(0);
                let length = p.length.unwrap_or(65_536).min(1024 * 1024);
                let mut f = File::open(path)
                    .with_context(|| format!("failed to open {}", path.display()))?;
                let file_len = f.metadata()?.len();
                f.seek(SeekFrom::Start(offset))?;
                let mut buf = vec![0u8; length];
                let n = f.read(&mut buf)?;
                buf.truncate(n);
                if p.base64.unwrap_or(false) || looks_binary(&buf) {
                    return json_ok(&json!({
                        "path": p.path,
                        "offset": offset,
                        "bytes_read": n,
                        "total_size": file_len,
                        "encoding": "base64",
                        "data": BASE64_STD.encode(&buf),
                    }));
                }
                let (text, enc) = decode_text_auto(&buf);
                return json_ok(&json!({
                    "path": p.path,
                    "offset": offset,
                    "bytes_read": n,
                    "total_size": file_len,
                    "encoding": enc,
                    "data": text,
                }));
            }

            let raw =
                fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
            if looks_binary(&raw) {
                bail!(
                    "Refusing to read binary file as text ({} bytes). Use offset/length with base64=true or file_info(hexdump_bytes).",
                    raw.len()
                );
            }
            let (text, enc) = decode_text_auto(&raw);
            let start = p.start_line.unwrap_or(1).max(1) - 1;
            let max_lines = p.max_lines.unwrap_or(400).clamp(1, 5_000);
            let all_lines: Vec<&str> = text.lines().collect();
            let end = (start + max_lines).min(all_lines.len());
            let slice = if start < all_lines.len() {
                &all_lines[start..end]
            } else {
                &[]
            };
            let mut body = format!(
                "File: {} (encoding: {}, lines {}-{} of {})\n",
                p.path,
                enc,
                if slice.is_empty() { 0 } else { start + 1 },
                end,
                all_lines.len()
            );
            for (idx, line) in slice.iter().enumerate() {
                body.push_str(&format!("{:>5}: {}\n", start + idx + 1, line));
            }
            Ok(text_ok(body))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "write_file",
        "Write a file atomically (`overwrite`, `append`, or `chunk` mode with byte offset).",
        destructive_ann(),
        |_ctx, p: WriteFileParams| {
            let path = Path::new(&p.path);
            let data = if p.is_base64.unwrap_or(false) {
                BASE64_STD
                    .decode(p.content.trim())
                    .context("invalid base64 content")?
            } else {
                p.content.into_bytes()
            };
            let mode = p.mode.as_deref().unwrap_or("overwrite");
            match mode {
                "overwrite" => {
                    atomic_write(path, &data)?;
                    Ok(text_ok(format!(
                        "Successfully wrote {} bytes to {}",
                        data.len(),
                        p.path
                    )))
                }
                "append" => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
                    f.write_all(&data)?;
                    f.sync_all()?;
                    Ok(text_ok(format!(
                        "Successfully appended {} bytes to {}",
                        data.len(),
                        p.path
                    )))
                }
                "chunk" => {
                    if let Some(parent) = path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    let offset = p.offset.unwrap_or(0);
                    let mut f = OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .write(true)
                        .read(true)
                        .open(path)?;
                    f.seek(SeekFrom::Start(offset))?;
                    f.write_all(&data)?;
                    f.sync_all()?;
                    Ok(text_ok(format!(
                        "Successfully wrote chunk ({} bytes at offset {offset}) to {}",
                        data.len(),
                        p.path
                    )))
                }
                other => {
                    bail!("Unsupported mode '{other}'. Use 'overwrite', 'append', or 'chunk'.")
                }
            }
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "edit_file",
        "Apply exact surgical text replacements to a file with optional occurrence checks and .bak backup.",
        destructive_ann(),
        |_ctx, p: EditFileParams| {
            let path = Path::new(&p.path);
            let raw =
                fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
            let (mut text, _enc) = decode_text_auto(&raw);
            let mut applied = 0usize;
            for (idx, edit) in p.edits.iter().enumerate() {
                if edit.old_text.is_empty() {
                    bail!("Edit #{idx}: old_text cannot be empty");
                }
                let count = text.matches(&edit.old_text).count();
                if count == 0 {
                    bail!("Edit #{idx}: old_text not found in {}", p.path);
                }
                if let Some(expected) = edit.expected_occurrences
                    && count != expected
                {
                    bail!("Edit #{idx}: expected {expected} occurrence(s), found {count}");
                }
                text = text.replace(&edit.old_text, &edit.new_text);
                applied += count;
            }
            if p.create_backup {
                let bak = PathBuf::from(format!("{}.bak", p.path));
                let _ = fs::copy(path, bak);
            }
            atomic_write(path, text.as_bytes())?;
            Ok(text_ok(format!(
                "Successfully applied {applied} replacement(s) to {}",
                p.path
            )))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "apply_patch",
        "Apply a unified diff patch (---/+++/@@) with path-traversal protection, dry_run, and .bak backups.",
        destructive_ann(),
        |_ctx, p: ApplyPatchParams| {
            let out = apply_unified_patch(
                &p.patch_text,
                p.cwd.as_deref(),
                p.dry_run,
                p.create_backup,
            )?;
            Ok(text_ok(out))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "copy_file",
        "Copy a file or recursively copy a directory.",
        destructive_ann(),
        |_ctx, p: CopyMoveParams| {
            let bytes = copy_recursive(Path::new(&p.src), Path::new(&p.dst))?;
            Ok(text_ok(format!(
                "Successfully copied {} -> {} ({bytes} bytes)",
                p.src, p.dst
            )))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "move_file",
        "Move or rename a file or directory.",
        destructive_ann(),
        |_ctx, p: CopyMoveParams| {
            let src = Path::new(&p.src);
            let dst = Path::new(&p.dst);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent)?;
            }
            if fs::rename(src, dst).is_err() {
                copy_recursive(src, dst)?;
                if src.is_dir() {
                    fs::remove_dir_all(src)?;
                } else {
                    fs::remove_file(src)?;
                }
            }
            Ok(text_ok(format!(
                "Successfully moved {} -> {}",
                p.src, p.dst
            )))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "delete_file",
        "Delete a file or directory (supports `to_trash=true` to move to Recycle Bin).",
        destructive_ann(),
        |_ctx, p: DeleteFileParams| {
            let path = Path::new(&p.path);
            if !path.exists() {
                bail!("Path does not exist: {}", p.path);
            }
            if p.to_trash {
                trash::delete(path)
                    .with_context(|| format!("failed to move {} to Recycle Bin", path.display()))?;
                return Ok(text_ok(format!("Moved to Recycle Bin: {}", p.path)));
            }
            if path.is_dir() {
                if !p.recursive {
                    bail!(
                        "{} is a directory; pass recursive=true to delete it.",
                        p.path
                    );
                }
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
            Ok(text_ok(format!("Successfully deleted {}", p.path)))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "create_directory",
        "Create a directory and any missing parent directories.",
        destructive_ann(),
        |_ctx, p: PathOnlyParams| {
            fs::create_dir_all(&p.path)?;
            Ok(text_ok(format!("Directory ready: {}", p.path)))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "list_directory",
        "List files and subdirectories with size and type.",
        read_only_ann(),
        |ctx, p: ListDirParams| {
            let limit = p
                .max_entries
                .unwrap_or_else(|| ctx.config_snapshot().limits.list_dir_max_entries)
                .clamp(1, 50_000);
            let mut entries = Vec::new();
            for item in fs::read_dir(&p.path)? {
                let item = item?;
                let meta = item.metadata().ok();
                let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
                let size = meta
                    .as_ref()
                    .map_or(0, |m| if is_dir { 0 } else { m.len() });
                entries.push(json!({
                    "name": item.file_name().to_string_lossy(),
                    "type": if is_dir { "dir" } else { "file" },
                    "size": size,
                }));
                if entries.len() >= limit {
                    break;
                }
            }
            json_ok(&json!({ "path": p.path, "count": entries.len(), "entries": entries }))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "file_info",
        "Inspect file metadata, optional SHA-256 hash, and optional leading hexdump.",
        read_only_ann(),
        |_ctx, p: FileInfoParams| {
            let path = Path::new(&p.path);
            let meta = fs::metadata(path)?;
            let modified = meta.modified().ok().map(system_time_iso);
            let mut info = json!({
                "path": p.path,
                "type": if meta.is_dir() { "dir" } else if meta.is_file() { "file" } else { "other" },
                "size": meta.len(),
                "readonly": meta.permissions().readonly(),
                "modified": modified,
            });
            if meta.is_file() {
                if let Some(algo) = p.hash.as_deref()
                    && algo.eq_ignore_ascii_case("sha256")
                {
                    let mut f = File::open(path)?;
                    let mut hasher = Sha256::new();
                    let mut buf = [0u8; 64 * 1024];
                    loop {
                        let n = f.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        hasher.update(&buf[..n]);
                    }
                    info["sha256"] = json!(hex::encode(hasher.finalize()));
                }
                if let Some(nbytes) = p.hexdump_bytes {
                    let cap = nbytes.min(4096);
                    let mut f = File::open(path)?;
                    let mut buf = vec![0u8; cap];
                    let n = f.read(&mut buf)?;
                    buf.truncate(n);
                    info["hexdump"] = json!(format_hexdump(&buf));
                }
            }
            json_ok(&info)
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "tail_file",
        "Read the last N lines of a text file.",
        read_only_ann(),
        |_ctx, p: TailFileParams| {
            let n = p.lines.unwrap_or(50).clamp(1, 5_000);
            let mut f = File::open(&p.path)?;
            let len = f.metadata()?.len();
            let window = len.min(512 * 1024);
            f.seek(SeekFrom::Start(len - window))?;
            let mut buf = Vec::with_capacity(window as usize);
            f.read_to_end(&mut buf)?;
            let (text, _enc) = decode_text_auto(&buf);
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(n);
            Ok(text_ok(lines[start..].join("\n")))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "search_grep",
        "Fast ripgrep-style recursive text/regex search respecting .gitignore, deadlines, and CP1251/UTF-8.",
        read_only_ann(),
        |ctx, p: SearchGrepParams| {
            let limits = ctx.config_snapshot().limits;
            let max_matches = p.max_matches.unwrap_or(limits.grep_max_matches).min(5_000);
            let max_files = p.max_files.unwrap_or(limits.grep_max_files).min(200_000);
            let deadline = Instant::now()
                + Duration::from_secs(p.deadline_secs.unwrap_or(limits.grep_deadline_secs).max(1));

            let pattern_str = if p.regex {
                p.pattern.clone()
            } else {
                regex::escape(&p.pattern)
            };
            let re = RegexBuilder::new(&pattern_str)
                .case_insensitive(!p.case_sensitive)
                .build()
                .context("invalid search pattern")?;

            let mut matches = Vec::new();
            let mut files_scanned = 0usize;
            let mut truncated = false;

            for entry in WalkBuilder::new(&p.root)
                .hidden(false)
                .build()
                .filter_map(|e| e.ok())
            {
                if Instant::now() >= deadline
                    || files_scanned >= max_files
                    || matches.len() >= max_matches
                {
                    truncated = true;
                    break;
                }
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let path = entry.path();
                if entry.metadata().map(|m| m.len()).unwrap_or(0) > 8 * 1024 * 1024 {
                    continue;
                }
                files_scanned += 1;
                let Ok(bytes) = fs::read(path) else {
                    continue;
                };
                if looks_binary(&bytes) {
                    continue;
                }
                let (text, _enc) = decode_text_auto(&bytes);
                for (idx, line) in text.lines().enumerate() {
                    if re.is_match(line) {
                        matches.push(MatchItem {
                            path: path.display().to_string(),
                            line: idx + 1,
                            text: line.chars().take(240).collect(),
                        });
                        if matches.len() >= max_matches {
                            truncated = true;
                            break;
                        }
                    }
                }
            }

            json_ok(&json!({
                "root": p.root,
                "pattern": p.pattern,
                "files_scanned": files_scanned,
                "truncated": truncated,
                "matches": matches,
            }))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "find_files",
        "Find files recursively with optional substring, extension, and size filters.",
        read_only_ann(),
        |_ctx, p: FindFilesParams| {
            let max_results = p.max_results.unwrap_or(500).clamp(1, 10_000);
            let name_needle = p.name_contains.map(|s| s.to_lowercase());
            let ext_needle = p
                .extension
                .map(|s| s.trim_start_matches('.').to_lowercase());
            let mut found = Vec::new();
            for entry in WalkBuilder::new(&p.root)
                .hidden(false)
                .build()
                .filter_map(|e| e.ok())
            {
                if found.len() >= max_results {
                    break;
                }
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let path = entry.path();
                let fname = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if let Some(ref needle) = name_needle
                    && !fname.contains(needle)
                {
                    continue;
                }
                if let Some(ref ext) = ext_needle {
                    let fext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_lowercase();
                    if fext != *ext {
                        continue;
                    }
                }
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if let Some(min_s) = p.min_size
                    && size < min_s
                {
                    continue;
                }
                if let Some(max_s) = p.max_size
                    && size > max_s
                {
                    continue;
                }
                found.push(json!({ "path": path.display().to_string(), "size": size }));
            }
            json_ok(&json!({ "count": found.len(), "files": found }))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "disk_usage",
        "Report system disk volumes (when path omitted) or recursive directory size (when path provided).",
        read_only_ann(),
        |_ctx, p: DiskUsageParams| {
            if let Some(ref dir) = p.path {
                let max_files = p.max_files.unwrap_or(100_000);
                let mut total_bytes = 0u64;
                let mut file_count = 0usize;
                for entry in WalkBuilder::new(dir)
                    .hidden(false)
                    .ignore(false)
                    .git_ignore(false)
                    .build()
                    .filter_map(|e| e.ok())
                {
                    if file_count >= max_files {
                        break;
                    }
                    if entry.file_type().is_some_and(|ft| ft.is_file()) {
                        total_bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
                        file_count += 1;
                    }
                }
                return json_ok(&json!({
                    "path": dir,
                    "files": file_count,
                    "total_bytes": total_bytes,
                    "total_mb": (total_bytes as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0,
                }));
            }

            let disks = Disks::new_with_refreshed_list()
                .context("failed to query disk volumes")?;
            let list: Vec<_> = disks
                .iter()
                .map(|d| {
                    json!({
                        "name": d.name().to_string_lossy(),
                        "mount": d.mount_point().display().to_string(),
                        "total_gb": (d.total_space() as f64 / 1e9 * 100.0).round() / 100.0,
                        "free_gb": (d.available_space() as f64 / 1e9 * 100.0).round() / 100.0,
                    })
                })
                .collect();
            json_ok(&json!({ "volumes": list }))
        },
    );

    registry.register_sync(
        ToolGroup::CoreFiles,
        "batch_file_operations",
        "Execute a sequence of file operations (`mkdir`, `copy`, `move`, `delete`).",
        destructive_ann(),
        |_ctx, p: BatchFileOpsParams| {
            let mut results = Vec::new();
            for op in p.operations {
                match op.op.as_str() {
                    "mkdir" => {
                        fs::create_dir_all(&op.path)?;
                        results.push(format!("mkdir OK: {}", op.path));
                    }
                    "copy" => {
                        let dst = op.dst.as_deref().context("copy requires 'dst' field")?;
                        copy_recursive(Path::new(&op.path), Path::new(dst))?;
                        results.push(format!("copy OK: {} -> {dst}", op.path));
                    }
                    "move" => {
                        let dst = op.dst.as_deref().context("move requires 'dst' field")?;
                        fs::rename(&op.path, dst)?;
                        results.push(format!("move OK: {} -> {dst}", op.path));
                    }
                    "delete" => {
                        let target = Path::new(&op.path);
                        if op.to_trash {
                            trash::delete(target)?;
                        } else if target.is_dir() && op.recursive {
                            fs::remove_dir_all(target)?;
                        } else {
                            fs::remove_file(target)?;
                        }
                        results.push(format!("delete OK: {}", op.path));
                    }
                    other => bail!("Unknown batch op: '{other}'"),
                }
            }
            json_ok(&json!({ "completed": results.len(), "results": results }))
        },
    );
}
