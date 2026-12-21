//! Diagnostics: DXGI GPU/VRAM `resource_snapshot`, pure-Rust PE inspection (`goblin`),
//! minidump creation & parsing (`minidump`), and background `process_monitor`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use chrono::Utc;
use goblin::pe::PE;
use mcp_core::config::ToolGroup;
use mcp_core::registry::{ToolContext, ToolRegistry, destructive_ann, json_ok, read_only_ann};
use minidump::{
    Minidump, MinidumpException, MinidumpModuleList, MinidumpSystemInfo, MinidumpThreadList,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sysinfo::{Pid, System};
use uuid::Uuid;

use crate::win_helpers::admin_note_json;

#[cfg(windows)]
use crate::win_helpers::is_access_denied_win32;
#[cfg(windows)]
use windows::Win32::Foundation::CloseHandle;
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
    IDXGIAdapter3, IDXGIFactory1,
};
#[cfg(windows)]
use windows::Win32::System::Diagnostics::Debug::{
    MiniDumpNormal, MiniDumpWithDataSegs, MiniDumpWriteDump,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};
#[cfg(windows)]
use windows::core::Interface;

#[cfg(windows)]
fn query_dxgi_gpus() -> Vec<Value> {
    let mut gpus = Vec::new();
    // SAFETY: Enumerates DXGI adapters via CreateDXGIFactory1 and queries local video memory.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return gpus;
        };
        let mut idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(idx) {
            idx += 1;
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let end = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let name = String::from_utf16_lossy(&desc.Description[..end]);
            let dedicated_mb = desc.DedicatedVideoMemory / (1024 * 1024);
            let mut usage_mb = None;
            let mut budget_mb = None;
            if let Ok(a3) = adapter.cast::<IDXGIAdapter3>() {
                let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
                if a3
                    .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut info)
                    .is_ok()
                {
                    usage_mb = Some(info.CurrentUsage / (1024 * 1024));
                    budget_mb = Some(info.Budget / (1024 * 1024));
                }
            }
            gpus.push(json!({
                "name": name,
                "dedicated_vram_mb": dedicated_mb,
                "vram_usage_mb": usage_mb,
                "vram_budget_mb": budget_mb,
            }));
        }
    }
    gpus
}

struct MonitorSession {
    pid: u32,
    started_at: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
    samples: Arc<Mutex<Vec<(f32, u64)>>>, // (cpu_percent, mem_bytes)
}

#[derive(Default)]
pub struct MonitorManager {
    sessions: Mutex<HashMap<String, MonitorSession>>,
}

