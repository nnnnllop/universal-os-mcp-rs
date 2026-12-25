(function () {
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;

  const TOOL_GROUPS = [
    "core_files",
    "git_archive",
    "network",
    "watchers",
    "system_jobs",
    "win_admin",
    "win_ui",
    "browser"
  ];

  const TOOL_PRESETS = {
    minimal: ["core_files"],
    dev: ["core_files", "git_archive", "network", "watchers", "system_jobs"],
    browser: ["core_files", "browser", "win_ui"],
    all: TOOL_GROUPS
  };

  const AUTH_STYLE_LABELS = {
    bearer: "Bearer",
    api_key: "X-API-Key",
    basic: "Basic",
    query: "?api_key="
  };

  const PLAY_SVG = '<svg width="15" height="15" viewBox="0 0 24 24" fill="currentColor"><polygon points="6 4 20 12 6 20 6 4"/></svg>';
  const STOP_SVG = '<svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor"><rect x="5" y="5" width="14" height="14" rx="2.5"/></svg>';

  let state = null;
  let selectedMode = "quick";
  let activeSnippet = "cursor_json";
  let tokenVisible = false;
  let rawLogEntries = [];
  let rawSetupEntries = [];
  let rawAuditRows = [];
  let showRawLogs = false;
  let logSearchQuery = "";
  let logsPaused = false;
  let pausedMissed = 0;
  let auditSearchQuery = "";
  let auditGroupFilter = "";
  let auditErrorsOnly = false;
  let auditSort = { key: "ts", dir: "desc" };
  let expandedAuditKeys = new Set();
  let wizardRunning = false;
  let wizardActiveStep = 0;
  let wizardStepError = 0;
  let latestUpdateInfo = null;
  let latestReleaseUrl = "";
  let currentTheme = "dark";
  let settingsDirty = false;
  let authOptsHydrated = false;
  let activeTab = "dashboard";
  let busy = false;
  let lastSnapSig = "";
  let keysSig = "";
  let formSig = "";
  let uptimeBaseMs = 0;
  let uptimeTimer = null;
  let pollTimer = null;
  let refreshTimer = null;
  const MAX_LOG_ROWS = 500;
  const RESTART_KEYS = ["port", "mode", "cf_protocol", "cf_region", "hostname", "tunnel_name"];

  const byId = (id) => document.getElementById(id);

  // Stacked toasts: errors stay longer, can be copied, hover pauses auto-hide.
  function showToast(msg, isError, action) {
    const stack = byId("toast-stack");
    if (!stack) return;
    const text = String(msg);
    const el = document.createElement("div");
    el.className = "toast " + (isError ? "toast-error" : "toast-ok");
    el.setAttribute("role", isError ? "alert" : "status");
    const span = document.createElement("span");
    span.className = "toast-text";
    span.textContent = text;
    el.appendChild(span);
    const remove = () => { clearTimeout(el._timer); el.remove(); };
    const addBtn = (label, cls, fn) => {
      const b = document.createElement("button");
      b.type = "button";
      b.className = "toast-btn " + cls;
      b.textContent = label;
      b.addEventListener("click", fn);
      el.appendChild(b);
      return b;
    };
    if (action && action.label && typeof action.fn === "function") {
      addBtn(action.label, "toast-action", () => { remove(); action.fn(); });
    }
    if (isError) addBtn(window.t("btn_copy"), "", () => copyText(text));
    addBtn("×", "toast-close", remove).setAttribute("aria-label", window.t("btn_close"));
    stack.appendChild(el);
    while (stack.childElementCount > 4) stack.firstElementChild.remove();
    const ttl = isError || action ? 9000 : 2800;
    el._timer = setTimeout(remove, ttl);
    el.addEventListener("mouseenter", () => clearTimeout(el._timer));
    el.addEventListener("mouseleave", () => { el._timer = setTimeout(remove, 2500); });
  }

  function flashCopiedButton(btn) {
    if (!btn) return;
    if (!btn._copyTimer) {
      btn.dataset.origLabel = btn.textContent;
      btn.style.minWidth = btn.offsetWidth + "px"; // no width jump
    }
    btn.classList.add("btn-copied");
    btn.textContent = "✓";
    clearTimeout(btn._copyTimer);
    btn._copyTimer = setTimeout(() => {
      btn.classList.remove("btn-copied");
      btn.textContent = btn.dataset.origLabel || "";
      btn.style.minWidth = "";
      btn._copyTimer = null;
    }, 1300);
  }

  function setPressed(el, on) {
    if (!el) return;
    el.classList.toggle("active", Boolean(on));
    el.setAttribute("aria-pressed", String(Boolean(on)));
  }

  // Native <dialog> instead of window.confirm(): themed, keyboard friendly, Esc = cancel.
  function confirmDialog(message, opts) {
    opts = opts || {};
    const dlg = byId("confirm-dialog");
    if (!dlg || typeof dlg.showModal !== "function") return Promise.resolve(window.confirm(message));
    byId("confirm-title").textContent = opts.title || window.t("dlg_confirm_title");
    byId("confirm-text").textContent = message;
    const ok = byId("confirm-ok");
    const cancel = byId("confirm-cancel");
    ok.textContent = opts.okLabel || window.t("dlg_ok");
    ok.className = "btn " + (opts.danger ? "btn-danger" : "btn-primary");
    cancel.textContent = window.t("dlg_cancel");
    return new Promise((resolve) => {
      const onClose = () => {
        dlg.removeEventListener("close", onClose);
        resolve(dlg.returnValue === "ok");
      };
      dlg.addEventListener("close", onClose);
      dlg.returnValue = "";
      dlg.showModal();
      (opts.danger ? cancel : ok).focus();
    });
  }

  async function copyText(text, customToast, sourceBtn) {
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      showToast(customToast || window.t("toast_copied"));
      flashCopiedButton(sourceBtn);
      return;
    } catch (_) {}
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.style.position = "fixed";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.focus();
    ta.select();
    try {
      document.execCommand("copy");
      showToast(customToast || window.t("toast_copied"));
      flashCopiedButton(sourceBtn);
    } finally {
      document.body.removeChild(ta);
    }
  }

  function applyTheme(theme) {
    currentTheme = theme === "light" ? "light" : "dark";
    document.documentElement.dataset.theme = currentTheme;
    const sun = byId("icon-sun");
    const moon = byId("icon-moon");
    if (sun && moon) {
      sun.classList.toggle("hidden", currentTheme === "light");
      moon.classList.toggle("hidden", currentTheme !== "light");
    }
  }

  function switchTab(tab) {
    if (!byId("tab-" + tab)) return;
    activeTab = tab;
    document.querySelectorAll(".nav-btn").forEach((b) => {
      const on = b.dataset.tab === tab;
      b.classList.toggle("active", on);
      if (on) b.setAttribute("aria-current", "page");
      else b.removeAttribute("aria-current");
    });
    document.querySelectorAll(".tab-panel").forEach((p) => p.classList.toggle("active", p.id === "tab-" + tab));
    const main = document.querySelector(".main-content");
    if (main) main.scrollTop = 0;
    if (tab === "logs") {
      refreshLogs();
      refreshAudit();
    } else if (tab === "setup") {
      scheduleLogRender(logViews.setup);
      refreshStatus();
    } else if (tab === "auth") {
      refreshStatus();
    } else if (tab === "dashboard") {
      tickUptime();
    }
  }

  function setSettingsDirty(dirty) {
    settingsDirty = Boolean(dirty);
    const saveBtn = byId("btn-save-settings");
    if (saveBtn) {
      saveBtn.classList.toggle("btn-dirty", settingsDirty);
      saveBtn.textContent = window.t(settingsDirty ? "btn_save_dirty" : "btn_save");
    }
    const bar = byId("save-bar");
    if (bar) {
      bar.classList.toggle("hidden", !settingsDirty);
      byId("save-bar-text").textContent = window.t(state && state.http_running ? "savebar_restart" : "savebar_text");
    }
  }

  function maskSecret(tok) {
    if (!tok) return "";
    if (tok.length <= 12) return "••••••••••••";
    return tok.slice(0, 8) + "••••••••••••" + tok.slice(-4);
  }

  function buildSnippetText(snap, key, masked) {
    if (!snap || !snap.snippets) return "";
    const tok = snap.auth_token || "";
    const style = (snap.config && snap.config.auth_style) || "bearer";
    if (key === "plain_text") {
      const lines = [
        `${window.t("snip_plain_mcp")}: ${masked && style === "query" && tok ? (snap.snippets.mcp_url || "").split(tok).join("••••••••") : (snap.snippets.mcp_url || "")}`,
        `${window.t("snip_plain_sse")}: ${masked && style === "query" && tok ? (snap.snippets.sse_url || "").split(tok).join("••••••••") : (snap.snippets.sse_url || "")}`,
        `${window.t("snip_plain_auth")}: ${snap.auth_enabled ? (AUTH_STYLE_LABELS[style] || "Bearer") : window.t("snip_plain_auth_open")}`
      ];
      if (snap.auth_enabled && tok) {
        lines.push(`${window.t("snip_plain_token")}: ${masked ? maskSecret(tok) : tok}`);
      }
      return lines.join("\n");
    }
    let raw = snap.snippets[key] || "";
    if (masked && snap.auth_enabled && tok) {
      raw = raw.split(tok).join("••••••••••••••••");
      // Also mask base64 Basic header when hidden.
      try {
        const b64 = btoa(`mcp:${tok}`);
        raw = raw.split(b64).join("••••••••••••••••");
      } catch (_) {}
    }
    return raw;
  }

  function refreshSnippetPreview() {
    if (!state) return;
    byId("snippet-preview").textContent = buildSnippetText(state, activeSnippet, !tokenVisible);
    const meta = byId("snippet-frame-meta");
    if (meta) {
      const chip = document.querySelector(`.snippet-tabs .chip[data-snippet="${activeSnippet}"]`);
      const style = (state.config && state.config.auth_style) || "bearer";
      const authLbl = state.auth_enabled ? (AUTH_STYLE_LABELS[style] || "Bearer") : window.t("auth_open");
      meta.textContent = `${chip ? chip.textContent : activeSnippet} · ${authLbl}`;
    }
  }

  function formatBytes(bytes) {
    const isRu = window.CURRENT_LANG === "ru";
    if (!bytes || bytes <= 0) return isRu ? "0 КБ" : "0 KB";
    if (bytes < 1024 * 1024) return Math.round(bytes / 1024) + (isRu ? " КБ" : " KB");
    return (bytes / (1024 * 1024)).toFixed(2) + (isRu ? " МБ" : " MB");
  }

  function formatUptime(secs) {
    const s = Math.max(0, Math.floor(Number(secs) || 0));
    const h = Math.floor(s / 3600);
    const m = Math.floor((s % 3600) / 60);
    const rem = s % 60;
    const uh = window.t("unit_h");
    const um = window.t("unit_m");
    const us = window.t("unit_s");
    if (h > 0) return `${h}${uh} ${m}${um}`;
    if (m > 0) return `${m}${um} ${rem}${us}`;
    return `${rem}${us}`;
  }

  function humanizeSource(source) {
    if (window.CURRENT_LANG !== "ru") return source;
    const map = {
      server: "Сервер",
      supervisor: "Туннель",
      tunnel: "Туннель",
      cloudflared: "Cloudflare",
      setup: "Настройка",
      security: "Ключи",
      app: "Приложение",
      tray: "Трей"
    };
    return map[(source || "").toLowerCase()] || source;
  }

  function isBenignCloudflaredLine(lower) {
    return (
      lower.includes("cannot determine default origin") ||
      lower.includes("failed to initialize dns local resolver") ||
      lower.includes("failed to refresh dns local resolver")
    );
  }

  function humanizeLogEntry(entry) {
    const isRu = window.CURRENT_LANG === "ru";
    const src = (entry.source || "").toLowerCase();
    const raw = String(entry.line || "").trim();
    const lower = raw.toLowerCase();
    const sourceLabel = humanizeSource(entry.source || "app");

    if (!raw) return { visible: false, sourceLabel, text: "", level: "info" };

    if (src === "cloudflared") {
      const isInfoLine = lower.includes(" inf ");
      const urlMatch = raw.match(/https:\/\/[a-z0-9-]+\.trycloudflare\.com/i);
      if (urlMatch) {
        return {
          visible: true,
          sourceLabel,
          level: "ok",
          text: isRu
            ? `Публичная ссылка готова: ${urlMatch[0]}`
            : `Public tunnel URL ready: ${urlMatch[0]}`
        };
      }
      if (lower.includes("registered tunnel connection")) {
        return {
          visible: true,
          sourceLabel,
          level: "ok",
          text: isRu
            ? "Соединение с Cloudflare установлено — туннель работает."
            : "Cloudflare tunnel connection registered and active."
        };
      }
      if (isBenignCloudflaredLine(lower)) {
        return { visible: false, sourceLabel, level: "info", text: raw };
      }
      if (
        isInfoLine &&
        (lower.includes("precheck") ||
          lower.includes("udp connectivity") ||
          lower.includes("quic connection failed") ||
          lower.includes("connectivity pre-checks") ||
          lower.includes("allow outbound") ||
          lower.includes("port 7844"))
      ) {
        return { visible: false, sourceLabel, level: "info", text: raw };
      }
      if (
        !isInfoLine &&
        (lower.includes("127.0.0.1:7844") ||
          lower.includes("allow outbound") ||
          lower.includes("port 7844"))
      ) {
        return {
          visible: true,
          sourceLabel,
          level: "error",
          text: isRu
            ? "Не удалось подключиться к Cloudflare (порт 7844 / DNS). Откройте «Настройки» → «Регион» → выберите US."
            : "Could not reach Cloudflare edge (port 7844 / DNS). Select US region in Settings."
        };
      }
      if (
        !isInfoLine &&
        (lower.includes("failed") ||
          lower.includes(" err ") ||
          lower.includes("error=") ||
          lower.includes("error:") ||
          lower.includes("unauthorized") ||
          lower.includes("cannot "))
      ) {
        return {
          visible: true,
          sourceLabel,
          level: "error",
          text: isRu ? `Ошибка Cloudflare: ${raw}` : raw
        };
      }
      return { visible: false, sourceLabel, level: "info", text: raw };
    }

    const level =
      lower.includes("error") || lower.includes("failed") || lower.includes("ошибка") || lower.includes("не удалось")
        ? "error"
        : lower.includes("ready") || lower.includes("listening") || lower.includes("complete") || lower.includes("запущен") || lower.includes("готов") || lower.includes("создан")
          ? "ok"
          : "info";

    if (!isRu) return { visible: true, sourceLabel, level, text: raw };

    let m;
    if ((m = raw.match(/^Starting cloudflared \((quick|custom) mode\): (.+)$/i))) {
      return { visible: true, sourceLabel, level: "info", text: `Запускаем cloudflared (${m[1].toLowerCase() === "custom" ? "свой домен" : "быстрый туннель"})...` };
    }
    if (lower.includes("waiting for cloudflare edge connection")) {
      const u = raw.match(/https:\/\/[a-z0-9-]+\.trycloudflare\.com/i);
      return { visible: true, sourceLabel, level: "info", text: u ? `Получена ссылка ${u[0]} — ждём подключения к Cloudflare edge...` : "Ждём подключения к Cloudflare edge..." };
    }
    if (lower.startsWith("stopping cloudflared")) {
      return { visible: true, sourceLabel, level: "info", text: "Останавливаем туннель Cloudflare..." };
    }
    if (lower.includes("cloudflared.exe not found")) {
      return { visible: true, sourceLabel, level: "error", text: "Не найден cloudflared.exe. Откройте «Мастер настройки»." };
    }
    if ((m = raw.match(/^Reconnecting in (\d+)s \(attempt (\d+)\)/i))) {
      return { visible: true, sourceLabel, level: "info", text: `Переподключение через ${m[1]} сек (попытка №${m[2]})...` };
    }
    if ((m = raw.match(/^cloudflared exited with status (.+)$/i))) {
      return { visible: true, sourceLabel, level: "error", text: `Туннель завершился (код: ${m[1]}).` };
    }
    if ((m = raw.match(/^Warning: could not attach cloudflared PID (\d+) to Job Object:/i))) {
      return { visible: false, sourceLabel, level: "info", text: raw };
    }
    return { visible: true, sourceLabel, level, text: raw };
  }

  // ── Log views: incremental append, rAF-batched, rendered only while visible ──
  const logViews = {
    live: { tab: "logs", boxId: "live-log-box", emptyKey: "empty_logs", clean: true, source: () => rawLogEntries, full: true, pending: [], queued: false, lines: [] },
    setup: { tab: "setup", boxId: "setup-log", emptyKey: null, clean: false, source: () => rawSetupEntries, full: true, pending: [], queued: false, lines: [] }
  };

  function humanizedCached(entry) {
    if (entry._hLang !== window.CURRENT_LANG) {
      entry._h = humanizeLogEntry(entry);
      entry._hLang = window.CURRENT_LANG;
    }
    return entry._h;
  }

  function buildLogRow(view, entry) {
    const h = humanizedCached(entry);
    if (view.clean && !showRawLogs && !h.visible) return null;
    if (!h.text) return null;
    const formatted = `[${entry.ts}] [${h.sourceLabel}] ${h.text}`;
    const query = view.clean ? logSearchQuery.trim().toLowerCase() : "";
    if (query && !formatted.toLowerCase().includes(query) && !String(entry.line || "").toLowerCase().includes(query)) return null;

    const row = document.createElement("div");
    const srcKey = (entry.source || "app").toLowerCase();
    row.className = "log-line" + (h.level === "error" ? " is-error" : h.level === "ok" ? " is-ok" : "");

    const tsSpan = document.createElement("span");
    tsSpan.className = "log-ts";
    tsSpan.textContent = entry.ts || "";

    const srcSpan = document.createElement("span");
    let badgeCls = `src-${srcKey}`;
    if (h.level === "error") badgeCls = "src-error";
    else if (h.level === "ok" && srcKey === "cloudflared") badgeCls = "src-ok";
    srcSpan.className = `log-src ${badgeCls}`;
    srcSpan.textContent = h.sourceLabel;

    const msgSpan = document.createElement("span");
    msgSpan.className = "log-msg";
    msgSpan.textContent = h.text;

    row.append(tsSpan, srcSpan, msgSpan);
    return { row, formatted };
  }

  function updatePauseLogsButton() {
    const btn = byId("btn-pause-logs");
    if (!btn) return;
    btn.classList.toggle("is-paused", logsPaused);
    btn.setAttribute("aria-pressed", String(logsPaused));
    if (!logsPaused) {
      btn.textContent = window.t("btn_pause");
    } else if (pausedMissed > 0) {
      btn.textContent = window.t("btn_resume_missed", { n: pausedMissed });
    } else {
      btn.textContent = window.t("btn_resume");
    }
  }

  function showLogEmpty(view, box) {
    const empty = document.createElement("div");
    empty.className = "log-empty";
    const filtered = view.clean && logSearchQuery.trim() && view.source().length > 0;
    const msg = document.createElement("span");
    msg.textContent = filtered ? window.t("empty_filtered") : (view.emptyKey ? window.t(view.emptyKey) : "");
    empty.appendChild(msg);

    if (view.clean) {
      if (filtered) {
        const clearBtn = document.createElement("button");
        clearBtn.type = "button";
        clearBtn.className = "btn btn-ghost btn-xs";
        clearBtn.textContent = window.t("btn_clear_filter");
        clearBtn.addEventListener("click", () => {
          logSearchQuery = "";
          const inp = byId("log-search");
          if (inp) inp.value = "";
          invalidateLog(logViews.live);
        });
        empty.appendChild(clearBtn);
      } else if (!state || !state.http_running) {
        const startBtn = document.createElement("button");
        startBtn.type = "button";
        startBtn.className = "btn btn-primary btn-xs";
        startBtn.textContent = window.t("btn_start");
        startBtn.addEventListener("click", toggleServerAction);
        empty.appendChild(startBtn);
      }
    }
    box.appendChild(empty);
  }

  function renderLogView(view) {
    view.queued = false;
    const box = byId(view.boxId);
    if (!box) return;
    if (view.full) {
      view.full = false;
      view.pending = [];
      view.lines = [];
      const frag = document.createDocumentFragment();
      for (const entry of view.source()) {
        const r = buildLogRow(view, entry);
        if (r) { view.lines.push(r.formatted); frag.appendChild(r.row); }
      }
      box.textContent = "";
      if (view.lines.length === 0) showLogEmpty(view, box);
      else { box.appendChild(frag); box.scrollTop = box.scrollHeight; }
      return;
    }
    if (view.pending.length === 0) return;
    // Auto-scroll only if the user is already at the bottom (reading history is not interrupted).
    const nearBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 48;
    const frag = document.createDocumentFragment();
    let added = 0;
    for (const entry of view.pending) {
      const r = buildLogRow(view, entry);
      if (r) { view.lines.push(r.formatted); frag.appendChild(r.row); added++; }
    }
    view.pending = [];
    if (!added) return;
    const empty = box.querySelector(".log-empty");
    if (empty) empty.remove();
    box.appendChild(frag);
    while (box.childElementCount > MAX_LOG_ROWS) box.firstElementChild.remove();
    if (view.lines.length > MAX_LOG_ROWS) view.lines.splice(0, view.lines.length - MAX_LOG_ROWS);
    if (nearBottom) box.scrollTop = box.scrollHeight;
  }

  function isLogViewVisible(view) {
    return activeTab === view.tab && !document.hidden;
  }

  function scheduleLogRender(view) {
    if (view.queued || !isLogViewVisible(view)) return;
    view.queued = true;
    requestAnimationFrame(() => renderLogView(view));
  }

  function invalidateLog(view) {
    view.full = true;
    view.pending = [];
    scheduleLogRender(view);
  }

  function queueLogEntry(view, entry) {
    if (view === logViews.live && logsPaused) {
      pausedMissed++;
      view.full = true;
      updatePauseLogsButton();
      return;
    }
    if (!isLogViewVisible(view)) {
      view.full = true; // rebuild once when the tab is opened
      view.pending = [];
      return;
    }
    if (!view.full) view.pending.push(entry);
    scheduleLogRender(view);
  }

  function tunnelStatusDisplay(ts) {
    if (!ts || typeof ts !== "object") {
      return { text: window.t("status_stopped"), cls: "pill-stopped", dot: "dot-stopped", meta: "—" };
    }
    switch (ts.state) {
      case "running":
        return { text: window.t("status_running"), cls: "pill-running", dot: "dot-running", meta: ts.url || "—" };
      case "starting":
        return { text: window.t("status_starting"), cls: "pill-starting", dot: "dot-starting", meta: "cloudflared..." };
      case "reconnecting":
        return { text: window.t("status_reconnecting"), cls: "pill-starting", dot: "dot-starting", meta: `#${ts.attempt} (${ts.delay_secs}s)` };
      case "error":
        return { text: window.t("status_error"), cls: "pill-error", dot: "dot-error", meta: ts.message || window.t("status_error") };
      default:
        return { text: window.t("status_stopped"), cls: "pill-stopped", dot: "dot-stopped", meta: "—" };
    }
  }

  function renderAuthTab(snap) {
    const cfg = snap.config || {};
    const style = cfg.auth_style || "bearer";
    const customHdr = (cfg.custom_auth_header || "").trim();
    const allowQ = cfg.allow_query_token !== false;

    document.querySelectorAll("[data-auth-style]").forEach((el) => {
      el.classList.toggle("active", el.dataset.authStyle === style);
    });
    byId("style-apikey-code").textContent = `${customHdr || "X-API-Key"}: ...`;
    byId("mini-auth-badge").textContent = snap.auth_enabled ? (AUTH_STYLE_LABELS[style] || "Bearer") : window.t("auth_open");
    byId("mini-auth-badge").className = "stat-pill mono " + (snap.auth_enabled ? "pill-accent" : "pill-starting");

    if (!authOptsHydrated) {
      byId("auth-custom-header").value = customHdr;
      byId("auth-allow-query").checked = allowQ;
      authOptsHydrated = true;
    }

    // Rebuild matrix + vault only when something actually changed (keeps focus/hover stable).
    const allKeys = Array.isArray(cfg.api_keys) ? cfg.api_keys : [];
    byId("nav-keys-count").textContent = String(allKeys.filter((k) => k.enabled).length);
    const sig = JSON.stringify([
      window.CURRENT_LANG, customHdr, allowQ, snap.public_url || snap.local_url || "",
      allKeys.map((k) => [k.id, k.name, k.enabled, k.read_only, k.key, k.created_at])
    ]);
    if (sig === keysSig) return;
    keysSig = sig;

    // Accepted methods matrix
    const matrix = byId("accepted-matrix");
    matrix.textContent = "";
    const methods = [
      { label: "Authorization: Bearer", on: true },
      { label: "X-API-Key", on: true },
      { label: "Api-Key", on: true },
      { label: "X-Auth-Token", on: true },
      { label: "X-MCP-API-Key", on: true },
      { label: "Authorization: ApiKey", on: true },
      { label: "Authorization: Basic", on: true },
      { label: "?api_key= / ?token=", on: allowQ }
    ];
    if (customHdr) methods.push({ label: `${customHdr} (custom)`, on: true });
    methods.forEach((m) => {
      const chip = document.createElement("span");
      chip.className = "method-chip mono" + (m.on ? "" : " is-off");
      chip.textContent = m.on ? `✓ ${m.label}` : m.label;
      matrix.appendChild(chip);
    });

    // Keys vault
    const keys = Array.isArray(cfg.api_keys) ? cfg.api_keys : [];
    byId("nav-keys-count").textContent = String(keys.filter((k) => k.enabled).length);
    const list = byId("keys-list");
    list.textContent = "";
    if (keys.length === 0) {
      const empty = document.createElement("div");
      empty.className = "empty-vault";
      const iconWrap = document.createElement("span");
      iconWrap.className = "empty-vault-icon";
      iconWrap.setAttribute("aria-hidden", "true");
      iconWrap.innerHTML = '<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="8" cy="15" r="4"/><path d="M10.85 12.15 19 4"/><path d="M18 5l2 2"/><path d="M15 8l2 2"/></svg>';
      const txt = document.createElement("span");
      txt.textContent = window.t("empty_keys");
      const cta = document.createElement("button");
      cta.type = "button";
      cta.className = "btn btn-primary btn-xs";
      cta.textContent = window.t("btn_create_first_key");
      cta.addEventListener("click", () => {
        const inp = byId("new-key-name");
        if (inp) { inp.focus(); inp.scrollIntoView({ block: "center", behavior: "smooth" }); }
      });
      empty.append(iconWrap, txt, cta);
      list.appendChild(empty);
      return;
    }

    const baseUrl = (snap.public_url || snap.local_url || "").replace(/\/$/, "");
    keys.forEach((k) => {
      const row = document.createElement("div");
      row.className = "key-row" + (k.enabled ? "" : " is-disabled");

      const meta = document.createElement("div");
      meta.className = "key-meta";

      const nameLine = document.createElement("div");
      nameLine.className = "key-name-line";
      const nameEl = document.createElement("span");
      nameEl.className = "key-name";
      nameEl.textContent = k.name;
      const scopeEl = document.createElement("span");
      scopeEl.className = "stat-pill " + (k.read_only ? "pill-starting" : "pill-running");
      scopeEl.textContent = window.t(k.read_only ? "scope_ro" : "scope_full");
      nameLine.append(nameEl, scopeEl);

      const secretEl = document.createElement("span");
      secretEl.className = "key-secret mono";
      secretEl.textContent = `${maskSecret(k.key)} · ${k.created_at || ""}`;

      meta.append(nameLine, secretEl);

      const actions = document.createElement("div");
      actions.className = "key-actions";

      const sw = document.createElement("label");
      sw.className = "toggle-switch";
      const cb = document.createElement("input");
      cb.type = "checkbox";
      cb.checked = Boolean(k.enabled);
      cb.setAttribute("aria-label", k.name);
      cb.addEventListener("change", async () => {
        try {
          const nextSnap = await invoke("toggle_api_key", { id: k.id, enabled: cb.checked });
          renderStatus(nextSnap);
        } catch (err) {
          cb.checked = !cb.checked;
          showToast(String(err), true);
        }
      });
      const track = document.createElement("span");
      track.className = "toggle-track";
      sw.append(cb, track);

      const copyKeyBtn = document.createElement("button");
      copyKeyBtn.className = "btn btn-secondary btn-xs";
      copyKeyBtn.type = "button";
      copyKeyBtn.textContent = window.t("btn_copy");
      copyKeyBtn.addEventListener("click", () => copyText(k.key, null, copyKeyBtn));

      const copyUrlBtn = document.createElement("button");
      copyUrlBtn.className = "btn btn-ghost btn-xs";
      copyUrlBtn.type = "button";
      copyUrlBtn.textContent = window.t("btn_copy_url_key");
      copyUrlBtn.addEventListener("click", () => copyText(`${baseUrl}/mcp?api_key=${k.key}`, window.t("toast_copied_mcp"), copyUrlBtn));

      const delBtn = document.createElement("button");
      delBtn.className = "btn btn-danger-outline btn-xs";
      delBtn.type = "button";
      delBtn.textContent = window.t("btn_revoke");
      delBtn.addEventListener("click", async () => {
        const ok = await confirmDialog(window.t("confirm_revoke_key", { n: k.name }), { danger: true, okLabel: window.t("btn_revoke") });
        if (!ok) return;
        try {
          const nextSnap = await invoke("delete_api_key", { id: k.id });
          renderStatus(nextSnap);
          showToast(window.t("toast_key_revoked"));
        } catch (err) {
          showToast(String(err), true);
        }
      });

      actions.append(sw, copyKeyBtn, copyUrlBtn, delBtn);
      row.append(meta, actions);
      list.appendChild(row);
    });
  }

  function updateHeroAndControls(snap) {
    const ts = snap.tunnel_status || {};
    const heroTitle = byId("hero-title");
    const heroSub = byId("status-banner-text");
    let stateAttr = "stopped";
    let dotCls = "dot-stopped";

    if (!snap.http_running) {
      if (ts.state === "error") {
        heroTitle.textContent = window.t("hero_error");
        heroSub.textContent = ts.message ? String(ts.message) : window.t("banner_error");
        stateAttr = "error";
        dotCls = "dot-error";
      } else {
        heroTitle.textContent = window.t("hero_stopped");
        heroSub.textContent = window.t("banner_stopped");
        stateAttr = "stopped";
        dotCls = "dot-stopped";
      }
    } else if (ts.state === "starting") {
      heroTitle.textContent = window.t("hero_starting");
      heroSub.textContent = window.t("banner_starting");
      stateAttr = "starting";
      dotCls = "dot-starting";
    } else if (ts.state === "reconnecting") {
      heroTitle.textContent = window.t("hero_reconnecting");
      heroSub.textContent = window.t("banner_reconnecting");
      stateAttr = "starting";
      dotCls = "dot-starting";
    } else if (ts.state === "error") {
      heroTitle.textContent = window.t("hero_error");
      heroSub.textContent = ts.message ? String(ts.message) : window.t("banner_error");
      stateAttr = "error";
      dotCls = "dot-error";
    } else if (ts.state === "running") {
      heroTitle.textContent = window.t("hero_running_tunnel");
      heroSub.textContent = window.t("banner_running_tunnel");
      stateAttr = "running";
      dotCls = "dot-running";
    } else {
      heroTitle.textContent = window.t("hero_running_local");
      heroSub.textContent = window.t("banner_running_local");
      stateAttr = "running";
      dotCls = "dot-running";
    }

    document.body.dataset.serverState = stateAttr;
    byId("hero-dot").className = "status-dot " + dotCls;
    byId("dock-dot").className = "status-dot " + dotCls;
    byId("sidebar-status-dot").className = "status-dot " + dotCls;
    byId("hero-eyebrow").textContent = window.t("hero_eyebrow_fmt", { p: snap.http_port });
    byId("btn-hero-logs").classList.toggle("hidden", stateAttr !== "error");
    byId("btn-hero-copy-mcp").classList.toggle("hidden", !snap.http_running);
    const tunnelExposed = ts.state === "running" || ts.state === "starting" || ts.state === "reconnecting" || Boolean(snap.public_url);
    const exposed = Boolean(snap.http_running) && !snap.auth_enabled && tunnelExposed;
    byId("exposure-banner").classList.toggle("hidden", !exposed);

    byId("dock-title").textContent = snap.http_running
      ? (ts.state === "running" ? window.t("status_running") : window.t("mode_local"))
      : window.t("status_stopped");
    byId("dock-sub").textContent = snap.public_url ? snap.public_url.replace(/^https?:\/\//, "") : `127.0.0.1:${snap.http_port}`;

    const dockBtn = byId("btn-dock-power");
    dockBtn.classList.toggle("is-stop", Boolean(snap.http_running));

    const modeName = selectedMode === "custom" ? window.t("mode_custom") : selectedMode === "local" ? window.t("mode_local") : window.t("mode_quick");
    byId("pill-transport").textContent = modeName;
    const style = (snap.config && snap.config.auth_style) || "bearer";
    const pillAuth = byId("pill-auth");
    pillAuth.textContent = snap.auth_enabled ? (AUTH_STYLE_LABELS[style] || "Bearer") : window.t("auth_open");
    pillAuth.className = "meta-pill mono " + (snap.auth_enabled ? "is-accent" : "is-warn");

    const ro = Boolean(snap.config && snap.config.read_only_mode);
    const pillSafety = byId("pill-safety");
    pillSafety.textContent = window.t(ro ? "safety_readonly" : "safety_full");
    pillSafety.className = "meta-pill " + (ro ? "is-warn" : "is-live");

    const uptimePill = byId("stat-uptime-pill");
    if (snap.http_running) {
      uptimePill.textContent = window.t("uptime_fmt", { u: formatUptime(snap.uptime_secs) });
      uptimePill.classList.remove("hidden");
    } else {
      uptimePill.classList.add("hidden");
    }

    const hintKey = selectedMode === "custom" ? "hint_mode_custom" : selectedMode === "local" ? "hint_mode_local" : "hint_mode_quick";
    byId("mode-hint").textContent = window.t(hintKey);

    setPressed(byId("btn-auth-on"), Boolean(snap.auth_enabled));
    setPressed(byId("btn-auth-off"), !snap.auth_enabled);
    const authHint = byId("auth-mode-hint");
    const isPublic = snap.http_running ? tunnelExposed : selectedMode !== "local";
    if (snap.auth_enabled) {
      authHint.textContent = window.t("hint_auth_protected");
      authHint.className = "island-hint hint-safe";
    } else if (isPublic) {
      authHint.textContent = window.t("hint_auth_open_tunnel");
      authHint.className = "island-hint hint-warn";
    } else {
      authHint.textContent = window.t("hint_auth_open_local");
      authHint.className = "island-hint hint-safe";
    }

    setPressed(byId("btn-ro-on"), ro);
    setPressed(byId("btn-ro-off"), !ro);
    byId("sidebar-ro-badge").classList.toggle("hidden", !ro);
    const safetyHint = byId("safety-mode-hint");
    safetyHint.textContent = window.t(ro ? "hint_safety_ro" : "hint_safety_full");
    safetyHint.className = "island-hint " + (ro ? "hint-warn" : "");

    byId("token-controls").classList.toggle("token-disabled", !snap.auth_enabled);
    byId("auth-status-note").textContent = snap.auth_enabled ? window.t("auth_enabled_note") : window.t("token_disabled_note");
  }

  function renderStatus(snap) {
    state = snap;
    if (!snap) return;
    uptimeBaseMs = snap.http_running ? Date.now() - (Number(snap.uptime_secs) || 0) * 1000 : 0;
    // Skip the whole DOM pass when nothing but uptime changed (uptime is ticked locally).
    const { uptime_secs: _uptime, ...stable } = snap;
    const sig = window.CURRENT_LANG + "|" + selectedMode + "|" + JSON.stringify(stable);
    if (sig === lastSnapSig) {
      tickUptime();
      return;
    }
    lastSnapSig = sig;

    if (snap.config && snap.config.theme) applyTheme(snap.config.theme);

    byId("version-badge").textContent = "v" + snap.version;
    byId("stat-server-val").textContent = "127.0.0.1:" + snap.http_port;

    const srvPill = byId("stat-server-sub");
    if (snap.http_running) {
      srvPill.textContent = window.t("status_running");
      srvPill.className = "stat-pill pill-running";
      byId("stat-uptime").textContent = window.t("uptime_fmt", { u: formatUptime(snap.uptime_secs) });
    } else {
      srvPill.textContent = window.t("status_stopped");
      srvPill.className = "stat-pill pill-stopped";
      byId("stat-uptime").textContent = "";
    }

    const tInfo = tunnelStatusDisplay(snap.tunnel_status);
    byId("stat-tunnel-val").textContent = tInfo.text;
    byId("stat-tunnel-sub").textContent = tInfo.meta;
    byId("stat-tunnel-sub").title = tInfo.meta;

    const tPct = snap.tools_total > 0 ? Math.round((snap.tools_enabled / snap.tools_total) * 100) : 0;
    byId("stat-tools-val").textContent = `${snap.tools_enabled} / ${snap.tools_total}`;
    byId("stat-tools-pct").textContent = `${tPct}%`;
    byId("bar-tools").style.width = `${tPct}%`;

    const maxVisBytes = ((snap.config && snap.config.vision_max_memory_mb) || 64) * 1024 * 1024;
    const vPct = Math.min(100, Math.round(((snap.vision_used_bytes || 0) / maxVisBytes) * 100));
    byId("stat-vision-val").textContent = String(snap.vision_items);
    byId("stat-vision-sub").textContent = formatBytes(snap.vision_used_bytes);
    byId("bar-vision").style.width = `${vPct}%`;

    byId("public-url-input").value = snap.public_url || snap.local_url || "";
    byId("token-input").value = snap.auth_token || "";

    const startBtn = byId("btn-start-stop");
    const startLbl = byId("btn-start-stop-label");
    const startIcon = startBtn.querySelector(".cta-icon-circle");
    if (snap.http_running) {
      startLbl.textContent = window.t("btn_stop");
      startBtn.classList.add("is-stop");
      startIcon.innerHTML = STOP_SVG;
    } else {
      startLbl.textContent = window.t("btn_start");
      startBtn.classList.remove("is-stop");
      startIcon.innerHTML = PLAY_SVG;
    }

    refreshSnippetPreview();
    renderAuthTab(snap);

    setBadge("env-cf-badge", snap.cloudflared_installed, window.t("env_ok"), window.t("env_missing"));
    setBadge("env-cert-badge", snap.cf_cert_exists, window.t("env_logged_in"), window.t("env_not_logged_in"));
    setBadge("env-cfg-badge", snap.cf_config_exists, window.t("env_configured"), window.t("env_not_configured"));
    setBadge("env-admin-badge", snap.is_elevated, window.t("env_yes"), window.t("env_no"));
    byId("env-cf-path").textContent = snap.cloudflared_path || "";
    byId("cf-ready-row").classList.toggle("hidden", !snap.cloudflared_installed);
    byId("cf-install-row").classList.toggle("hidden", Boolean(snap.cloudflared_installed));
    byId("data-dir-path").textContent = snap.app_data_dir || "";

    if (!settingsDirty) {
      populateSettingsForm(snap.config, snap.tool_counts_by_group || {});
      if (snap.config.mode === "custom" || snap.config.mode === "quick" || snap.config.mode === "local") {
        selectedMode = snap.config.mode;
      }
      updateModeButtons();
    }

    updateHeroAndControls(snap);
    updateWizardStepper(snap);
  }

  function updateWizardStepper(snap) {
    const steps = [1, 2, 3, 4].map((n) => byId("wiz-step-" + n));
    if (!steps[0]) return;
    steps.forEach((el) => {
      el.classList.remove("is-done", "is-active", "is-error");
    });
    if (wizardRunning) {
      for (let i = 1; i <= 4; i++) {
        const el = steps[i - 1];
        if (wizardStepError === i) el.classList.add("is-error");
        else if (i < wizardActiveStep) el.classList.add("is-done");
        else if (i === wizardActiveStep) el.classList.add("is-active");
      }
      return;
    }
    if (wizardStepError > 0) {
      for (let i = 1; i <= 4; i++) {
        if (i < wizardStepError) steps[i - 1].classList.add("is-done");
        else if (i === wizardStepError) steps[i - 1].classList.add("is-error");
      }
      return;
    }
    const certOk = Boolean(snap && snap.cf_cert_exists);
    const cfgOk = Boolean(snap && snap.cf_config_exists);
    if (certOk) steps[0].classList.add("is-done");
    if (cfgOk) {
      steps[1].classList.add("is-done");
      steps[2].classList.add("is-done");
      steps[3].classList.add("is-done");
    }
  }

  function setBadge(id, ok, yesText, noText) {
    const el = byId(id);
    el.textContent = ok ? yesText : noText;
    el.className = "stat-pill " + (ok ? "pill-running" : "pill-stopped");
  }

  function updateModeButtons() {
    document.querySelectorAll("[data-mode]").forEach((btn) => {
      setPressed(btn, btn.dataset.mode === selectedMode);
    });
    if (state) updateHeroAndControls(state);
  }

  function populateSettingsForm(cfg, counts) {
    // Only touch the form when the saved config really changed: polling no longer
    // overwrites a value the user is typing or rebuilds the tool-group tiles.
    const fSig = window.CURRENT_LANG + JSON.stringify(cfg) + JSON.stringify(counts) + String(state && state.autostart_enabled);
    if (fSig === formSig) return;
    formSig = fSig;
    byId("cfg-port").value = cfg.port;
    byId("cfg-mode").value = cfg.mode || "quick";
    byId("cfg-protocol").value = cfg.cf_protocol;
    byId("cfg-region").value = cfg.cf_region ?? "us";
    byId("cfg-hostname").value = cfg.hostname || "";
    byId("cfg-tunnel-name").value = cfg.tunnel_name || "universal-os-mcp";
    byId("cfg-auth-enabled").checked = Boolean(cfg.auth_enabled);
    byId("cfg-read-only").checked = Boolean(cfg.read_only_mode);
    byId("cfg-auto-restart").checked = Boolean(cfg.auto_restart);
    byId("cfg-auto-start-server").checked = Boolean(cfg.auto_start_server);
    byId("cfg-start-minimized").checked = cfg.start_minimized_on_autostart !== false;
    byId("cfg-auto-check-updates").checked = cfg.auto_check_updates !== false;
    if (state && typeof state.autostart_enabled === "boolean") {
      byId("cfg-autostart").checked = state.autostart_enabled;
    }
    byId("cfg-minimize-tray").checked = Boolean(cfg.minimize_to_tray);
    byId("cfg-vision-mb").value = cfg.vision_max_memory_mb;
    byId("cfg-vision-ttl").value = cfg.vision_ttl_secs;
    byId("cfg-ax-nodes").value = cfg.browser_ax_max_nodes;
    byId("cfg-jpeg-q").value = cfg.browser_jpeg_quality;
    byId("cfg-idle-secs").value = cfg.browser_idle_timeout_secs;

    if (!byId("wiz-hostname").value && cfg.hostname) byId("wiz-hostname").value = cfg.hostname;
    if (!byId("wiz-tunnel-name").value && cfg.tunnel_name) byId("wiz-tunnel-name").value = cfg.tunnel_name;
    byId("wiz-region").value = cfg.cf_region ?? "us";

    const grid = byId("tool-groups-grid");
    grid.textContent = "";
    TOOL_GROUPS.forEach((group) => {
      const enabled = cfg.enabled_groups ? Boolean(cfg.enabled_groups[group]) : true;
      const label = document.createElement("label");
      label.className = "group-tile" + (enabled ? " is-enabled" : "");

      const info = document.createElement("div");
      info.className = "group-tile-info";
      const name = document.createElement("span");
      name.className = "group-tile-name";
      name.textContent = window.t("group_" + group);
      name.dataset.i18n = "group_" + group;
      const count = document.createElement("span");
      count.className = "group-tile-count";
      count.dataset.groupCount = group;
      count.textContent = window.t("tools_count_fmt", { n: counts[group] ?? 0 });
      info.append(name, count);

      const sw = document.createElement("span");
      sw.className = "toggle-switch";
      const cb = document.createElement("input");
      cb.type = "checkbox";
      cb.id = "grp-" + group;
      cb.checked = enabled;
      const track = document.createElement("span");
      track.className = "toggle-track";
      cb.addEventListener("change", () => {
        label.classList.toggle("is-enabled", cb.checked);
        setSettingsDirty(true);
      });
      sw.append(cb, track);
      label.append(info, sw);
      grid.appendChild(label);
    });
  }

  function clearFieldError(el) {
    if (!el) return;
    el.classList.remove("is-invalid");
    el.removeAttribute("aria-invalid");
    const field = el.closest(".field");
    if (!field) return;
    const err = field.querySelector(".field-error");
    if (err) err.remove();
  }

  function setFieldError(el, msg) {
    if (!el) return;
    el.classList.add("is-invalid");
    el.setAttribute("aria-invalid", "true");
    const field = el.closest(".field");
    if (!field) return;
    let err = field.querySelector(".field-error");
    if (!err) {
      err = document.createElement("div");
      err.className = "field-error";
      field.appendChild(err);
    }
    err.textContent = msg;
  }

  function validateSettingsForm() {
    let firstInvalid = null;
    const mark = (el, msg) => {
      setFieldError(el, msg);
      if (!firstInvalid) firstInvalid = el;
    };
    const checkInt = (id, min, max) => {
      const el = byId(id);
      clearFieldError(el);
      const raw = String(el.value || "").trim();
      if (!/^-?\d+$/.test(raw)) {
        mark(el, window.t("err_int_range", { min, max }));
        return;
      }
      const n = Number(raw);
      if (!Number.isInteger(n) || n < min || n > max) {
        mark(el, window.t("err_int_range", { min, max }));
      }
    };

    checkInt("cfg-port", 1, 65535);
    checkInt("cfg-vision-mb", 4, 1024);
    checkInt("cfg-vision-ttl", 30, 3600);
    checkInt("cfg-ax-nodes", 50, 2000);
    checkInt("cfg-jpeg-q", 30, 100);
    checkInt("cfg-idle-secs", 0, 7200);

    const hostEl = byId("cfg-hostname");
    clearFieldError(hostEl);
    if (byId("cfg-mode").value === "custom") {
      const h = hostEl.value.trim();
      if (!h || !h.includes(".") || /\s/.test(h) || h.includes("://")) {
        mark(hostEl, window.t("err_hostname"));
      }
    }

    if (firstInvalid) {
      firstInvalid.focus();
      showToast(window.t("err_fix_fields"), true);
      return false;
    }
    return true;
  }

  function readSettingsForm() {
    const base = state ? JSON.parse(JSON.stringify(state.config)) : {};
    base.language = window.CURRENT_LANG;
    base.theme = currentTheme;
    base.port = parseInt(byId("cfg-port").value, 10);
    const modeVal = byId("cfg-mode").value;
    base.mode = modeVal === "custom" || modeVal === "local" ? modeVal : "quick";
    base.cf_protocol = byId("cfg-protocol").value || "http2";
    base.cf_region = byId("cfg-region").value;
    base.hostname = byId("cfg-hostname").value.trim();
    base.tunnel_name = byId("cfg-tunnel-name").value.trim() || "universal-os-mcp";
    base.auth_enabled = byId("cfg-auth-enabled").checked;
    base.read_only_mode = byId("cfg-read-only").checked;
    base.auto_restart = byId("cfg-auto-restart").checked;
    base.auto_start_server = byId("cfg-auto-start-server").checked;
    base.start_minimized_on_autostart = byId("cfg-start-minimized").checked;
    base.auto_check_updates = byId("cfg-auto-check-updates").checked;
    base.minimize_to_tray = byId("cfg-minimize-tray").checked;
    base.vision_max_memory_mb = parseInt(byId("cfg-vision-mb").value, 10);
    base.vision_ttl_secs = parseInt(byId("cfg-vision-ttl").value, 10);
    base.browser_ax_max_nodes = parseInt(byId("cfg-ax-nodes").value, 10);
    base.browser_jpeg_quality = parseInt(byId("cfg-jpeg-q").value, 10);
    base.browser_idle_timeout_secs = parseInt(byId("cfg-idle-secs").value, 10);
    base.enabled_groups = base.enabled_groups || {};
    TOOL_GROUPS.forEach((group) => {
      const cb = byId("grp-" + group);
      base.enabled_groups[group] = cb ? cb.checked : true;
    });
    return base;
  }

  function pushLiveEntry(entry) {
    rawLogEntries.push(entry);
    if (rawLogEntries.length > MAX_LOG_ROWS) rawLogEntries.shift();
    queueLogEntry(logViews.live, entry);
  }

  function trackWizardLog(entry) {
    const line = String((entry && entry.line) || "").toLowerCase();
    if (!line) return;
    if (line.includes("step 1") || line.includes("login")) wizardActiveStep = Math.max(wizardActiveStep, 1);
    if (line.includes("step 2") || line.includes("create tunnel") || line.includes("tunnel create")) wizardActiveStep = Math.max(wizardActiveStep, 2);
    if (line.includes("step 3") || line.includes("route dns") || line.includes("cname")) wizardActiveStep = Math.max(wizardActiveStep, 3);
    if (line.includes("step 4") || line.includes("config.yml") || line.includes("wrote config")) wizardActiveStep = Math.max(wizardActiveStep, 4);
    if (line.includes("error") || line.includes("failed")) wizardStepError = wizardActiveStep || 1;
    updateWizardStepper(state);
  }

  function pushSetupEntry(entry) {
    rawSetupEntries.push(entry);
    if (rawSetupEntries.length > MAX_LOG_ROWS) rawSetupEntries.shift();
    if (wizardRunning) trackWizardLog(entry);
    queueLogEntry(logViews.setup, entry);
  }

  async function refreshStatus() {
    try {
      renderStatus(await invoke("get_status"));
    } catch (err) {
      showToast(String(err), true);
    }
  }

  // Coalesce bursts of tunnel status events into one get_status call.
  function scheduleRefresh() {
    clearTimeout(refreshTimer);
    refreshTimer = setTimeout(refreshStatus, 250);
  }

  function tickUptime() {
    if (!state || !state.http_running || !uptimeBaseMs || activeTab !== "dashboard") return;
    const txt = window.t("uptime_fmt", { u: formatUptime((Date.now() - uptimeBaseMs) / 1000) });
    const a = byId("stat-uptime");
    const b = byId("stat-uptime-pill");
    if (a && a.textContent !== txt) a.textContent = txt;
    if (b && b.textContent !== txt) b.textContent = txt;
  }

  function startTimers() {
    stopTimers();
    uptimeTimer = setInterval(tickUptime, 1000);
    // Events push real changes; this slow poll is only a safety net.
    pollTimer = setInterval(() => { if (state && state.http_running) refreshStatus(); }, 15000);
  }

  function stopTimers() {
    clearInterval(uptimeTimer);
    clearInterval(pollTimer);
    uptimeTimer = null;
    pollTimer = null;
  }

  function groupLabel(g) {
    if (!g) return "";
    const key = "group_" + g;
    const v = window.t(key);
    return v === key ? g : v;
  }

  async function refreshLogs() {
    try {
      const entries = await invoke("get_logs");
      rawLogEntries = Array.isArray(entries) ? entries : [];
      invalidateLog(logViews.live);
    } catch (_) {}
  }

  function populateAuditGroupFilter() {
    const sel = byId("audit-group");
    if (!sel) return;
    const prev = auditGroupFilter;
    sel.textContent = "";
    const allOpt = document.createElement("option");
    allOpt.value = "";
    allOpt.textContent = window.t("filter_all_groups");
    sel.appendChild(allOpt);
    const groups = new Set(TOOL_GROUPS.concat(["meta"]));
    rawAuditRows.forEach((r) => { if (r.group_name) groups.add(r.group_name); });
    Array.from(groups).sort().forEach((g) => {
      const opt = document.createElement("option");
      opt.value = g;
      opt.textContent = groupLabel(g);
      sel.appendChild(opt);
    });
    sel.value = prev;
  }

  function formatAuditTs(ts) {
    const s = String(ts || "");
    if (s.length >= 19) return s.slice(5, 10) + " " + s.slice(11, 19);
    return s;
  }

  function updateAuditSortHeaders() {
    document.querySelectorAll("#subtab-audit th.th-sortable").forEach((th) => {
      const prev = th.querySelector(".sort-arrow");
      if (prev) prev.remove();
      const k = th.dataset.sort;
      if (k === auditSort.key) {
        const arrow = document.createElement("span");
        arrow.className = "sort-arrow";
        arrow.setAttribute("aria-hidden", "true");
        arrow.textContent = auditSort.dir === "asc" ? "▲" : "▼";
        th.appendChild(arrow);
        th.setAttribute("aria-sort", auditSort.dir === "asc" ? "ascending" : "descending");
      } else {
        th.setAttribute("aria-sort", "none");
      }
    });
  }

  function renderAuditTable() {
    updateAuditSortHeaders();
    const tbody = byId("audit-tbody");
    tbody.textContent = "";
    if (!rawAuditRows || rawAuditRows.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 6;
      td.className = "muted";
      td.textContent = window.t("empty_audit");
      tr.appendChild(td);
      tbody.appendChild(tr);
      return;
    }

    const q = auditSearchQuery.trim().toLowerCase();
    const filtered = rawAuditRows.filter((r) => {
      if (auditErrorsOnly && r.ok) return false;
      if (auditGroupFilter && r.group_name !== auditGroupFilter) return false;
      if (q && !`${r.tool_name || ""} ${r.group_name || ""} ${r.summary || ""}`.toLowerCase().includes(q)) return false;
      return true;
    });

    if (filtered.length === 0) {
      const tr = document.createElement("tr");
      const td = document.createElement("td");
      td.colSpan = 6;
      td.className = "muted";
      td.textContent = window.t("empty_filtered");
      tr.appendChild(td);
      tbody.appendChild(tr);
      return;
    }

    const mult = auditSort.dir === "asc" ? 1 : -1;
    filtered.sort((a, b) => {
      if (auditSort.key === "ms") return ((Number(a.duration_ms) || 0) - (Number(b.duration_ms) || 0)) * mult;
      if (auditSort.key === "tool") return String(a.tool_name || "").localeCompare(String(b.tool_name || "")) * mult;
      return String(a.ts || "").localeCompare(String(b.ts || "")) * mult;
    });

    filtered.forEach((r) => {
      const rowKey = String(r.id ?? `${r.ts}|${r.tool_name}|${r.duration_ms}`);
      const tr = document.createElement("tr");
      tr.className = "audit-row" + (expandedAuditKeys.has(rowKey) ? " is-expanded" : "");
      tr.tabIndex = 0;
      const toggleExpand = () => {
        if (expandedAuditKeys.has(rowKey)) expandedAuditKeys.delete(rowKey);
        else expandedAuditKeys.add(rowKey);
        tr.classList.toggle("is-expanded", expandedAuditKeys.has(rowKey));
      };
      tr.addEventListener("click", toggleExpand);
      tr.addEventListener("keydown", (e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          toggleExpand();
        }
      });

      const tdTs = document.createElement("td");
      tdTs.className = "mono";
      tdTs.textContent = formatAuditTs(r.ts);
      tdTs.title = r.ts || "";

      const tdTool = document.createElement("td");
      tdTool.className = "mono";
      tdTool.textContent = r.tool_name;

      const tdGroup = document.createElement("td");
      tdGroup.textContent = groupLabel(r.group_name);

      const msVal = Number(r.duration_ms) || 0;
      const tdMs = document.createElement("td");
      tdMs.className = "mono " + (msVal < 150 ? "ms-fast" : msVal < 800 ? "ms-med" : "ms-slow");
      tdMs.textContent = String(msVal);

      const tdStatus = document.createElement("td");
      const pill = document.createElement("span");
      pill.className = "stat-pill " + (r.ok ? "pill-running" : "pill-error");
      pill.textContent = window.t(r.ok ? "audit_ok" : "audit_err");
      tdStatus.appendChild(pill);

      const tdSummary = document.createElement("td");
      tdSummary.className = "summary-cell";
      tdSummary.textContent = r.summary;

      tr.append(tdTs, tdTool, tdGroup, tdMs, tdStatus, tdSummary);
      tbody.appendChild(tr);
    });
  }

  async function refreshAudit() {
    try {
      const rows = await invoke("get_audit_log", { limit: 300 });
      rawAuditRows = Array.isArray(rows) ? rows : [];
      populateAuditGroupFilter();
      renderAuditTable();
    } catch (err) {
      showToast(String(err), true);
    }
  }

  async function checkForUpdates(silent) {
    try {
      const res = await invoke("check_for_updates");
      if (res && res.update_available) {
        latestUpdateInfo = res;
        latestReleaseUrl = res.release_url || "";
        byId("update-ver-pill").textContent = `v${res.current_version} → v${res.latest_version}`;
        byId("update-banner-text").textContent = window.t("update_available_fmt", { v: res.latest_version });
        const notes = (res.release_notes || "").trim();
        byId("update-notes").textContent = notes;
        byId("update-notes").classList.add("hidden");
        byId("btn-toggle-notes").classList.toggle("hidden", !notes);
        const installBtn = byId("btn-install-update");
        installBtn.classList.toggle("hidden", !res.can_self_update);
        installBtn.disabled = false;
        installBtn.textContent = window.t("btn_install_update");
        byId("update-progress-wrap").classList.add("hidden");
        byId("update-banner").classList.remove("hidden");
      } else if (!silent && res) {
        showToast(window.t("update_up_to_date", { v: res.current_version }));
      }
    } catch (err) {
      if (!silent) showToast(window.t("update_check_err", { e: String(err) }), true);
    }
  }

  async function installUpdateAction() {
    if (!latestUpdateInfo || !latestUpdateInfo.can_self_update) return;
    const btn = byId("btn-install-update");
    btn.disabled = true;
    btn.textContent = window.t("btn_updating");
    byId("update-progress-wrap").classList.remove("hidden");
    byId("update-progress-fill").style.width = "3%";
    byId("update-progress-label").textContent = window.t("btn_updating");
    try {
      await invoke("install_update", { info: latestUpdateInfo });
    } catch (err) {
      btn.disabled = false;
      btn.textContent = window.t("btn_install_update");
      byId("update-progress-label").textContent = window.t("update_install_err", { e: String(err) });
      showToast(window.t("update_install_err", { e: String(err) }), true);
    }
  }

  // All three power controls share one busy lock: no double start / stop races.
  function setBusy(on) {
    busy = on;
    ["btn-start-stop", "btn-dock-power", "btn-restart"].forEach((id) => {
      const b = byId(id);
      if (!b) return;
      b.disabled = on;
      b.classList.toggle("is-busy", on && id !== "btn-restart");
      b.setAttribute("aria-busy", String(on));
    });
  }

  async function doStop(silent) {
    try {
      renderStatus(await invoke("stop_server"));
      if (!silent) showToast(window.t("toast_stopped"));
      return true;
    } catch (err) {
      showToast(String(err), true);
      return false;
    }
  }

  async function doStart(skipConfirm) {
    if (!skipConfirm && state && !state.auth_enabled && selectedMode !== "local") {
      const ok = await confirmDialog(window.t("confirm_public_open"), { danger: true, okLabel: window.t("btn_start_anyway") });
      if (!ok) return false;
    }
    try {
      renderStatus(await invoke("start_server", { startTunnel: selectedMode !== "local", modeOverride: selectedMode }));
      showToast(window.t("toast_started"));
      return true;
    } catch (err) {
      showToast(String(err), true);
      await refreshStatus();
      return false;
    }
  }

  async function toggleServerAction() {
    if (busy) return;
    setBusy(true);
    try {
      if (state && state.http_running) await doStop(false);
      else await doStart(false);
    } finally {
      setBusy(false);
    }
  }

  async function restartServerAction() {
    if (busy) return;
    setBusy(true);
    try {
      if (state && state.http_running && !(await doStop(true))) return;
      await doStart(true);
    } finally {
      setBusy(false);
    }
  }

  function activateLogsSubtab(which) {
    const isAudit = which === "audit";
    setPressed(byId("subtab-live-btn"), !isAudit);
    setPressed(byId("subtab-audit-btn"), isAudit);
    byId("subtab-live").classList.toggle("hidden", isAudit);
    byId("subtab-audit").classList.toggle("hidden", !isAudit);
    if (isAudit) refreshAudit();
    else scheduleLogRender(logViews.live);
  }

  async function saveSettingsAction() {
    if (!validateSettingsForm()) return;
    const prev = (state && state.config) || {};
    const next = readSettingsForm();
    const needsRestart = Boolean(state && state.http_running) &&
      RESTART_KEYS.some((k) => String(prev[k] ?? "") !== String(next[k] ?? ""));
    try {
      const snap = await invoke("save_settings", { config: next });
      setSettingsDirty(false);
      formSig = "";
      renderStatus(snap);
      if (needsRestart) {
        showToast(window.t("toast_restart_needed"), false, { label: window.t("btn_restart_now"), fn: restartServerAction });
      } else {
        showToast(window.t("toast_saved"));
      }
    } catch (err) {
      showToast(String(err), true);
    }
  }

  function wireEvents() {
    document.querySelectorAll(".nav-btn").forEach((btn) => {
      btn.addEventListener("click", () => switchTab(btn.dataset.tab));
    });
    byId("btn-goto-auth").addEventListener("click", () => switchTab("auth"));

    const switchLang = async (lang) => {
      window.applyI18n(lang);
      setSettingsDirty(settingsDirty);
      byId("btn-toggle-token").textContent = window.t(tokenVisible ? "btn_hide" : "btn_show");
      updatePauseLogsButton();
      refreshSnippetPreview();
      if (state && state.tool_counts_by_group) {
        TOOL_GROUPS.forEach((group) => {
          const el = document.querySelector(`[data-group-count="${group}"]`);
          if (el) el.textContent = window.t("tools_count_fmt", { n: state.tool_counts_by_group[group] ?? 0 });
        });
      }
      populateAuditGroupFilter();
      renderAuditTable();
      invalidateLog(logViews.live);
      invalidateLog(logViews.setup);
      lastSnapSig = "";
      keysSig = "";
      if (state && state.config) {
        try {
          // Persist ONLY the language — unsaved Settings edits are kept, not silently saved.
          const cfg = JSON.parse(JSON.stringify(state.config));
          cfg.language = lang;
          renderStatus(await invoke("save_settings", { config: cfg }));
        } catch (err) {
          showToast(String(err), true);
        }
      }
    };
    byId("lang-en").addEventListener("click", () => switchLang("en"));
    byId("lang-ru").addEventListener("click", () => switchLang("ru"));
    byId("btn-shortcuts").addEventListener("click", () => {
      const dlg = byId("shortcuts-dialog");
      if (dlg && typeof dlg.showModal === "function" && !dlg.open) dlg.showModal();
    });

    byId("btn-theme-toggle").addEventListener("click", async () => {
      const next = currentTheme === "dark" ? "light" : "dark";
      applyTheme(next);
      try {
        await invoke("set_theme", { theme: next });
        if (state && state.config) state.config.theme = next;
      } catch (err) {
        showToast(String(err), true);
      }
    });

    byId("btn-toggle-notes").addEventListener("click", () => byId("update-notes").classList.toggle("hidden"));
    byId("btn-install-update").addEventListener("click", installUpdateAction);
    byId("btn-open-update").addEventListener("click", () => { if (latestReleaseUrl) invoke("open_url", { url: latestReleaseUrl }); });
    byId("btn-dismiss-update").addEventListener("click", () => byId("update-banner").classList.add("hidden"));

    document.querySelectorAll("[data-mode]").forEach((btn) => {
      btn.addEventListener("click", async () => {
        selectedMode = btn.dataset.mode;
        updateModeButtons();
        try {
          const snap = await invoke("set_mode", { mode: selectedMode });
          if (!settingsDirty) byId("cfg-mode").value = selectedMode;
          renderStatus(snap);
        } catch (err) {
          showToast(String(err), true);
        }
      });
    });

    const setAuth = async (enabled) => {
      if (!enabled && selectedMode !== "local") {
        const ok = await confirmDialog(window.t("confirm_auth_off_public"), { danger: true, okLabel: window.t("btn_disable_auth") });
        if (!ok) return;
      }
      try {
        const snap = await invoke("set_auth_enabled", { enabled });
        if (settingsDirty) byId("cfg-auth-enabled").checked = enabled; // keep other unsaved edits
        renderStatus(snap);
        showToast(window.t(enabled ? "toast_auth_on" : "toast_auth_off"));
      } catch (err) {
        showToast(String(err), true);
      }
    };
    byId("btn-auth-on").addEventListener("click", () => setAuth(true));
    byId("btn-auth-off").addEventListener("click", () => setAuth(false));

    const setRo = async (enabled) => {
      try {
        const snap = await invoke("set_read_only", { enabled });
        if (settingsDirty) byId("cfg-read-only").checked = enabled; // keep other unsaved edits
        renderStatus(snap);
        showToast(window.t(enabled ? "toast_ro_on" : "toast_ro_off"));
      } catch (err) {
        showToast(String(err), true);
      }
    };
    byId("btn-ro-off").addEventListener("click", () => setRo(false));
    byId("btn-ro-on").addEventListener("click", () => setRo(true));

    // Auth Style Selector (both Dashboard Studio & Auth tab)
    document.querySelectorAll("[data-auth-style]").forEach((el) => {
      el.addEventListener("click", async () => {
        try {
          const snap = await invoke("set_auth_style", { style: el.dataset.authStyle });
          renderStatus(snap);
        } catch (err) {
          showToast(String(err), true);
        }
      });
    });

    byId("btn-save-auth-opts").addEventListener("click", async () => {
      try {
        const allowQueryToken = byId("auth-allow-query").checked;
        const customAuthHeader = byId("auth-custom-header").value.trim();
        const snap = await invoke("set_auth_options", { allowQueryToken, customAuthHeader });
        authOptsHydrated = false;
        renderStatus(snap);
        showToast(window.t("toast_auth_opts_saved"));
      } catch (err) {
        showToast(String(err), true);
      }
    });

    byId("btn-create-key").addEventListener("click", async () => {
      const name = byId("new-key-name").value.trim();
      if (!name) {
        showToast(window.t("toast_enter_key_name"), true);
        return;
      }
      const readOnly = byId("new-key-scope").value === "readonly";
      try {
        const snap = await invoke("create_api_key", { name, readOnly });
        byId("new-key-name").value = "";
        renderStatus(snap);
        showToast(window.t("toast_key_created"));
      } catch (err) {
        showToast(String(err), true);
      }
    });

    byId("btn-start-stop").addEventListener("click", toggleServerAction);
    byId("btn-dock-power").addEventListener("click", toggleServerAction);
    byId("btn-restart").addEventListener("click", restartServerAction);
    byId("btn-quit").addEventListener("click", () => invoke("quit_app"));
    byId("btn-exposure-fix").addEventListener("click", () => setAuth(true));
    byId("btn-hero-copy-mcp").addEventListener("click", (e) => {
      if (state && state.snippets && state.snippets.mcp_url) {
        copyText(state.snippets.mcp_url, window.t("toast_copied_mcp"), e.currentTarget);
      }
    });
    byId("btn-hero-logs").addEventListener("click", () => {
      switchTab("logs");
      activateLogsSubtab("live");
    });
    byId("btn-save-settings-bar").addEventListener("click", saveSettingsAction);
    byId("btn-discard-settings").addEventListener("click", () => {
      setSettingsDirty(false);
      document.querySelectorAll("#tab-settings .is-invalid").forEach(clearFieldError);
      formSig = "";
      if (state) populateSettingsForm(state.config, state.tool_counts_by_group || {});
    });

    byId("btn-copy-url").addEventListener("click", (e) => copyText(byId("public-url-input").value, null, e.currentTarget));
    byId("btn-copy-mcp").addEventListener("click", (e) => { if (state && state.snippets) copyText(state.snippets.mcp_url, window.t("toast_copied_mcp"), e.currentTarget); });
    byId("btn-copy-sse").addEventListener("click", (e) => { if (state && state.snippets) copyText(state.snippets.sse_url, window.t("toast_copied_sse"), e.currentTarget); });

    byId("btn-check-health").addEventListener("click", async () => {
      const out = byId("health-result");
      try {
        const res = await invoke("check_local_health");
        out.textContent = window.t("health_ok_fmt", { v: res.version || "?", t: res.tools_enabled ?? 0, a: window.t(res.auth_enabled ? "health_auth_on" : "health_auth_off") });
      } catch (err) {
        out.textContent = window.t("health_err_fmt", { e: String(err) });
      }
    });
    byId("btn-check-external").addEventListener("click", async () => {
      const out = byId("health-result");
      const btn = byId("btn-check-external");
      btn.disabled = true;
      try {
        const res = await invoke("check_external_health");
        out.textContent = window.t("ext_health_ok_fmt", {
          s: res.status || 200,
          m: res.via_doh ? window.t("ext_health_doh", { ip: res.resolved_ip || "?" }) : window.t("ext_health_dns"),
          v: (res.body && res.body.version) || "?"
        });
      } catch (err) {
        out.textContent = window.t("ext_health_err_fmt", { e: String(err) });
      } finally {
        btn.disabled = false;
      }
    });

    byId("btn-toggle-token").addEventListener("click", () => {
      tokenVisible = !tokenVisible;
      byId("token-input").type = tokenVisible ? "text" : "password";
      byId("btn-toggle-token").textContent = window.t(tokenVisible ? "btn_hide" : "btn_show");
      refreshSnippetPreview();
    });
    byId("btn-copy-token").addEventListener("click", (e) => copyText(byId("token-input").value, null, e.currentTarget));
    byId("btn-regen-token").addEventListener("click", async () => {
      const ok = await confirmDialog(window.t("confirm_regen"), { danger: true, okLabel: window.t("btn_regen") });
      if (!ok) return;
      try {
        renderStatus(await invoke("regenerate_auth_token"));
        showToast(window.t("toast_token_regen"));
      } catch (err) {
        showToast(String(err), true);
      }
    });

    document.querySelectorAll(".snippet-tabs .chip").forEach((chip) => {
      chip.addEventListener("click", () => {
        activeSnippet = chip.dataset.snippet;
        document.querySelectorAll(".snippet-tabs .chip").forEach((c) => {
          c.classList.toggle("active", c === chip);
          c.setAttribute("aria-selected", String(c === chip));
        });
        refreshSnippetPreview();
      });
    });
    byId("btn-copy-snippet").addEventListener("click", (e) => {
      if (state) copyText(buildSnippetText(state, activeSnippet, false), null, e.currentTarget);
    });

    // Setup Wizard
    byId("btn-refresh-env").addEventListener("click", refreshStatus);
    const runInstallCf = async (btn) => {
      btn.disabled = true;
      try {
        const path = await invoke("install_cloudflared_cmd");
        showToast(window.t("toast_cf_ready", { p: path }));
        await refreshStatus();
      } catch (err) {
        showToast(String(err), true);
      } finally {
        btn.disabled = false;
      }
    };
    byId("btn-install-cf").addEventListener("click", () => runInstallCf(byId("btn-install-cf")));
    byId("btn-recheck-cf").addEventListener("click", () => runInstallCf(byId("btn-recheck-cf")));
    byId("btn-run-wizard").addEventListener("click", async () => {
      const hostname = byId("wiz-hostname").value.trim();
      const tunnelName = byId("wiz-tunnel-name").value.trim() || "universal-os-mcp";
      const region = byId("wiz-region").value || "";
      if (!hostname) { showToast(window.t("toast_enter_host"), true); return; }
      const btn = byId("btn-run-wizard");
      btn.disabled = true;
      wizardRunning = true;
      wizardActiveStep = 1;
      wizardStepError = 0;
      updateWizardStepper(state);
      try {
        const snap = await invoke("setup_custom_domain_cmd", { hostname, tunnelName, region });
        wizardRunning = false;
        wizardActiveStep = 0;
        wizardStepError = 0;
        selectedMode = "custom";
        if (settingsDirty) {
          byId("cfg-hostname").value = hostname;
          byId("cfg-tunnel-name").value = tunnelName;
          byId("cfg-mode").value = "custom";
        }
        renderStatus(snap);
        showToast(window.t("toast_custom_ready"));
      } catch (err) {
        wizardRunning = false;
        wizardStepError = wizardActiveStep || 1;
        updateWizardStepper(state);
        showToast(String(err), true);
      } finally {
        btn.disabled = false;
      }
    });
    byId("btn-clear-setup-log").addEventListener("click", () => {
      rawSetupEntries = [];
      wizardStepError = 0;
      updateWizardStepper(state);
      invalidateLog(logViews.setup);
    });

    // Logs & Audit
    byId("subtab-live-btn").addEventListener("click", () => activateLogsSubtab("live"));
    byId("subtab-audit-btn").addEventListener("click", () => activateLogsSubtab("audit"));
    byId("btn-pause-logs").addEventListener("click", () => {
      logsPaused = !logsPaused;
      if (!logsPaused) {
        pausedMissed = 0;
        invalidateLog(logViews.live);
      }
      updatePauseLogsButton();
    });
    document.querySelectorAll("#subtab-audit th.th-sortable").forEach((th) => {
      const toggleSort = () => {
        const key = th.dataset.sort;
        if (auditSort.key === key) auditSort.dir = auditSort.dir === "asc" ? "desc" : "asc";
        else auditSort = { key, dir: key === "tool" ? "asc" : "desc" };
        renderAuditTable();
      };
      th.addEventListener("click", toggleSort);
      th.addEventListener("keydown", (e) => {
        if (e.key === "Enter" || e.key === " ") { e.preventDefault(); toggleSort(); }
      });
    });
    byId("chk-raw-logs").addEventListener("change", (e) => { showRawLogs = Boolean(e.target.checked); invalidateLog(logViews.live); });
    byId("log-search").addEventListener("input", (e) => { logSearchQuery = e.target.value || ""; invalidateLog(logViews.live); });
    byId("audit-search").addEventListener("input", (e) => { auditSearchQuery = e.target.value || ""; renderAuditTable(); });
    byId("audit-group").addEventListener("change", (e) => { auditGroupFilter = e.target.value || ""; renderAuditTable(); });
    byId("audit-errors-only").addEventListener("change", (e) => { auditErrorsOnly = Boolean(e.target.checked); renderAuditTable(); });
    byId("btn-copy-logs").addEventListener("click", (e) => copyText(logViews.live.lines.join("\n"), null, e.currentTarget));
    byId("btn-clear-logs").addEventListener("click", () => { rawLogEntries = []; invalidateLog(logViews.live); });
    byId("btn-refresh-audit").addEventListener("click", refreshAudit);

    const exportAudit = async (format) => {
      try {
        showToast(window.t("toast_exported_fmt", { p: await invoke("export_audit_log", { format }) }));
      } catch (err) {
        showToast(String(err), true);
      }
    };
    byId("btn-export-audit-json").addEventListener("click", () => exportAudit("json"));
    byId("btn-export-audit-csv").addEventListener("click", () => exportAudit("csv"));

    byId("wiz-region").addEventListener("change", (e) => { byId("cfg-region").value = e.target.value; setSettingsDirty(true); });
    byId("cfg-region").addEventListener("change", (e) => { byId("wiz-region").value = e.target.value; setSettingsDirty(true); });

    document.querySelectorAll(".preset-btn").forEach((btn) => {
      btn.addEventListener("click", () => {
        const enabledSet = new Set(TOOL_PRESETS[btn.dataset.preset] || TOOL_GROUPS);
        TOOL_GROUPS.forEach((group) => {
          const cb = byId("grp-" + group);
          if (cb) {
            cb.checked = enabledSet.has(group);
            const tile = cb.closest(".group-tile");
            if (tile) tile.classList.toggle("is-enabled", cb.checked);
          }
        });
        setSettingsDirty(true);
      });
    });

    byId("cfg-autostart").addEventListener("change", async (e) => {
      try {
        renderStatus(await invoke("set_autostart_cmd", { enabled: Boolean(e.target.checked), minimized: byId("cfg-start-minimized").checked }));
      } catch (err) {
        e.target.checked = !e.target.checked;
        showToast(String(err), true);
      }
    });

    document.querySelectorAll("#tab-settings input, #tab-settings select").forEach((el) => {
      if (el.id === "cfg-autostart") return;
      el.addEventListener("change", () => { clearFieldError(el); setSettingsDirty(true); });
      // Mark dirty while typing too, so a status refresh can never overwrite the field.
      if (el.tagName === "INPUT" && el.type !== "checkbox") {
        el.addEventListener("input", () => { clearFieldError(el); setSettingsDirty(true); });
      }
    });
    byId("btn-check-updates").addEventListener("click", () => checkForUpdates(false));
    byId("btn-save-settings").addEventListener("click", saveSettingsAction);
    byId("btn-open-data-dir").addEventListener("click", () => invoke("open_data_dir"));

    const TAB_ORDER = ["dashboard", "auth", "setup", "logs", "settings"];
    document.addEventListener("keydown", (e) => {
      const confirmDlg = byId("confirm-dialog");
      const scDlg = byId("shortcuts-dialog");
      if ((confirmDlg && confirmDlg.open) || (scDlg && scDlg.open)) return;

      const tag = (document.activeElement && document.activeElement.tagName) || "";
      const inField = tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT";
      if (!e.ctrlKey && !e.metaKey && !e.altKey && e.key === "?" && !inField) {
        e.preventDefault();
        if (scDlg && typeof scDlg.showModal === "function") scDlg.showModal();
        return;
      }

      if (!(e.ctrlKey || e.metaKey) || e.altKey) return;
      const key = (e.key || "").toLowerCase();
      if (key.length === 1 && key >= "1" && key <= "5") {
        e.preventDefault();
        switchTab(TAB_ORDER[Number(key) - 1]);
      } else if (key === "enter") {
        e.preventDefault();
        toggleServerAction();
      } else if (key === "s" && byId("tab-settings").classList.contains("active")) {
        e.preventDefault();
        saveSettingsAction();
      } else if (key === "f" && byId("tab-logs").classList.contains("active")) {
        e.preventDefault();
        const target = byId(!byId("subtab-audit").classList.contains("hidden") ? "audit-search" : "log-search");
        if (target) { target.focus(); target.select(); }
      }
    });
  }

  async function init() {
    wireEvents();

    await listen("tunnel-event", (event) => {
      const payload = event.payload;
      if (!payload) return;
      if (payload.kind === "log" && payload.data) pushLiveEntry(payload.data);
      else if (payload.kind === "status") scheduleRefresh();
    });
    await listen("app-log", (e) => { if (e.payload) pushLiveEntry(e.payload); });
    await listen("setup-log", (e) => { if (e.payload) pushSetupEntry(e.payload); });
    await listen("status-updated", (e) => { if (e.payload) renderStatus(e.payload); else refreshStatus(); });
    await listen("update-progress", (e) => {
      const p = e.payload;
      if (!p) return;
      byId("update-progress-wrap").classList.remove("hidden");
      byId("update-progress-fill").style.width = `${Math.max(0, Math.min(100, p.percent || 0))}%`;
      byId("update-progress-label").textContent = p.message || p.stage || "";
    });

    try {
      const snap = await invoke("get_status");
      window.applyI18n((snap.config && snap.config.language) || "en");
      applyTheme((snap.config && snap.config.theme) || "dark");
      renderStatus(snap);
      if (!snap.config || snap.config.auto_check_updates !== false) {
        setTimeout(() => checkForUpdates(true), 4000);
      }
    } catch (err) {
      window.applyI18n("en");
      showToast(String(err), true);
    }
    document.querySelectorAll(".snippet-tabs .chip").forEach((c) => {
      c.setAttribute("role", "tab");
      c.setAttribute("aria-selected", String(c.classList.contains("active")));
    });
    switchTab("dashboard");
    await refreshLogs();

    // Hidden / minimised to tray: stop timers and freeze CSS animations.
    document.addEventListener("visibilitychange", () => {
      document.body.classList.toggle("is-hidden", document.hidden);
      if (document.hidden) {
        stopTimers();
        return;
      }
      startTimers();
      refreshStatus();
      scheduleLogRender(logViews.live);
      scheduleLogRender(logViews.setup);
    });
    document.body.classList.toggle("is-hidden", document.hidden);
    if (!document.hidden) startTimers();
  }

  document.addEventListener("DOMContentLoaded", init);
})();
