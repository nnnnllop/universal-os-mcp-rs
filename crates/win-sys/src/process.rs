//! Native Win32 process inspection, file locks (Restart Manager), and network port ownership.

use std::net::Ipv4Addr;

use anyhow::{Context, Result};
use mcp_core::config::ToolGroup;
use mcp_core::registry::{ToolRegistry, destructive_ann, json_ok, read_only_ann};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sysinfo::{Networks, Pid, System};

use crate::win_helpers::{admin_note_json, is_elevated, kill_process_tree};

#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, ERROR_MORE_DATA, HANDLE};
#[cfg(windows)]
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_ALL,
};
#[cfg(windows)]
use windows::Win32::Networking::WinSock::AF_INET;
#[cfg(windows)]
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE,
    TH32CS_SNAPMODULE32, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
};
#[cfg(windows)]
use windows::Win32::System::RestartManager::{
    CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources,
    RmStartSession,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    GetProcessHandleCount, OpenProcess, OpenThread, PROCESS_QUERY_LIMITED_INFORMATION,
    THREAD_QUERY_LIMITED_INFORMATION,
};
#[cfg(windows)]
use windows::core::{PCWSTR, PWSTR};

#[cfg(windows)]
use crate::win_helpers::is_access_denied_win32;

fn utf16_z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(windows)]
fn tcp_state_name(state: u32) -> &'static str {
    match state {
        1 => "CLOSED",
        2 => "LISTEN",
        3 => "SYN_SENT",
        4 => "SYN_RCVD",
        5 => "ESTABLISHED",
        6 => "FIN_WAIT1",
        7 => "FIN_WAIT2",
        8 => "CLOSE_WAIT",
        9 => "CLOSING",
        10 => "LAST_ACK",
        11 => "TIME_WAIT",
        12 => "DELETE_TCB",
        _ => "UNKNOWN",
    }
}

