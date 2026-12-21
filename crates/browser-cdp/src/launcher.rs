//! Locale-safe Edge/Chrome launcher bound to `win_sys::JobObjectGuard` (`KILL_ON_JOB_CLOSE`).
//!
//! Launches `msedge.exe` (preinstalled on Windows 10/11) or `chrome.exe` with explicit
//! `--lang=en-US`, `--remote-debugging-port=<free_port>`, and isolated `--user-data-dir`,
//! then connects via `http://127.0.0.1:<port>/json/version`. Temporary `--user-data-dir`
//! folders are cleaned up automatically on `shutdown()` and `Drop`.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use uuid::Uuid;
use win_sys::JobObjectGuard;

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub headless: bool,
    pub width: u32,
    pub height: u32,
    pub profile_dir: Option<PathBuf>,
    pub extra_args: Vec<String>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            headless: true,
            width: 1280,
            height: 800,
            profile_dir: None,
            extra_args: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct JsonVersionResponse {
    #[serde(rename = "webSocketDebuggerUrl")]
    ws_url: String,
}

/// Find an installed system Chromium-based browser (`msedge.exe` preferred, then `chrome.exe`).
pub fn find_browser_executable() -> Option<PathBuf> {
    if let Ok(env_exe) = std::env::var("MCP_BROWSER_EXE") {
        let p = PathBuf::from(env_exe.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let mut candidates = vec![
        PathBuf::from(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"),
        PathBuf::from(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe"),
    ];
    if let Some(local_app) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(local_app);
        candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
        candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

fn reserve_free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").context("failed to reserve free CDP port")?;
    Ok(listener.local_addr()?.port())
}

/// Remove a temporary browser profile directory with short retries for Windows cache locks.
pub fn cleanup_dir_with_retry(dir: &Path) {
    if !dir.exists() {
        return;
    }
    for attempt in 0..10 {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => {
                tracing::debug!("Cleaned temporary browser profile: {}", dir.display());
                return;
            }
            Err(err) => {
                if attempt == 9 {
                    tracing::warn!(
                        "Could not fully remove temp browser profile {} after retries: {err}",
                        dir.display()
                    );
                    return;
                }
                std::thread::sleep(Duration::from_millis(120 + attempt * 60));
            }
        }
    }
}

/// Owns a launched Edge/Chrome browser process and its optional temporary `--user-data-dir`.
pub struct LaunchedBrowser {
    child: Option<Child>,
    pub pid: u32,
    pub port: u16,
    pub exe_path: PathBuf,
    pub ws_url: String,
    pub user_data_dir: PathBuf,
    pub is_temp_profile: bool,
    cleaned: bool,
}

impl LaunchedBrowser {
    pub async fn spawn(opts: &LaunchOptions, job_object: &JobObjectGuard) -> Result<Self> {
        let exe_path = find_browser_executable()
            .context("No system Edge or Chrome executable found. Set MCP_BROWSER_EXE or install Microsoft Edge/Chrome.")?;
        let port = reserve_free_port()?;

        let (user_data_dir, is_temp_profile) = if let Some(ref custom) = opts.profile_dir {
            std::fs::create_dir_all(custom)?;
            (custom.clone(), false)
        } else {
            let temp =
                std::env::temp_dir().join(format!("uos_mcp_browser_{}", Uuid::new_v4().simple()));
            std::fs::create_dir_all(&temp)?;
            (temp, true)
        };

        let mut cmd = Command::new(&exe_path);
        cmd.arg(format!("--remote-debugging-port={port}"))
            .arg("--remote-debugging-address=127.0.0.1")
            .arg("--lang=en-US")
            .arg(format!("--user-data-dir={}", user_data_dir.display()))
            .arg(format!("--window-size={},{}", opts.width, opts.height))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-timer-throttling")
            .arg("--disable-backgrounding-occluded-windows")
            .arg("--disable-renderer-backgrounding")
            .arg("--disable-features=TranslateUI,msEdgeSidebarV2")
            .arg("--disable-sync")
            .arg("--metrics-recording-only")
            .arg("--mute-audio")
            .arg("about:blank");
        if opts.headless {
            cmd.arg("--headless=new");
        }
        for arg in &opts.extra_args {
            cmd.arg(arg);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                if is_temp_profile {
                    cleanup_dir_with_retry(&user_data_dir);
                }
                return Err(err)
                    .with_context(|| format!("failed to spawn browser {}", exe_path.display()));
            }
        };
        let pid = child.id();

        if let Err(err) = job_object.assign_pid(pid) {
            tracing::warn!("Could not assign browser PID {pid} to Job Object: {err}");
        }

        let version_url = format!("http://127.0.0.1:{port}/json/version");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .no_proxy()
            .build()?;
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut ws_url = None;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                if is_temp_profile {
                    cleanup_dir_with_retry(&user_data_dir);
                }
                bail!("Browser exited early with status {status} before opening CDP port {port}");
            }
            if let Ok(resp) = client.get(&version_url).send().await
                && resp.status().is_success()
                && let Ok(parsed) = resp.json::<JsonVersionResponse>().await
            {
                ws_url = Some(parsed.ws_url);
                break;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }

        let Some(ws_url) = ws_url else {
            let _ = child.kill();
            let _ = child.wait();
            if is_temp_profile {
                cleanup_dir_with_retry(&user_data_dir);
            }
            bail!("Timed out waiting for CDP endpoint {version_url}");
        };

        Ok(Self {
            child: Some(child),
            pid,
            port,
            exe_path,
            ws_url,
            user_data_dir,
            is_temp_profile,
            cleaned: false,
        })
    }

    /// Kill the browser process tree and remove its temporary `--user-data-dir` if applicable.
    pub fn shutdown(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        if let Some(mut child) = self.child.take() {
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill")
                    .args(["/F", "/T", "/PID", &self.pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        if self.is_temp_profile {
            cleanup_dir_with_retry(&self.user_data_dir);
        }
    }
}

impl Drop for LaunchedBrowser {
    fn drop(&mut self) {
        self.shutdown();
    }
}
