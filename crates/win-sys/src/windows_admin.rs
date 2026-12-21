//! Windows administration tools (`ToolGroup::WinAdmin`):
//! Event Log, Services, Scheduled Tasks, Registry (read-only), and ETW (`wpr.exe`).
//! All restricted operations handle `ERROR_ACCESS_DENIED` gracefully with `requires_admin: true`.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use mcp_core::config::ToolGroup;
use mcp_core::registry::{ToolRegistry, destructive_ann, json_ok, read_only_ann};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::ring_buffer::decode_console_bytes;
use crate::win_helpers::{admin_note_json, is_elevated};

#[cfg(windows)]
use crate::win_helpers::is_access_denied_win32;
#[cfg(windows)]
use windows::Win32::System::EventLog::{
    EVT_HANDLE, EvtClose, EvtNext, EvtQuery, EvtQueryChannelPath, EvtQueryReverseDirection,
    EvtRender, EvtRenderEventXml,
};
#[cfg(windows)]
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_CONFIG, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    HKEY_USERS, KEY_READ, REG_BINARY, REG_DWORD, REG_EXPAND_SZ, REG_MULTI_SZ, REG_QWORD, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW,
};
#[cfg(windows)]
use windows::Win32::System::Services::{
    CloseServiceHandle, ENUM_SERVICE_STATUS_PROCESSW, EnumServicesStatusExW, OpenSCManagerW,
    SC_ENUM_PROCESS_INFO, SC_MANAGER_ENUMERATE_SERVICE, SERVICE_STATE_ALL, SERVICE_WIN32,
};
#[cfg(windows)]
use windows::core::{PCWSTR, PWSTR};

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EventLogQueryParams {
    /// Channel name: `Application` (default), `System`, `Security`, etc.
    pub channel: Option<String>,
    /// Optional XPath filter (default `*`).
    pub query: Option<String>,
    /// Max events to return (default 15, max 100).
    pub max_events: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ServiceQueryParams {
    pub name_filter: Option<String>,
    pub state_filter: Option<String>,
    pub max_results: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ScheduledTaskQueryParams {
    pub name_filter: Option<String>,
    pub max_results: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RegistryQueryParams {
    /// Hive: `HKLM`, `HKCU`, `HKCR`, `HKU`, `HKCC`.
    pub hive: String,
    /// Subkey path (e.g. `SOFTWARE\\Microsoft\\Windows\\CurrentVersion`).
    pub path: String,
    pub max_items: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EtwControlParams {
    /// `status`, `start`, or `stop`.
    pub action: String,
    /// WPR profile for `start` (default `GeneralProfile`).
    pub profile: Option<String>,
    /// Output `.etl` filename for `stop`.
    pub filename: Option<String>,
}

fn parse_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                if in_quotes && chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    in_quotes = !in_quotes;
                }
            }
            ',' if !in_quotes => {
                fields.push(std::mem::take(&mut cur));
            }
            other => cur.push(other),
        }
    }
    fields.push(cur);
    fields
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::WinAdmin,
        "event_log_query",
        "Query Windows Event Log channels natively via EvtQuery (returns requires_admin on Security channel if non-elevated).",
        read_only_ann(),
        |_ctx, p: EventLogQueryParams| {
            let channel = p.channel.unwrap_or_else(|| "Application".to_string());
            let xpath = p.query.unwrap_or_else(|| "*".to_string());
            let max_events = p.max_events.unwrap_or(15).clamp(1, 100);
            #[cfg(windows)]
            {
                let ch_w = to_wide(&channel);
                let q_w = to_wide(&xpath);
                // SAFETY: Uses Windows Event Log EvtQuery/EvtNext/EvtRender and closes every returned EVT_HANDLE.
                unsafe {
                    let q_handle = match EvtQuery(
                        None,
                        PCWSTR(ch_w.as_ptr()),
                        PCWSTR(q_w.as_ptr()),
                        EvtQueryChannelPath.0 | EvtQueryReverseDirection.0,
                    ) {
                        Ok(h) => h,
                        Err(e) => {
                            if is_access_denied_win32(&e) {
                                return json_ok(&admin_note_json(format!(
                                    "Cannot query Event Log channel '{channel}': {e}"
                                )));
                            }
                            return Err(e.into());
                        }
                    };
                    let mut handles = vec![0isize; max_events];
                    let mut returned = 0u32;
                    let next_res = EvtNext(q_handle, &mut handles, 2_000, 0, &mut returned);
                    let mut events = Vec::new();
                    if next_res.is_ok() {
                        let mut buf = vec![0u16; 16_384];
                        for &raw_evt in handles.iter().take(returned as usize) {
                            let evt = EVT_HANDLE(raw_evt);
                            let mut used = 0u32;
                            let mut prop_count = 0u32;
                            if EvtRender(
                                None,
                                evt,
                                EvtRenderEventXml.0,
                                (buf.len() * 2) as u32,
                                Some(buf.as_mut_ptr().cast()),
                                &mut used,
                                &mut prop_count,
                            )
                            .is_ok()
                            {
                                let u16_len = (used as usize / 2).min(buf.len());
                                let xml = String::from_utf16_lossy(&buf[..u16_len])
                                    .trim_end_matches('\0')
                                    .to_string();
                                events.push(xml);
                            }
                            let _ = EvtClose(evt);
                        }
                    }
                    let _ = EvtClose(q_handle);
                    json_ok(&json!({
                        "channel": channel,
                        "count": events.len(),
                        "events_xml": events,
                    }))
                }
            }
            #[cfg(not(windows))]
            {
                let _ = (channel, xpath, max_events);
                json_ok(&json!({ "events_xml": [] }))
            }
        },
    );

    registry.register_sync(
        ToolGroup::WinAdmin,
        "service_query",
        "Enumerate Windows services natively via OpenSCManagerW/EnumServicesStatusExW.",
        read_only_ann(),
        |_ctx, p: ServiceQueryParams| {
            #[cfg(windows)]
            {
                let name_filter = p.name_filter.map(|s| s.to_lowercase());
                let state_filter = p.state_filter.map(|s| s.to_lowercase());
                let max_res = p.max_results.unwrap_or(150).clamp(1, 1000);
                // SAFETY: Opens SC Manager read-only, enumerates Win32 services, closes SC handle.
                unsafe {
                    let scm = match OpenSCManagerW(None, None, SC_MANAGER_ENUMERATE_SERVICE) {
                        Ok(h) => h,
                        Err(e) => {
                            if is_access_denied_win32(&e) {
                                return json_ok(&admin_note_json(format!(
                                    "OpenSCManagerW denied: {e}"
                                )));
                            }
                            return Err(e.into());
                        }
                    };
                    let mut bytes_needed = 0u32;
                    let mut services_returned = 0u32;
                    let mut resume = 0u32;
                    let _ = EnumServicesStatusExW(
                        scm,
                        SC_ENUM_PROCESS_INFO,
                        SERVICE_WIN32,
                        SERVICE_STATE_ALL,
                        None,
                        &mut bytes_needed,
                        &mut services_returned,
                        Some(&mut resume),
                        None,
                    );
                    let mut buf = vec![0u8; bytes_needed.max(1) as usize];
                    let res = EnumServicesStatusExW(
                        scm,
                        SC_ENUM_PROCESS_INFO,
                        SERVICE_WIN32,
                        SERVICE_STATE_ALL,
                        Some(&mut buf),
                        &mut bytes_needed,
                        &mut services_returned,
                        Some(&mut resume),
                        None,
                    );
                    let _ = CloseServiceHandle(scm);
                    if let Err(e) = res {
                        if is_access_denied_win32(&e) {
                            return json_ok(&admin_note_json(format!(
                                "EnumServicesStatusExW denied: {e}"
                            )));
                        }
                        return Err(e.into());
                    }
                    let entries = std::slice::from_raw_parts(
                        buf.as_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(),
                        services_returned as usize,
                    );
                    let mut list = Vec::new();
                    for item in entries {
                        let name = item.lpServiceName.to_string().unwrap_or_default();
                        let display = item.lpDisplayName.to_string().unwrap_or_default();
                        let state = match item.ServiceStatusProcess.dwCurrentState.0 {
                            1 => "STOPPED",
                            2 => "START_PENDING",
                            3 => "STOP_PENDING",
                            4 => "RUNNING",
                            5 => "CONTINUE_PENDING",
                            6 => "PAUSE_PENDING",
                            7 => "PAUSED",
                            _ => "UNKNOWN",
                        };
                        if let Some(ref nf) = name_filter
                            && !name.to_lowercase().contains(nf)
                            && !display.to_lowercase().contains(nf)
                        {
                            continue;
                        }
                        if let Some(ref sf) = state_filter
                            && !state.to_lowercase().contains(sf)
                        {
                            continue;
                        }
                        list.push(json!({
                            "name": name,
                            "display_name": display,
                            "state": state,
                            "pid": item.ServiceStatusProcess.dwProcessId,
                        }));
                        if list.len() >= max_res {
                            break;
                        }
                    }
                    json_ok(&json!({ "count": list.len(), "services": list }))
                }
            }
            #[cfg(not(windows))]
            {
                let _ = p;
                json_ok(&json!({ "services": [] }))
            }
        },
    );

    registry.register_async(
        ToolGroup::WinAdmin,
        "scheduled_task_query",
        "List Windows scheduled tasks using `schtasks /query /fo CSV` with timeout.",
        read_only_ann(),
        |_ctx, p: ScheduledTaskQueryParams| async move {
            let mut cmd = Command::new("schtasks");
            cmd.args(["/query", "/fo", "CSV", "/nh"]);
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            let out = tokio::time::timeout(Duration::from_secs(15), cmd.output())
                .await
                .context("schtasks timed out")?
                .context("failed to run schtasks")?;
            let (text, _) = decode_console_bytes(&out.stdout);
            let filter = p.name_filter.map(|s| s.to_lowercase());
            let limit = p.max_results.unwrap_or(100).clamp(1, 500);
            let mut tasks = Vec::new();
            for line in text.lines() {
                let cols = parse_csv_line(line.trim());
                if cols.len() < 3 {
                    continue;
                }
                let name = &cols[0];
                if let Some(ref f) = filter
                    && !name.to_lowercase().contains(f)
                {
                    continue;
                }
                tasks.push(json!({
                    "task_name": name,
                    "next_run": cols[1],
                    "status": cols[2],
                }));
                if tasks.len() >= limit {
                    break;
                }
            }
            json_ok(&json!({ "count": tasks.len(), "tasks": tasks }))
        },
    );

    registry.register_sync(
        ToolGroup::WinAdmin,
        "registry_query",
        "Read-only query of a Windows Registry key's subkeys and values (handles ERROR_ACCESS_DENIED gracefully).",
        read_only_ann(),
        |_ctx, p: RegistryQueryParams| {
            #[cfg(windows)]
            {
                let root = match p.hive.trim().to_ascii_uppercase().as_str() {
                    "HKLM" | "HKEY_LOCAL_MACHINE" => HKEY_LOCAL_MACHINE,
                    "HKCU" | "HKEY_CURRENT_USER" => HKEY_CURRENT_USER,
                    "HKCR" | "HKEY_CLASSES_ROOT" => HKEY_CLASSES_ROOT,
                    "HKU" | "HKEY_USERS" => HKEY_USERS,
                    "HKCC" | "HKEY_CURRENT_CONFIG" => HKEY_CURRENT_CONFIG,
                    other => bail!("Unsupported hive '{other}'. Use HKLM, HKCU, HKCR, HKU, or HKCC."),
                };
                let max_items = p.max_items.unwrap_or(100).clamp(1, 500);
                let subkey_w = to_wide(&p.path);
                // SAFETY: Read-only registry enumeration with properly sized buffers and RegCloseKey cleanup.
                unsafe {
                    let mut hkey = HKEY::default();
                    let open_res = RegOpenKeyExW(
                        root,
                        PCWSTR(subkey_w.as_ptr()),
                        Some(0),
                        KEY_READ,
                        &mut hkey,
                    );
                    if open_res != windows::Win32::Foundation::ERROR_SUCCESS {
                        if open_res == windows::Win32::Foundation::ERROR_ACCESS_DENIED {
                            return json_ok(&admin_note_json(format!(
                                "Access denied opening {}\\{}",
                                p.hive, p.path
                            )));
                        }
                        bail!("RegOpenKeyExW failed for {}\\{}: {:?}", p.hive, p.path, open_res);
                    }

                    let mut subkeys = Vec::new();
                    for idx in 0..max_items as u32 {
                        let mut name_buf = [0u16; 260];
                        let mut name_len = name_buf.len() as u32;
                        let st = RegEnumKeyExW(
                            hkey,
                            idx,
                            Some(PWSTR(name_buf.as_mut_ptr())),
                            &mut name_len,
                            None,
                            None,
                            None,
                            None,
                        );
                        if st != windows::Win32::Foundation::ERROR_SUCCESS {
                            break;
                        }
                        subkeys.push(String::from_utf16_lossy(&name_buf[..name_len as usize]));
                    }

                    let mut values = serde_json::Map::new();
                    for idx in 0..max_items as u32 {
                        let mut name_buf = [0u16; 512];
                        let mut name_len = name_buf.len() as u32;
                        let mut vtype = 0u32;
                        let mut data_buf = vec![0u8; 4096];
                        let mut data_len = data_buf.len() as u32;
                        let st = RegEnumValueW(
                            hkey,
                            idx,
                            Some(PWSTR(name_buf.as_mut_ptr())),
                            &mut name_len,
                            None,
                            Some(&mut vtype),
                            Some(data_buf.as_mut_ptr()),
                            Some(&mut data_len),
                        );
                        if st != windows::Win32::Foundation::ERROR_SUCCESS {
                            break;
                        }
                        let vname = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                        let data = &data_buf[..data_len as usize];
                        let val_json: Value = match REG_VALUE_TYPE(vtype) {
                            REG_SZ | REG_EXPAND_SZ => {
                                let u16s: Vec<u16> = data
                                    .as_chunks::<2>()
                                    .0
                                    .iter()
                                    .map(|&c| u16::from_le_bytes(c))
                                    .collect();
                                json!(String::from_utf16_lossy(&u16s).trim_end_matches('\0'))
                            }
                            REG_MULTI_SZ => {
                                let u16s: Vec<u16> = data
                                    .as_chunks::<2>()
                                    .0
                                    .iter()
                                    .map(|&c| u16::from_le_bytes(c))
                                    .collect();
                                let items: Vec<String> = String::from_utf16_lossy(&u16s)
                                    .split('\0')
                                    .filter(|s| !s.is_empty())
                                    .map(ToString::to_string)
                                    .collect();
                                json!(items)
                            }
                            REG_DWORD if data.len() >= 4 => {
                                json!(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
                            }
                            REG_QWORD if data.len() >= 8 => {
                                json!(u64::from_le_bytes([
                                    data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7]
                                ]))
                            }
                            REG_BINARY => json!(format!("<binary {} bytes>", data.len())),
                            _ => json!(format!("<type {} {} bytes>", vtype, data.len())),
                        };
                        values.insert(if vname.is_empty() { "(Default)".to_string() } else { vname }, val_json);
                    }
                    let _ = RegCloseKey(hkey);
                    json_ok(&json!({
                        "hive": p.hive,
                        "path": p.path,
                        "subkeys": subkeys,
                        "values": values,
                    }))
                }
            }
            #[cfg(not(windows))]
            {
                let _ = p;
                bail!("registry_query is Windows-only")
            }
        },
    );

    registry.register_async(
        ToolGroup::WinAdmin,
        "etw_control",
        "Control Windows Performance Recorder (ETW) traces (`status`, `start`, `stop`). Requires Administrator for start/stop.",
        destructive_ann(),
        |ctx, p: EtwControlParams| async move {
            let action = p.action.to_lowercase();
            if matches!(action.as_str(), "start" | "stop") && !is_elevated() {
                return json_ok(&admin_note_json(
                    "ETW recording (wpr.exe -start/-stop) requires Administrator privileges.",
                ));
            }
            let mut cmd = Command::new("wpr.exe");
            match action.as_str() {
                "status" => {
                    cmd.arg("-status");
                }
                "start" => {
                    let profile = p.profile.unwrap_or_else(|| "GeneralProfile".to_string());
                    cmd.args(["-start", &profile, "-filemode"]);
                }
                "stop" => {
                    let traces_dir = ctx.paths.root.join("traces");
                    std::fs::create_dir_all(&traces_dir)?;
                    let name = p
                        .filename
                        .unwrap_or_else(|| format!("trace_{}.etl", chrono::Utc::now().format("%Y%m%d_%H%M%S")));
                    let out_path = traces_dir.join(name);
                    cmd.args(["-stop", &out_path.display().to_string()]);
                }
                other => bail!("Unsupported etw_control action '{other}'. Use 'status', 'start', or 'stop'."),
            }
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            let out = tokio::time::timeout(Duration::from_secs(60), cmd.output())
                .await
                .context("wpr.exe timed out")?
                .context("failed to run wpr.exe")?;
            let (stdout, _) = decode_console_bytes(&out.stdout);
            let (stderr, _) = decode_console_bytes(&out.stderr);
            json_ok(&json!({
                "action": action,
                "exit_code": out.status.code(),
                "stdout": stdout.trim(),
                "stderr": stderr.trim(),
            }))
        },
    );
}