pub fn list_tcp_owner_table(
    pid_filter: Option<u32>,
    port_filter: Option<u16>,
) -> Result<Vec<Value>> {
    #[cfg(windows)]
    {
        // SAFETY: Two-step Win32 GetExtendedTcpTable query with properly sized buffer.
        unsafe {
            let mut size = 0u32;
            let _ = GetExtendedTcpTable(
                None,
                &mut size,
                false,
                AF_INET.0 as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            );
            if size == 0 {
                return Ok(Vec::new());
            }
            let mut buf = vec![0u8; size as usize];
            let ret = GetExtendedTcpTable(
                Some(buf.as_mut_ptr().cast()),
                &mut size,
                false,
                AF_INET.0 as u32,
                TCP_TABLE_OWNER_PID_ALL,
                0,
            );
            if ret != 0 {
                anyhow::bail!("GetExtendedTcpTable failed with Win32 error {ret}");
            }
            let table = &*(buf.as_ptr().cast::<MIB_TCPTABLE_OWNER_PID>());
            let count = table.dwNumEntries as usize;
            let rows = std::slice::from_raw_parts(table.table.as_ptr(), count);
            let mut out = Vec::new();
            for row in rows {
                let local_port = u16::from_be(row.dwLocalPort as u16);
                let remote_port = u16::from_be(row.dwRemotePort as u16);
                if let Some(pf) = pid_filter
                    && row.dwOwningPid != pf
                {
                    continue;
                }
                if let Some(port) = port_filter
                    && local_port != port
                {
                    continue;
                }
                let local_ip = Ipv4Addr::from(u32::from_be(row.dwLocalAddr));
                let remote_ip = Ipv4Addr::from(u32::from_be(row.dwRemoteAddr));
                out.push(json!({
                    "pid": row.dwOwningPid,
                    "state": tcp_state_name(row.dwState),
                    "local": format!("{local_ip}:{local_port}"),
                    "local_port": local_port,
                    "remote": format!("{remote_ip}:{remote_port}"),
                    "remote_port": remote_port,
                }));
            }
            Ok(out)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (pid_filter, port_filter);
        Ok(Vec::new())
    }
}

#[cfg(windows)]
fn inspect_modules(pid: u32) -> Value {
    // SAFETY: Snapshot modules for PID via ToolHelp32 and close snapshot handle before returning.
    unsafe {
        let snap = match CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) {
            Ok(h) => h,
            Err(e) => {
                if is_access_denied_win32(&e) {
                    return admin_note_json(format!("Cannot enumerate modules for PID {pid}: {e}"));
                }
                return json!({ "error": e.to_string(), "modules": [] });
            }
        };
        let mut entry = MODULEENTRY32W {
            dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
            ..Default::default()
        };
        let mut modules = Vec::new();
        if Module32FirstW(snap, &mut entry).is_ok() {
            loop {
                modules.push(json!({
                    "name": utf16_z_to_string(&entry.szModule),
                    "path": utf16_z_to_string(&entry.szExePath),
                    "size_bytes": entry.modBaseSize,
                }));
                if modules.len() >= 256 || Module32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        json!({ "count": modules.len(), "modules": modules })
    }
}

#[cfg(windows)]
fn inspect_threads(pid: u32) -> Value {
    // SAFETY: Snapshot system threads and filter by owner PID.
    unsafe {
        let snap = match CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) {
            Ok(h) => h,
            Err(e) => return json!({ "error": e.to_string(), "threads": [] }),
        };
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut threads = Vec::new();
        if Thread32First(snap, &mut entry).is_ok() {
            loop {
                if entry.th32OwnerProcessID == pid {
                    threads.push(json!({
                        "tid": entry.th32ThreadID,
                        "base_priority": entry.tpBasePri,
                    }));
                    if threads.len() >= 512 {
                        break;
                    }
                }
                if Thread32Next(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        json!({ "count": threads.len(), "threads": threads })
    }
}

#[cfg(windows)]
fn inspect_handle_count(pid: u32) -> Value {
    // SAFETY: Opens process with limited query rights to call GetProcessHandleCount, then closes handle.
    unsafe {
        let h: HANDLE = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(e) => {
                if is_access_denied_win32(&e) {
                    return admin_note_json(format!(
                        "Cannot query handle count for PID {pid}: {e}"
                    ));
                }
                return json!({ "error": e.to_string() });
            }
        };
        let mut count = 0u32;
        let res = GetProcessHandleCount(h, &mut count);
        let _ = CloseHandle(h);
        match res {
            Ok(()) => json!({ "handle_count": count }),
            Err(e) => {
                if is_access_denied_win32(&e) {
                    admin_note_json(format!("GetProcessHandleCount denied for PID {pid}: {e}"))
                } else {
                    json!({ "error": e.to_string() })
                }
            }
        }
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct SystemInfoParams {}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ListProcessesParams {
    pub name_filter: Option<String>,
    pub max_lines: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KillProcessParams {
    pub pid: u32,
    #[serde(default = "default_true")]
    pub tree: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProcessInspectParams {
    pub pid: u32,
    #[serde(default = "default_true")]
    pub include_children: bool,
    #[serde(default)]
    pub include_modules: bool,
    #[serde(default)]
    pub include_threads: bool,
    #[serde(default)]
    pub include_connections: bool,
    #[serde(default)]
    pub include_handles: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProcessStackParams {
    pub pid: u32,
    pub max_threads: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileLocksParams {
    pub path: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct NetworkInfoParams {
    /// Optional TCP port filter (acts as `port_owner`).
    pub port: Option<u16>,
    /// Optional PID filter for TCP connections.
    pub pid: Option<u32>,
    #[serde(default = "default_true")]
    pub include_interfaces: bool,
    #[serde(default = "default_true")]
    pub include_connections: bool,
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::SystemJobs,
        "system_info",
        "Get OS, CPU, memory, hostname, and elevation (Administrator) status.",
        read_only_ann(),
        |_ctx, _p: SystemInfoParams| {
            let mut sys = System::new_all().context("System::new_all failed")?;
            sys.refresh_memory();
            let cpu_brand = sys
                .cpus()
                .first()
                .map(|c| c.brand().to_string())
                .unwrap_or_default();
            json_ok(&json!({
                "os_name": System::name().ok(),
                "os_version": System::os_version().ok(),
                "kernel_version": System::kernel_version().ok(),
                "hostname": System::host_name().ok(),
                "cpu_brand": cpu_brand,
                "cpu_count": sys.cpus().len(),
                "total_memory_mb": sys.total_memory() / (1024 * 1024),
                "available_memory_mb": sys.available_memory() / (1024 * 1024),
                "is_admin": is_elevated(),
            }))
        },
    );

    registry.register_sync(
        ToolGroup::SystemJobs,
        "list_processes",
        "List running processes with optional name filter.",
        read_only_ann(),
        |_ctx, p: ListProcessesParams| {
            let mut sys = System::new_all().context("System::new_all failed")?;
            sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            let filter = p.name_filter.map(|s| s.to_lowercase());
            let limit = p.max_lines.unwrap_or(100).clamp(1, 2000);
            let mut rows = Vec::new();
            for (pid, proc_) in sys.processes() {
                let name = proc_.name().to_string_lossy().to_string();
                if let Some(ref needle) = filter
                    && !name.to_lowercase().contains(needle)
                {
                    continue;
                }
                rows.push((
                    proc_.memory(),
                    json!({
                        "pid": pid.as_u32(),
                        "parent_pid": proc_.parent().map(|pp| pp.as_u32()),
                        "name": name,
                        "memory_mb": (proc_.memory() as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0,
                        "cpu_percent": (proc_.cpu_usage() * 10.0).round() / 10.0,
                    }),
                ));
            }
            rows.sort_by_key(|b| std::cmp::Reverse(b.0));
            let items: Vec<Value> = rows.into_iter().take(limit).map(|(_, v)| v).collect();
            json_ok(&json!({ "count": items.len(), "processes": items }))
        },
    );

    registry.register_async(
        ToolGroup::SystemJobs,
        "kill_process",
        "Terminate a process (and optionally its child tree) with clear Administrator hints on access denied.",
        destructive_ann(),
        |_ctx, p: KillProcessParams| async move {
            let detail = kill_process_tree(p.pid, p.tree).await?;
            json_ok(&json!({ "pid": p.pid, "tree": p.tree, "detail": detail }))
        },
    );

    registry.register_sync(
        ToolGroup::SystemJobs,
        "process_inspect",
        "Inspect a process (details, children, modules, threads, TCP connections, handle count) with graceful ERROR_ACCESS_DENIED partial results.",
        read_only_ann(),
        |_ctx, p: ProcessInspectParams| {
            let mut sys = System::new_all().context("System::new_all failed")?;
            sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            let target = Pid::from_u32(p.pid);
            let mut result = json!({
                "pid": p.pid,
                "is_admin": is_elevated(),
            });
            if let Some(proc_) = sys.process(target) {
                result["name"] = json!(proc_.name().to_string_lossy());
                result["parent_pid"] = json!(proc_.parent().map(|pp| pp.as_u32()));
                result["exe"] = json!(proc_.exe().map(|e| e.display().to_string()));
                result["cwd"] = json!(proc_.cwd().map(|e| e.display().to_string()));
                result["cmdline"] = json!(
                    proc_.cmd()
                        .iter()
                        .map(|s| s.to_string_lossy().to_string())
                        .collect::<Vec<_>>()
                );
                result["memory_mb"] =
                    json!((proc_.memory() as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0);
                result["status"] = json!(format!("{:?}", proc_.status()));
            } else {
                result["warning"] = json!(format!(
                    "Process PID {} not found or metadata inaccessible",
                    p.pid
                ));
            }

            if p.include_children {
                let children: Vec<Value> = sys
                    .processes()
                    .iter()
                    .filter(|(_, pr)| pr.parent() == Some(target))
                    .map(|(cpid, pr)| {
                        json!({
                            "pid": cpid.as_u32(),
                            "name": pr.name().to_string_lossy(),
                        })
                    })
                    .collect();
                result["children"] = json!(children);
            }

            #[cfg(windows)]
            {
                if p.include_modules {
                    result["modules"] = inspect_modules(p.pid);
                }
                if p.include_threads {
                    result["threads"] = inspect_threads(p.pid);
                }
                if p.include_handles {
                    result["handles"] = inspect_handle_count(p.pid);
                }
            }
            if p.include_connections {
                match list_tcp_owner_table(Some(p.pid), None) {
                    Ok(conns) => result["connections"] = json!(conns),
                    Err(e) => result["connections"] = json!({ "error": e.to_string() }),
                }
            }
            json_ok(&result)
        },
    );

    registry.register_sync(
        ToolGroup::SystemJobs,
        "process_stack",
        "Inspect thread IDs and accessibility status for a process (best-effort; reports requires_admin on protected processes).",
        read_only_ann(),
        |_ctx, p: ProcessStackParams| {
            #[cfg(windows)]
            {
                let max_t = p.max_threads.unwrap_or(64).clamp(1, 512);
                let mut threads = Vec::new();
                let mut denied_count = 0usize;
                // SAFETY: Snapshots threads via ToolHelp32 and opens each briefly with limited query rights.
                unsafe {
                    let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)
                        .context("CreateToolhelp32Snapshot failed")?;
                    let mut entry = THREADENTRY32 {
                        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
                        ..Default::default()
                    };
                    if Thread32First(snap, &mut entry).is_ok() {
                        loop {
                            if entry.th32OwnerProcessID == p.pid {
                                match OpenThread(
                                    THREAD_QUERY_LIMITED_INFORMATION,
                                    false,
                                    entry.th32ThreadID,
                                ) {
                                    Ok(th) => {
                                        let _ = CloseHandle(th);
                                        threads.push(json!({
                                            "tid": entry.th32ThreadID,
                                            "base_priority": entry.tpBasePri,
                                            "accessible": true,
                                        }));
                                    }
                                    Err(e) => {
                                        let denied = is_access_denied_win32(&e);
                                        if denied {
                                            denied_count += 1;
                                        }
                                        threads.push(json!({
                                            "tid": entry.th32ThreadID,
                                            "base_priority": entry.tpBasePri,
                                            "accessible": false,
                                            "access_denied": denied,
                                        }));
                                    }
                                }
                                if threads.len() >= max_t {
                                    break;
                                }
                            }
                            if Thread32Next(snap, &mut entry).is_err() {
                                break;
                            }
                        }
                    }
                    let _ = CloseHandle(snap);
                }
                json_ok(&json!({
                    "pid": p.pid,
                    "thread_count": threads.len(),
                    "access_denied_threads": denied_count,
                    "requires_admin": denied_count > 0 && !is_elevated(),
                    "threads": threads,
                }))
            }
            #[cfg(not(windows))]
            {
                let _ = p;
                json_ok(&json!({ "threads": [] }))
            }
        },
    );

    registry.register_sync(
        ToolGroup::SystemJobs,
        "file_locks",
        "Identify processes holding a lock on a file using the native Windows Restart Manager API.",
        read_only_ann(),
        |_ctx, p: FileLocksParams| {
            #[cfg(windows)]
            {
                // SAFETY: Uses Restart Manager API with null-terminated UTF-16 path and always ends session.
                unsafe {
                    let mut session = 0u32;
                    let mut session_key = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
                    let err =
                        RmStartSession(&mut session, Some(0), PWSTR(session_key.as_mut_ptr()));
                    if err != windows::Win32::Foundation::ERROR_SUCCESS {
                        anyhow::bail!("RmStartSession failed with error {:?}", err);
                    }
                    let wide: Vec<u16> = p.path.encode_utf16().chain(std::iter::once(0)).collect();
                    let files = [PCWSTR(wide.as_ptr())];
                    let reg = RmRegisterResources(session, Some(&files), None, None);
                    if reg != windows::Win32::Foundation::ERROR_SUCCESS {
                        let _ = RmEndSession(session);
                        anyhow::bail!("RmRegisterResources failed with error {:?}", reg);
                    }
                    let mut needed = 0u32;
                    let mut proc_count = 0u32;
                    let mut reasons = 0u32;
                    let first =
                        RmGetList(session, &mut needed, &mut proc_count, None, &mut reasons);
                    let mut lockers = Vec::new();
                    if first == ERROR_MORE_DATA && needed > 0 {
                        let mut infos = vec![RM_PROCESS_INFO::default(); needed as usize];
                        proc_count = needed;
                        let second = RmGetList(
                            session,
                            &mut needed,
                            &mut proc_count,
                            Some(infos.as_mut_ptr()),
                            &mut reasons,
                        );
                        if second == windows::Win32::Foundation::ERROR_SUCCESS {
                            for info in infos.iter().take(proc_count as usize) {
                                lockers.push(json!({
                                    "pid": info.Process.dwProcessId,
                                    "app_name": utf16_z_to_string(&info.strAppName),
                                    "service_name": utf16_z_to_string(&info.strServiceShortName),
                                }));
                            }
                        }
                    }
                    let _ = RmEndSession(session);
                    json_ok(&json!({ "path": p.path, "count": lockers.len(), "lockers": lockers }))
                }
            }
            #[cfg(not(windows))]
            {
                let _ = p;
                json_ok(&json!({ "lockers": [] }))
            }
        },
    );

    registry.register_sync(
        ToolGroup::Network,
        "network_info",
        "Inspect network interfaces and TCP connections/listeners with owning PID (pass `port` for port_owner lookup).",
        read_only_ann(),
        |_ctx, p: NetworkInfoParams| {
            let mut out = json!({});
            if p.include_interfaces {
                let networks = Networks::new_with_refreshed_list()
                    .context("Networks::new_with_refreshed_list failed")?;
                let ifaces: Vec<Value> = networks
                    .iter()
                    .map(|(name, data)| {
                        json!({
                            "name": name,
                            "mac": data.mac_address().to_string(),
                            "rx_bytes": data.total_received(),
                            "tx_bytes": data.total_transmitted(),
                        })
                    })
                    .collect();
                out["interfaces"] = json!(ifaces);
            }
            if p.include_connections {
                match list_tcp_owner_table(p.pid, p.port) {
                    Ok(conns) => out["tcp_connections"] = json!(conns),
                    Err(e) => out["tcp_connections"] = json!({ "error": e.to_string() }),
                }
            }
            json_ok(&out)
        },
    );
}
