//! Multi-session CDP browser manager with Job Object ownership, idle reaper,
//! console event capture, and automatic temporary `--user-data-dir` cleanup.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chromiumoxide::cdp::browser_protocol::browser::SetDownloadBehaviorBehavior;
use chromiumoxide::cdp::browser_protocol::browser::SetDownloadBehaviorParams;
use chromiumoxide::cdp::browser_protocol::emulation::{
    SetDeviceMetricsOverrideParams, SetTouchEmulationEnabledParams,
};
use chromiumoxide::cdp::js_protocol::runtime::{EventConsoleApiCalled, EventExceptionThrown};
use chromiumoxide::{Browser, Page};
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use win_sys::JobObjectGuard;

use crate::ax_tree::AxIndex;
use crate::launcher::{LaunchOptions, LaunchedBrowser};

const MAX_CONSOLE_LOGS: usize = 300;

pub struct OpenSessionOptions {
    pub headless: bool,
    pub width: u32,
    pub height: u32,
    pub device_scale_factor: f64,
    pub is_mobile: bool,
    pub has_touch: bool,
    pub idle_timeout_secs: u64,
    pub profile_dir: Option<PathBuf>,
    pub download_dir: PathBuf,
}

pub struct BrowserSession {
    pub id: String,
    pub headless: bool,
    pub browser: Browser,
    pub active_page: Page,
    pub ax_index: AxIndex,
    pub console_logs: Arc<Mutex<VecDeque<Value>>>,
    pub download_dir: PathBuf,
    pub last_used: Instant,
    pub idle_timeout_secs: u64,
    pub launched: LaunchedBrowser,
    handler_task: Option<JoinHandle<()>>,
    console_tasks: Vec<JoinHandle<()>>,
}

impl BrowserSession {
    pub fn touch(&mut self) {
        self.last_used = Instant::now();
    }

