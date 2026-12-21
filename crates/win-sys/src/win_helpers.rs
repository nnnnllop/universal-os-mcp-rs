//! Shared Win32 helpers: elevation check, PID-recycling protection via `GetProcessTimes`,
//! graceful `ERROR_ACCESS_DENIED` classification, and process tree termination.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::process::Command;

#[cfg(windows)]
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, FILETIME, HANDLE, STILL_ACTIVE,
};
#[cfg(windows)]
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
#[cfg(windows)]
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinAccessError {
    AccessDenied,
    NotFound,
    Other(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessLiveness {
    Alive { creation_time: i64 },
    Exited,
    PidRecycled { actual_creation_time: i64 },
    AccessDenied,
}

#[cfg(windows)]
pub fn is_access_denied_win32(err: &windows::core::Error) -> bool {
    let code = err.code().0 as u32;
    // ERROR_ACCESS_DENIED (0x5) or HRESULT_FROM_WIN32(ERROR_ACCESS_DENIED) (0x80070005)
    code == ERROR_ACCESS_DENIED.0 || code == 0x8007_0005
}

pub fn is_elevated() -> bool {
    #[cfg(windows)]
    {
        // SAFETY: Queries current process token elevation using properly sized buffer and closes token handle.
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION::default();
            let mut ret_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some((&raw mut elevation).cast()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elevation.TokenIsElevated != 0
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Return process creation time in Windows FILETIME 100ns ticks using `GetProcessTimes`.
pub fn get_process_creation_time(pid: u32) -> std::result::Result<i64, WinAccessError> {
    #[cfg(windows)]
    {
        // SAFETY: Opens process with limited query rights, calls GetProcessTimes, closes handle.
        unsafe {
            let handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(h) => h,
                Err(e) => {
                    return if is_access_denied_win32(&e) {
                        Err(WinAccessError::AccessDenied)
                    } else {
                        Err(WinAccessError::NotFound)
                    };
                }
            };
            let mut exit_code = 0u32;
            let alive = GetExitCodeProcess(handle, &mut exit_code).is_ok()
                && exit_code == STILL_ACTIVE.0 as u32;
            if !alive {
                let _ = CloseHandle(handle);
                return Err(WinAccessError::NotFound);
            }
            let mut create = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            let res = GetProcessTimes(handle, &mut create, &mut exit, &mut kernel, &mut user);
            let _ = CloseHandle(handle);
            match res {
                Ok(()) => {
                    let ticks = ((u64::from(create.dwHighDateTime) << 32)
                        | u64::from(create.dwLowDateTime)) as i64;
                    Ok(ticks)
                }
                Err(e) => {
                    if is_access_denied_win32(&e) {
                        Err(WinAccessError::AccessDenied)
                    } else {
                        Err(WinAccessError::Other(e.code().0))
                    }
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        Err(WinAccessError::NotFound)
    }
}

/// Verify that `pid` is still alive AND (if `expected_creation_time` is provided)
/// has not been recycled by the OS to a different process.
pub fn is_same_process_alive(pid: u32, expected_creation_time: Option<i64>) -> ProcessLiveness {
    match get_process_creation_time(pid) {
        Ok(actual) => {
            if let Some(expected) = expected_creation_time
                && actual != expected
            {
                return ProcessLiveness::PidRecycled {
                    actual_creation_time: actual,
                };
            }
            ProcessLiveness::Alive {
                creation_time: actual,
            }
        }
        Err(WinAccessError::AccessDenied) => ProcessLiveness::AccessDenied,
        Err(WinAccessError::NotFound | WinAccessError::Other(_)) => ProcessLiveness::Exited,
    }
}

/// Terminate a process (and optionally its child tree) with a clear admin hint on access denied.
pub async fn kill_process_tree(pid: u32, tree: bool) -> Result<String> {
    let mut cmd = Command::new("taskkill");
    cmd.arg("/F");
    if tree {
        cmd.arg("/T");
    }
    cmd.args(["/PID", &pid.to_string()]);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let out = tokio::time::timeout(Duration::from_secs(15), cmd.output())
        .await
        .context("taskkill timed out after 15s")?
        .context("failed to run taskkill")?;

    let (stdout, _) = crate::ring_buffer::decode_console_bytes(&out.stdout);
    let (stderr, _) = crate::ring_buffer::decode_console_bytes(&out.stderr);
    let combined = format!("{stdout}\n{stderr}").trim().to_string();

    if !out.status.success() {
        let lower = combined.to_lowercase();
        if lower.contains("access is denied") || lower.contains("отказано в доступе")
        {
            bail!(
                "ERROR_ACCESS_DENIED (requires Administrator privileges): could not terminate PID {pid}. {combined}"
            );
        }
        bail!("taskkill failed for PID {pid}: {combined}");
    }
    Ok(if combined.is_empty() {
        format!("Terminated PID {pid} (tree={tree})")
    } else {
        combined
    })
}

pub fn admin_note_json(reason: impl Into<String>) -> serde_json::Value {
    serde_json::json!({
        "access_denied": true,
        "requires_admin": true,
        "reason": reason.into(),
    })
}