impl MonitorManager {
    pub fn new() -> Self {
        Self::default()
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ResourceSnapshotParams {
    /// Optional sampling interval in ms (default 250, clamped 50..2000).
    pub sample_ms: Option<u64>,
    /// Optional top N processes by memory/CPU (default 10).
    pub top_n: Option<usize>,
    /// Optional root PID to inspect a specific process tree.
    pub root_pid: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InspectPeParams {
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MinidumpCreateParams {
    pub pid: u32,
    #[serde(default)]
    pub with_data_segs: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MinidumpAnalyzeParams {
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProcessMonitorParams {
    /// `start`, `report`, or `stop`.
    pub action: String,
    pub pid: Option<u32>,
    pub monitor_id: Option<String>,
    pub interval_ms: Option<u64>,
}

pub fn register(registry: &mut ToolRegistry, monitors: Arc<MonitorManager>) {
    registry.register_sync(
        ToolGroup::SystemJobs,
        "resource_snapshot",
        "Take an interval CPU%, RAM, DXGI GPU/VRAM, and top-process (or root_pid tree) resource snapshot.",
        read_only_ann(),
        |_ctx, p: ResourceSnapshotParams| {
            let sample = Duration::from_millis(p.sample_ms.unwrap_or(250).clamp(50, 2_000));
            let mut sys = System::new_all().context("System::new_all failed")?;
            sys.refresh_cpu_usage();
            sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            std::thread::sleep(sample);
            sys.refresh_cpu_usage();
            sys.refresh_memory();
            sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);

            let top_n = p.top_n.unwrap_or(10).clamp(1, 100);
            let mut procs: Vec<(u64, Value)> = sys
                .processes()
                .iter()
                .filter(|(pid, pr)| match p.root_pid {
                    Some(root) => pid.as_u32() == root || pr.parent() == Some(Pid::from_u32(root)),
                    None => true,
                })
                .map(|(pid, pr)| {
                    (
                        pr.memory(),
                        json!({
                            "pid": pid.as_u32(),
                            "name": pr.name().to_string_lossy(),
                            "cpu_percent": (pr.cpu_usage() * 10.0).round() / 10.0,
                            "memory_mb": (pr.memory() as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0,
                        }),
                    )
                })
                .collect();
            procs.sort_by_key(|b| std::cmp::Reverse(b.0));
            let top: Vec<Value> = procs.into_iter().take(top_n).map(|(_, v)| v).collect();

            #[cfg(windows)]
            let gpus = query_dxgi_gpus();
            #[cfg(not(windows))]
            let gpus: Vec<Value> = Vec::new();

            json_ok(&json!({
                "global_cpu_percent": (sys.global_cpu_usage() * 10.0).round() / 10.0,
                "total_memory_mb": sys.total_memory() / (1024 * 1024),
                "used_memory_mb": sys.used_memory() / (1024 * 1024),
                "available_memory_mb": sys.available_memory() / (1024 * 1024),
                "gpus": gpus,
                "processes": top,
            }))
        },
    );

    registry.register_sync(
        ToolGroup::SystemJobs,
        "inspect_pe",
        "Parse a Windows PE binary (.exe/.dll) with pure-Rust goblin: architecture, sections, imports, and runtime markers.",
        read_only_ann(),
        |_ctx, p: InspectPeParams| {
            let bytes = fs::read(&p.path)
                .with_context(|| format!("failed to read PE file {}", p.path))?;
            let pe = PE::parse(&bytes).context("file is not a valid PE binary")?;
            let arch = if pe.is_64 { "x64 (PE32+)" } else { "x86 (PE32)" };
            let sections: Vec<Value> = pe
                .sections
                .iter()
                .map(|s| {
                    json!({
                        "name": s.name().unwrap_or("?"),
                        "virtual_size": s.virtual_size,
                        "raw_size": s.size_of_raw_data,
                    })
                })
                .collect();
            let mut imports: Vec<String> = pe
                .imports
                .iter()
                .map(|i| i.dll.to_string())
                .collect();
            imports.sort();
            imports.dedup();

            let mut markers = Vec::new();
            let raw_lower = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
            if imports.iter().any(|d| d.eq_ignore_ascii_case("mscoree.dll")) {
                markers.push(".NET");
            }
            if raw_lower(b"PyInstaller") || raw_lower(b"PYZ-00.pyz") {
                markers.push("PyInstaller");
            }
            if raw_lower(b"flutter_windows.dll") {
                markers.push("Flutter/Flet");
            }
            if raw_lower(b"rust_panic") || raw_lower(b"core::panicking") {
                markers.push("Rust");
            }
            if raw_lower(b"Go buildinf:") {
                markers.push("Go");
            }

            json_ok(&json!({
                "path": p.path,
                "size_bytes": bytes.len(),
                "architecture": arch,
                "is_lib": pe.is_lib,
                "entry_point": format!("0x{:x}", pe.entry),
                "sections": sections,
                "imported_dlls": imports.into_iter().take(128).collect::<Vec<_>>(),
                "markers": markers,
            }))
        },
    );

    registry.register_sync(
        ToolGroup::SystemJobs,
        "minidump_create",
        "Create a process minidump under %LOCALAPPDATA%\\UniversalOSMCP\\dumps (reports requires_admin on ERROR_ACCESS_DENIED).",
        destructive_ann(),
        |ctx: ToolContext, p: MinidumpCreateParams| {
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                let dumps_dir = ctx.paths.root.join("dumps");
                fs::create_dir_all(&dumps_dir)?;
                let ts = Utc::now().format("%Y%m%d_%H%M%S");
                let dump_path = dumps_dir.join(format!("pid_{}_{}.dmp", p.pid, ts));
                let file = File::create(&dump_path)?;
                let dump_type = if p.with_data_segs {
                    MiniDumpWithDataSegs
                } else {
                    MiniDumpNormal
                };
                // SAFETY: Opens target process, writes minidump to owned File handle, and closes process handle.
                unsafe {
                    let proc_handle = match OpenProcess(
                        PROCESS_QUERY_INFORMATION | PROCESS_VM_READ,
                        false,
                        p.pid,
                    ) {
                        Ok(h) => h,
                        Err(e) => {
                            let _ = fs::remove_file(&dump_path);
                            if is_access_denied_win32(&e) {
                                return json_ok(&admin_note_json(format!(
                                    "Cannot open PID {} for minidump: {e}",
                                    p.pid
                                )));
                            }
                            return Err(e.into());
                        }
                    };
                    let res = MiniDumpWriteDump(
                        proc_handle,
                        p.pid,
                        windows::Win32::Foundation::HANDLE(file.as_raw_handle()),
                        dump_type,
                        None,
                        None,
                        None,
                    );
                    let _ = CloseHandle(proc_handle);
                    if let Err(e) = res {
                        let _ = fs::remove_file(&dump_path);
                        if is_access_denied_win32(&e) {
                            return json_ok(&admin_note_json(format!(
                                "MiniDumpWriteDump denied for PID {}: {e}",
                                p.pid
                            )));
                        }
                        return Err(e.into());
                    }
                }
                let size = fs::metadata(&dump_path).map(|m| m.len()).unwrap_or(0);
                json_ok(&json!({
                    "path": dump_path.display().to_string(),
                    "pid": p.pid,
                    "size_bytes": size,
                }))
            }
            #[cfg(not(windows))]
            {
                let _ = (ctx, p);
                bail!("minidump_create is Windows-only")
            }
        },
    );

    registry.register_sync(
        ToolGroup::SystemJobs,
        "minidump_analyze",
        "Analyze a Windows .dmp minidump file using pure-Rust minidump parser.",
        read_only_ann(),
        |_ctx, p: MinidumpAnalyzeParams| {
            let dump = Minidump::read_path(&p.path)
                .with_context(|| format!("failed to parse minidump {}", p.path))?;
            let sys_info_stream = dump.get_stream::<MinidumpSystemInfo>().ok();
            let sys_info = sys_info_stream.as_ref().map(|si| {
                json!({
                    "os": format!("{:?}", si.os),
                    "cpu": format!("{:?}", si.cpu),
                    "cpu_count": si.raw.number_of_processors,
                })
            });
            let exception = dump.get_stream::<MinidumpException>().ok().map(|ex| {
                let addr = sys_info_stream
                    .as_ref()
                    .map(|si| format!("0x{:x}", ex.get_crash_address(si.os, si.cpu)));
                json!({
                    "thread_id": ex.thread_id,
                    "crash_address": addr,
                })
            });
            let thread_count = dump
                .get_stream::<MinidumpThreadList>()
                .ok()
                .map(|tl| tl.threads.len())
                .unwrap_or(0);
            let modules: Vec<String> = dump
                .get_stream::<MinidumpModuleList>()
                .ok()
                .map(|ml| ml.iter().take(64).map(|m| m.name.to_string()).collect())
                .unwrap_or_default();

            json_ok(&json!({
                "path": p.path,
                "system_info": sys_info,
                "exception": exception,
                "thread_count": thread_count,
                "modules_sample": modules,
            }))
        },
    );

    let mon = Arc::clone(&monitors);
    registry.register_sync(
        ToolGroup::SystemJobs,
        "process_monitor",
        "Background CPU%/RAM sampler for a PID (`action`: `start`, `report`, or `stop`).",
        read_only_ann(),
        move |_ctx, p: ProcessMonitorParams| match p.action.as_str() {
            "start" => {
                let pid = p.pid.context("process_monitor(start) requires 'pid'")?;
                let id = format!("mon_{}", &Uuid::new_v4().simple().to_string()[..10]);
                let interval =
                    Duration::from_millis(p.interval_ms.unwrap_or(500).clamp(100, 10_000));
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let samples = Arc::new(Mutex::new(Vec::new()));
                let stop_bg = Arc::clone(&stop);
                let samples_bg = Arc::clone(&samples);

                std::thread::spawn(move || {
                    let Ok(mut sys) = System::new() else {
                        return;
                    };
                    let target = Pid::from_u32(pid);
                    let started = Instant::now();
                    while !stop_bg.load(std::sync::atomic::Ordering::Relaxed)
                        && started.elapsed() < Duration::from_secs(3600)
                    {
                        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[target]), true);
                        if let Some(pr) = sys.process(target)
                            && let Ok(mut q) = samples_bg.lock()
                        {
                            q.push((pr.cpu_usage(), pr.memory()));
                            if q.len() > 2000 {
                                q.remove(0);
                            }
                        }
                        std::thread::sleep(interval);
                    }
                });

                mon.sessions
                    .lock()
                    .map_err(|_| anyhow::anyhow!("monitor lock poisoned"))?
                    .insert(
                        id.clone(),
                        MonitorSession {
                            pid,
                            started_at: Utc::now().to_rfc3339(),
                            stop,
                            samples,
                        },
                    );
                json_ok(&json!({ "monitor_id": id, "pid": pid, "status": "running" }))
            }
            "report" | "stop" => {
                let id = p
                    .monitor_id
                    .as_deref()
                    .context("process_monitor(report/stop) requires 'monitor_id'")?;
                let mut map = mon
                    .sessions
                    .lock()
                    .map_err(|_| anyhow::anyhow!("monitor lock poisoned"))?;
                let sess = if p.action == "stop" {
                    let s = map
                        .remove(id)
                        .with_context(|| format!("Unknown monitor_id: {id}"))?;
                    s.stop.store(true, std::sync::atomic::Ordering::Relaxed);
                    s
                } else {
                    let s = map
                        .get(id)
                        .with_context(|| format!("Unknown monitor_id: {id}"))?;
                    MonitorSession {
                        pid: s.pid,
                        started_at: s.started_at.clone(),
                        stop: Arc::clone(&s.stop),
                        samples: Arc::clone(&s.samples),
                    }
                };
                let vals = sess.samples.lock().map(|g| g.clone()).unwrap_or_default();
                let count = vals.len();
                let (cpu_avg, cpu_max, mem_max_mb) = if count > 0 {
                    let sum_c: f32 = vals.iter().map(|(c, _)| *c).sum();
                    let max_c: f32 = vals.iter().map(|(c, _)| *c).fold(0.0, f32::max);
                    let max_m = vals.iter().map(|(_, m)| *m).max().unwrap_or(0);
                    (
                        (sum_c / count as f32 * 10.0).round() / 10.0,
                        (max_c * 10.0).round() / 10.0,
                        (max_m as f64 / (1024.0 * 1024.0) * 10.0).round() / 10.0,
                    )
                } else {
                    (0.0, 0.0, 0.0)
                };
                json_ok(&json!({
                    "monitor_id": id,
                    "pid": sess.pid,
                    "started_at": sess.started_at,
                    "stopped": p.action == "stop",
                    "sample_count": count,
                    "cpu_avg_percent": cpu_avg,
                    "cpu_max_percent": cpu_max,
                    "memory_max_mb": mem_max_mb,
                }))
            }
            other => bail!("Unsupported action '{other}'. Use 'start', 'report', or 'stop'."),
        },
    );
}