    pub async fn attach_console_listeners(
        page: &Page,
        logs: Arc<Mutex<VecDeque<Value>>>,
    ) -> Vec<JoinHandle<()>> {
        let mut tasks = Vec::new();
        if let Ok(mut stream) = page.event_listener::<EventConsoleApiCalled>().await {
            let l = Arc::clone(&logs);
            tasks.push(tokio::spawn(async move {
                while let Some(evt) = stream.next().await {
                    let text: String = evt
                        .args
                        .iter()
                        .map(|a| {
                            a.value
                                .as_ref()
                                .map(|v| match v {
                                    Value::String(s) => s.clone(),
                                    other => other.to_string(),
                                })
                                .or_else(|| a.description.clone())
                                .unwrap_or_default()
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    if let Ok(mut q) = l.lock() {
                        q.push_back(json!({
                            "type": format!("{:?}", evt.r#type),
                            "text": text.chars().take(500).collect::<String>(),
                        }));
                        while q.len() > MAX_CONSOLE_LOGS {
                            q.pop_front();
                        }
                    }
                }
            }));
        }
        if let Ok(mut stream) = page.event_listener::<EventExceptionThrown>().await {
            let l = Arc::clone(&logs);
            tasks.push(tokio::spawn(async move {
                while let Some(evt) = stream.next().await {
                    let msg = evt.exception_details.text.clone();
                    if let Ok(mut q) = l.lock() {
                        q.push_back(json!({
                            "type": "exception",
                            "text": msg.chars().take(500).collect::<String>(),
                        }));
                        while q.len() > MAX_CONSOLE_LOGS {
                            q.pop_front();
                        }
                    }
                }
            }));
        }
        tasks
    }

    pub async fn configure_page(page: &Page, opts: &OpenSessionOptions) {
        let _ = page
            .execute(
                SetDeviceMetricsOverrideParams::builder()
                    .width(opts.width as i64)
                    .height(opts.height as i64)
                    .device_scale_factor(opts.device_scale_factor)
                    .mobile(opts.is_mobile)
                    .build()
                    .expect("metrics params"),
            )
            .await;
        if opts.has_touch {
            let _ = page
                .execute(
                    SetTouchEmulationEnabledParams::builder()
                        .enabled(true)
                        .build()
                        .expect("touch params"),
                )
                .await;
        }
    }

    pub async fn shutdown(&mut self) {
        for t in self.console_tasks.drain(..) {
            t.abort();
        }
        let _ = self.browser.close().await;
        if let Some(h) = self.handler_task.take() {
            h.abort();
        }
        self.launched.shutdown();
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        for t in self.console_tasks.drain(..) {
            t.abort();
        }
        if let Some(h) = self.handler_task.take() {
            h.abort();
        }
        self.launched.shutdown();
    }
}

pub struct BrowserManager {
    job_object: Arc<JobObjectGuard>,
    sessions: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<BrowserSession>>>>>,
}

impl BrowserManager {
    pub fn new(job_object: Arc<JobObjectGuard>) -> Arc<Self> {
        let mgr = Arc::new(Self {
            job_object,
            sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        });
        Self::spawn_idle_reaper(Arc::clone(&mgr));
        mgr
    }

    fn spawn_idle_reaper(mgr: Arc<Self>) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let to_close: Vec<(String, Arc<tokio::sync::Mutex<BrowserSession>>)> = {
                    let map = mgr.sessions.lock().await;
                    let mut list = Vec::new();
                    for (id, sess_arc) in map.iter() {
                        if let Ok(sess) = sess_arc.try_lock()
                            && sess.headless
                            && sess.idle_timeout_secs > 0
                            && sess.last_used.elapsed()
                                >= Duration::from_secs(sess.idle_timeout_secs)
                        {
                            list.push((id.clone(), Arc::clone(sess_arc)));
                        }
                    }
                    list
                };
                for (id, sess_arc) in to_close {
                    tracing::info!("Closing idle headless browser session '{id}'");
                    mgr.sessions.lock().await.remove(&id);
                    sess_arc.lock().await.shutdown().await;
                }
            }
        });
    }

    pub async fn get_session(&self, id: &str) -> Option<Arc<tokio::sync::Mutex<BrowserSession>>> {
        self.sessions.lock().await.get(id).cloned()
    }

    pub async fn get_or_launch(
        &self,
        id: &str,
        opts: OpenSessionOptions,
    ) -> Result<Arc<tokio::sync::Mutex<BrowserSession>>> {
        if let Some(existing) = self.get_session(id).await {
            return Ok(existing);
        }

        let launch_opts = LaunchOptions {
            headless: opts.headless,
            width: opts.width,
            height: opts.height,
            profile_dir: opts.profile_dir.clone(),
            extra_args: Vec::new(),
        };
        let launched = LaunchedBrowser::spawn(&launch_opts, &self.job_object).await?;
        let ws_url = launched.ws_url.clone();

        let (browser, mut handler) = Browser::connect(&ws_url)
            .await
            .with_context(|| format!("chromiumoxide Browser::connect({ws_url}) failed"))?;
        let handler_task = tokio::spawn(async move {
            while let Some(evt) = handler.next().await {
                if evt.is_err() {
                    break;
                }
            }
        });

        let active_page = match browser.pages().await {
            Ok(pages) if !pages.is_empty() => pages[0].clone(),
            _ => browser.new_page("about:blank").await?,
        };

        std::fs::create_dir_all(&opts.download_dir)?;
        let _ = active_page
            .execute(
                SetDownloadBehaviorParams::builder()
                    .behavior(SetDownloadBehaviorBehavior::Allow)
                    .download_path(opts.download_dir.display().to_string())
                    .build()
                    .expect("download behavior params"),
            )
            .await;

        BrowserSession::configure_page(&active_page, &opts).await;
        let console_logs = Arc::new(Mutex::new(VecDeque::new()));
        let console_tasks =
            BrowserSession::attach_console_listeners(&active_page, Arc::clone(&console_logs)).await;

        let sess = Arc::new(tokio::sync::Mutex::new(BrowserSession {
            id: id.to_string(),
            headless: opts.headless,
            browser,
            active_page,
            ax_index: AxIndex::default(),
            console_logs,
            download_dir: opts.download_dir,
            last_used: Instant::now(),
            idle_timeout_secs: opts.idle_timeout_secs,
            launched,
            handler_task: Some(handler_task),
            console_tasks,
        }));

        self.sessions
            .lock()
            .await
            .insert(id.to_string(), Arc::clone(&sess));
        Ok(sess)
    }

    pub async fn close_session(&self, id: &str) -> Option<PathBuf> {
        let sess_arc = self.sessions.lock().await.remove(id)?;
        let mut sess = sess_arc.lock().await;
        let temp_dir = if sess.launched.is_temp_profile {
            Some(sess.launched.user_data_dir.clone())
        } else {
            None
        };
        sess.shutdown().await;
        temp_dir
    }

    pub async fn close_all(&self) -> usize {
        let all: Vec<_> = self.sessions.lock().await.drain().collect();
        let count = all.len();
        for (_id, sess_arc) in all {
            sess_arc.lock().await.shutdown().await;
        }
        count
    }

    pub async fn list_summaries(&self) -> Vec<Value> {
        let items: Vec<_> = self
            .sessions
            .lock()
            .await
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        let mut out = Vec::new();
        for (id, sess_arc) in items {
            let sess = sess_arc.lock().await;
            let url = sess
                .active_page
                .url()
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            let title = sess
                .active_page
                .get_title()
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            out.push(json!({
                "session_id": id,
                "url": url,
                "title": title,
                "headless": sess.headless,
                "pid": sess.launched.pid,
                "idle_secs": sess.last_used.elapsed().as_secs(),
                "ax_refs_count": sess.ax_index.len(),
                "is_temp_profile": sess.launched.is_temp_profile,
                "user_data_dir": sess.launched.user_data_dir.display().to_string(),
            }));
        }
        out
    }
}
