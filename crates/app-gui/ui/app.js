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
  let auditSearchQuery = "";
  let auditGroupFilter = "";
  let auditErrorsOnly = false;
  let latestUpdateInfo = null;
  let latestReleaseUrl = "";
  let currentTheme = "dark";
  let settingsDirty = false;
  let authOptsHydrated = false;
  let toastTimer = null;

  const byId = (id) => document.getElementById(id);

  function showToast(msg, isError) {
    const el = byId("toast");
    el.textContent = msg;
    el.style.borderLeftColor = isError ? "var(--rose)" : "var(--accent)";
    el.classList.remove("hidden");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.add("hidden"), 3200);
  }

  function flashCopiedButton(btn) {
    if (!btn) return;
    const orig = btn.dataset.origLabel || btn.textContent;
    btn.dataset.origLabel = orig;
    btn.classList.add("btn-copied");
    btn.textContent = "✓";
    clearTimeout(btn._copyTimer);
    btn._copyTimer = setTimeout(() => {
      btn.classList.remove("btn-copied");
      btn.textContent = orig;
    }, 1300);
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
    document.querySelectorAll(".nav-btn").forEach((b) => b.classList.toggle("active", b.dataset.tab === tab));
    document.querySelectorAll(".tab-panel").forEach((p) => p.classList.toggle("active", p.id === "tab-" + tab));
    if (tab === "logs") {
      refreshLogs();
      refreshAudit();
    } else if (tab === "setup" || tab === "auth") {
      refreshStatus();
    }
  }

  function setSettingsDirty(dirty) {
    settingsDirty = Boolean(dirty);
    const saveBtn = byId("btn-save-settings");
    if (!saveBtn) return;
    saveBtn.classList.toggle("btn-dirty", settingsDirty);
    saveBtn.textContent = window.t(settingsDirty ? "btn_save_dirty" : "btn_save");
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
    if (h > 0) return `${h}h ${m}m`;
    if (m > 0) return `${m}m ${rem}s`;
    return `${rem}s`;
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

  function renderLogList(entries, boxId, emptyKey, respectCleanFilter) {
    const query = respectCleanFilter ? logSearchQuery.trim().toLowerCase() : "";
    const box = byId(boxId);
    const plainLines = [];
    const frag = document.createDocumentFragment();

    for (const entry of entries) {
      const h = humanizeLogEntry(entry);
      if (respectCleanFilter && !showRawLogs && !h.visible) continue;
      if (!h.text) continue;
      const formatted = `[${entry.ts}] [${h.sourceLabel}] ${h.text}`;
      if (query && !formatted.toLowerCase().includes(query) && !String(entry.line || "").toLowerCase().includes(query)) {
        continue;
      }
      plainLines.push(formatted);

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
      frag.appendChild(row);
    }

    box.dataset.plainText = plainLines.join("\n");
    box.textContent = "";
    if (plainLines.length === 0) {
      const empty = document.createElement("div");
      empty.className = "log-empty";
      empty.textContent = query && entries.length > 0 ? window.t("empty_filtered") : (emptyKey ? window.t(emptyKey) : "");
      box.appendChild(empty);
    } else {
      box.appendChild(frag);
      box.scrollTop = box.scrollHeight;
    }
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
      empty.textContent = window.t("empty_keys");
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
        if (!confirm(window.t("confirm_revoke_key", { n: k.name }))) return;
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
        heroSub.textContent = window.t("banner_error");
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
      heroSub.textContent = window.t("banner_error");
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
    byId("hero-eyebrow").textContent = `MCP ENGINE · 127.0.0.1:${snap.http_port}`;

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

    byId("btn-auth-on").classList.toggle("active", Boolean(snap.auth_enabled));
    byId("btn-auth-off").classList.toggle("active", !snap.auth_enabled);
    const authHint = byId("auth-mode-hint");
    const isPublic = selectedMode !== "local" || ts.state === "running";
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

    byId("btn-ro-on").classList.toggle("active", ro);
    byId("btn-ro-off").classList.toggle("active", !ro);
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
  }

  function setBadge(id, ok, yesText, noText) {
    const el = byId(id);
    el.textContent = ok ? yesText : noText;
    el.className = "stat-pill " + (ok ? "pill-running" : "pill-stopped");
  }

  function updateModeButtons() {
    document.querySelectorAll("[data-mode]").forEach((btn) => {
      btn.classList.toggle("active", btn.dataset.mode === selectedMode);
    });
    if (state) updateHeroAndControls(state);
  }

  function populateSettingsForm(cfg, counts) {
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
      const count = document.createElement("span");
      count.className = "group-tile-count";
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

  function readSettingsForm() {
    const base = state ? JSON.parse(JSON.stringify(state.config)) : {};
    base.language = window.CURRENT_LANG;
    base.theme = currentTheme;
    base.port = parseInt(byId("cfg-port").value, 10) || 8000;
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
    base.vision_max_memory_mb = parseInt(byId("cfg-vision-mb").value, 10) || 64;
    base.vision_ttl_secs = parseInt(byId("cfg-vision-ttl").value, 10) || 300;
    base.browser_ax_max_nodes = parseInt(byId("cfg-ax-nodes").value, 10) || 300;
    base.browser_jpeg_quality = Math.max(30, Math.min(100, parseInt(byId("cfg-jpeg-q").value, 10) || 82));
    base.browser_idle_timeout_secs = Math.max(0, parseInt(byId("cfg-idle-secs").value, 10) || 300);
    base.enabled_groups = base.enabled_groups || {};
    TOOL_GROUPS.forEach((group) => {
      const cb = byId("grp-" + group);
      base.enabled_groups[group] = cb ? cb.checked : true;
    });
    return base;
  }

  function pushLiveEntry(entry) {
    rawLogEntries.push(entry);
    if (rawLogEntries.length > 500) rawLogEntries.shift();
    renderLogList(rawLogEntries, "live-log-box", "empty_logs", true);
  }

  function pushSetupEntry(entry) {
    rawSetupEntries.push(entry);
    if (rawSetupEntries.length > 500) rawSetupEntries.shift();
    renderLogList(rawSetupEntries, "setup-log", null, false);
  }

  async function refreshStatus() {
    try {
      renderStatus(await invoke("get_status"));
    } catch (err) {
      showToast(String(err), true);
    }
  }

  async function refreshLogs() {
    try {
      const entries = await invoke("get_logs");
      rawLogEntries = Array.isArray(entries) ? entries : [];
      renderLogList(rawLogEntries, "live-log-box", "empty_logs", true);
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
      opt.textContent = g;
      sel.appendChild(opt);
    });
    sel.value = prev;
  }

  function renderAuditTable() {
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

    filtered.forEach((r) => {
      const tr = document.createElement("tr");
      const tdTs = document.createElement("td"); tdTs.className = "mono"; tdTs.textContent = (r.ts || "").slice(11, 19) || r.ts;
      const tdTool = document.createElement("td"); tdTool.className = "mono"; tdTool.textContent = r.tool_name;
      const tdGroup = document.createElement("td"); tdGroup.textContent = r.group_name;
      const tdMs = document.createElement("td"); tdMs.className = "mono"; tdMs.textContent = String(r.duration_ms);
      const tdStatus = document.createElement("td");
      const pill = document.createElement("span");
      pill.className = "stat-pill " + (r.ok ? "pill-running" : "pill-error");
      pill.textContent = window.t(r.ok ? "audit_ok" : "audit_err");
      tdStatus.appendChild(pill);
      const tdSummary = document.createElement("td"); tdSummary.className = "summary-cell"; tdSummary.textContent = r.summary;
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

  async function toggleServerAction() {
    if (state && state.http_running) {
      try {
        byId("btn-start-stop").disabled = true;
        renderStatus(await invoke("stop_server"));
        showToast(window.t("toast_stopped"));
      } catch (err) {
        showToast(String(err), true);
      } finally {
        byId("btn-start-stop").disabled = false;
      }
    } else {
      try {
        byId("btn-start-stop").disabled = true;
        renderStatus(await invoke("start_server", { startTunnel: selectedMode !== "local", modeOverride: selectedMode }));
        showToast(window.t("toast_started"));
      } catch (err) {
        showToast(String(err), true);
        await refreshStatus();
      } finally {
        byId("btn-start-stop").disabled = false;
      }
    }
  }

  async function saveSettingsAction() {
    try {
      const snap = await invoke("save_settings", { config: readSettingsForm() });
      setSettingsDirty(false);
      renderStatus(snap);
      showToast(window.t("toast_saved"));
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
      populateAuditGroupFilter();
      renderAuditTable();
      renderLogList(rawLogEntries, "live-log-box", "empty_logs", true);
      renderLogList(rawSetupEntries, "setup-log", null, false);
      if (state) {
        const cfg = readSettingsForm();
        cfg.language = lang;
        const snap = await invoke("save_settings", { config: cfg });
        setSettingsDirty(false);
        renderStatus(snap);
      }
    };
    byId("lang-en").addEventListener("click", () => switchLang("en"));
    byId("lang-ru").addEventListener("click", () => switchLang("ru"));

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
      try {
        const snap = await invoke("set_auth_enabled", { enabled });
        setSettingsDirty(false);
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
        setSettingsDirty(false);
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
    byId("btn-restart").addEventListener("click", async () => {
      if (state && state.http_running) await toggleServerAction();
      await toggleServerAction();
    });
    byId("btn-quit").addEventListener("click", () => invoke("quit_app"));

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
      if (!confirm(window.t("confirm_regen"))) return;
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
        document.querySelectorAll(".snippet-tabs .chip").forEach((c) => c.classList.toggle("active", c === chip));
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
      try {
        const snap = await invoke("setup_custom_domain_cmd", { hostname, tunnelName, region });
        setSettingsDirty(false);
        selectedMode = "custom";
        renderStatus(snap);
        showToast(window.t("toast_custom_ready"));
      } catch (err) {
        showToast(String(err), true);
      } finally {
        btn.disabled = false;
      }
    });
    byId("btn-clear-setup-log").addEventListener("click", () => {
      rawSetupEntries = [];
      renderLogList(rawSetupEntries, "setup-log", null, false);
    });

    // Logs & Audit
    byId("subtab-live-btn").addEventListener("click", () => {
      byId("subtab-live-btn").classList.add("active");
      byId("subtab-audit-btn").classList.remove("active");
      byId("subtab-live").classList.remove("hidden");
      byId("subtab-audit").classList.add("hidden");
    });
    byId("subtab-audit-btn").addEventListener("click", () => {
      byId("subtab-audit-btn").classList.add("active");
      byId("subtab-live-btn").classList.remove("active");
      byId("subtab-audit").classList.remove("hidden");
      byId("subtab-live").classList.add("hidden");
      refreshAudit();
    });
    byId("chk-raw-logs").addEventListener("change", (e) => { showRawLogs = Boolean(e.target.checked); renderLogList(rawLogEntries, "live-log-box", "empty_logs", true); });
    byId("log-search").addEventListener("input", (e) => { logSearchQuery = e.target.value || ""; renderLogList(rawLogEntries, "live-log-box", "empty_logs", true); });
    byId("audit-search").addEventListener("input", (e) => { auditSearchQuery = e.target.value || ""; renderAuditTable(); });
    byId("audit-group").addEventListener("change", (e) => { auditGroupFilter = e.target.value || ""; renderAuditTable(); });
    byId("audit-errors-only").addEventListener("change", (e) => { auditErrorsOnly = Boolean(e.target.checked); renderAuditTable(); });
    byId("btn-copy-logs").addEventListener("click", (e) => copyText(byId("live-log-box").dataset.plainText || "", null, e.currentTarget));
    byId("btn-clear-logs").addEventListener("click", () => { rawLogEntries = []; renderLogList(rawLogEntries, "live-log-box", "empty_logs", true); });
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
      el.addEventListener("change", () => setSettingsDirty(true));
    });
    byId("btn-check-updates").addEventListener("click", () => checkForUpdates(false));
    byId("btn-save-settings").addEventListener("click", saveSettingsAction);
    byId("btn-open-data-dir").addEventListener("click", () => invoke("open_data_dir"));

    document.addEventListener("keydown", (e) => {
      if (!(e.ctrlKey || e.metaKey)) return;
      const key = (e.key || "").toLowerCase();
      if (key === "s" && byId("tab-settings").classList.contains("active")) {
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
      else if (payload.kind === "status") refreshStatus();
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
    await refreshLogs();
    setInterval(() => { if (state && state.http_running) refreshStatus(); }, 5000);
  }

  document.addEventListener("DOMContentLoaded", init);
})();
