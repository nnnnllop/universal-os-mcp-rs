//! RAII wrapper around a Windows Job Object with `KILL_ON_JOB_CLOSE`.
//!
//! Used by `run_command`, ConPTY terminals, and reusable by `browser-cdp` so no
//! orphaned child processes survive server exit.

use anyhow::{Context, Result};

#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE};
#[cfg(windows)]
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

/// Owns a Windows Job Object configured to kill all assigned processes when closed.
pub struct JobObjectGuard {
    #[cfg(windows)]
    handle: isize,
}

impl JobObjectGuard {
    /// Create a new unnamed Job Object with `KILL_ON_JOB_CLOSE | BREAKAWAY_OK`.
    pub fn new() -> Result<Self> {
        #[cfg(windows)]
        {
            // SAFETY: Creating an unnamed job object and configuring its extended limits
            // operates strictly on the freshly returned owned HANDLE.
            unsafe {
                let job = CreateJobObjectW(None, None).context("CreateJobObjectW failed")?;
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags =
                    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
                let res = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast::<c_void>(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if let Err(err) = res {
                    let _ = CloseHandle(job);
                    return Err(err).context("SetInformationJobObject failed");
                }
                Ok(Self {
                    handle: job.0 as isize,
                })
            }
        }
        #[cfg(not(windows))]
        {
            Ok(Self {})
        }
    }

    #[cfg(windows)]
    fn raw_handle(&self) -> HANDLE {
        HANDLE(self.handle as *mut c_void)
    }

    /// Assign an existing process handle to this Job Object.
    #[cfg(windows)]
    pub fn assign_raw_handle(&self, process_handle: HANDLE) -> Result<()> {
        // SAFETY: Caller passes a valid process handle with quota+terminate rights.
        unsafe {
            AssignProcessToJobObject(self.raw_handle(), process_handle)
                .context("AssignProcessToJobObject failed")?;
        }
        Ok(())
    }

    /// Open a process by PID and assign it to this Job Object.
    pub fn assign_pid(&self, pid: u32) -> Result<()> {
        #[cfg(windows)]
        {
            // SAFETY: Opens the target PID with minimal rights for job assignment and closes it immediately.
            unsafe {
                let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid)
                    .with_context(|| format!("OpenProcess({pid}) for Job Object failed"))?;
                let res = AssignProcessToJobObject(self.raw_handle(), proc_handle);
                let _ = CloseHandle(proc_handle);
                res.with_context(|| format!("AssignProcessToJobObject({pid}) failed"))?;
            }
        }
        #[cfg(not(windows))]
        {
            let _ = pid;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for JobObjectGuard {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: `self.handle` is uniquely owned by this guard and closed once in Drop.
            unsafe {
                let _ = CloseHandle(self.raw_handle());
            }
            self.handle = 0;
        }
    }
}

// SAFETY: Windows Job Object handles are kernel-synchronized and safe to share across threads.
unsafe impl Send for JobObjectGuard {}
unsafe impl Sync for JobObjectGuard {}
