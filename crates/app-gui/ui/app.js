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

  let state = null;
  let selectedMode = "quick";
  let activeSnippet = "plain_text";
  let tokenVisible = false;
  let rawLogEntries = [];
  let rawSetupEntries = [];
  let rawAuditRows = [];
  let showRawLogs = false;
  let logSearchQuery = "";
  let auditSearchQuery = "";
  let auditGroupFilter = "";
  let auditErrorsOnly = false;
  let latestReleaseUrl = "";
  let settingsDirty = false;
  let toastTimer = null;

  const byId = (id) => document.getElementById(id);

  function showToast(msg, isError) {
    const el = byId("toast");
    el.textContent = msg;
    el.style.borderLeftColor = isError ? "var(--red)" : "var(--accent)";
    el.classList.remove("hidden");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.add("hidden"), 3000);
  }

  async function copyText(text, customToast) {
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      showToast(customToast || window.t("toast_copied"));
      return;
    } catch (_) {
      // Fallback for WebView contexts without clipboard API permissions.
    }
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
    } finally {
      document.body.removeChild(ta);
    }
  }

  function buildSnippetText(snap, key, masked) {
    if (!snap || !snap.snippets) return "";
    const tok = snap.auth_token || "";
    if (key === "plain_text") {
      const mcpUrl = snap.snippets.mcp_url || "";
      const sseUrl = snap.snippets.sse_url || "";
      const lines = [
        `${window.t("snip_plain_mcp")}: ${mcpUrl}`,
        `${window.t("snip_plain_sse")}: ${sseUrl}`,
        `${window.t("snip_plain_auth")}: ${window.t(snap.auth_enabled ? "snip_plain_auth_token" : "snip_plain_auth_open")}`
      ];
      if (snap.auth_enabled && tok) {
        const displayTok = masked ? "••••••••••••••••" : tok;
        lines.push(`${window.t("snip_plain_token")}: ${displayTok}`);
      }
      return lines.join("\n");
    }
    let raw = snap.snippets[key] || "";
    if (masked && snap.auth_enabled && tok) {
      raw = raw.split(tok).join("••••••••••••••••");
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

  function humanizeSource(source) {
    if (window.CURRENT_LANG !== "ru") return source;
    const map = {
      server: "Сервер",
      supervisor: "Туннель",
      tunnel: "Туннель",
      cloudflared: "Cloudflare",
      setup: "Настройка",
      security: "Безопасность",
      app: "Приложение",
      tray: "Трей"
    };
    return map[(source || "").toLowerCase()] || source;
  }

  function humanizeLogEntry(entry) {
    const isRu = window.CURRENT_LANG === "ru";
    const src = (entry.source || "").toLowerCase();
    const raw = String(entry.line || "").trim();
    const lower = raw.toLowerCase();
    const sourceLabel = humanizeSource(entry.source || "app");

    if (!raw) return { visible: false, sourceLabel, text: "" };

    // Always surface important cloudflared events in clean mode; hide noisy technical boilerplate.
    if (src === "cloudflared") {
      const urlMatch = raw.match(/https:\/\/[a-z0-9-]+\.trycloudflare\.com/i);
      if (urlMatch) {
        return {
          visible: true,
          sourceLabel,
          text: isRu
            ? `Публичная ссылка готова: ${urlMatch[0]}`
            : `Public tunnel URL ready: ${urlMatch[0]}`
        };
      }
      if (lower.includes("registered tunnel connection")) {
        return {
          visible: true,
          sourceLabel,
          text: isRu
            ? "Соединение с Cloudflare установлено — туннель работает."
            : "Cloudflare tunnel connection registered and active."
        };
      }
      if (
        lower.includes("127.0.0.1:7844") ||
        lower.includes("allow outbound") ||
        lower.includes("port 7844")
      ) {
        return {
          visible: true,
          sourceLabel,
          text: isRu
            ? "Не удалось подключиться к серверу Cloudflare (порт 7844 / DNS). Откройте «Настройки» → «Регион Cloudflare» → выберите «US» и перезапустите сервер."
            : "Could not reach Cloudflare edge (port 7844 / DNS). Open Settings → Cloudflare Region → select US and restart."
        };
      }
      if (
        lower.includes("failed") ||
        lower.includes(" err ") ||
        lower.includes("error=") ||
        lower.includes("error:") ||
        lower.includes("unauthorized") ||
        lower.includes("cannot ")
      ) {
        if (lower.includes("cannot determine default origin")) {
          return { visible: false, sourceLabel, text: raw };
        }
        return {
          visible: true,
          sourceLabel,
          text: isRu ? `Ошибка Cloudflare: ${raw}` : raw
        };
      }
      // Hide technical startup banners / ASCII boxes / verbose INF lines unless user toggles raw logs.
      return { visible: false, sourceLabel, text: raw };
    }

    if (!isRu) {
      return { visible: true, sourceLabel, text: raw };
    }

    // Translate backend/supervisor/wizard English messages into plain Russian.
    let m;
    if ((m = raw.match(/^Starting cloudflared \((quick|custom) mode\): (.+)$/i))) {
      const modeName = m[1].toLowerCase() === "custom" ? "свой домен" : "быстрый туннель";
      return {
        visible: true,
        sourceLabel,
        text: `Запускаем cloudflared (${modeName})...`
      };
    }
    if (lower.includes("waiting for cloudflare edge connection")) {
      const u = raw.match(/https:\/\/[a-z0-9-]+\.trycloudflare\.com/i);
      return {
        visible: true,
        sourceLabel,
        text: u
          ? `Получена ссылка ${u[0]} — ждём подключения к Cloudflare edge...`
          : "Получена ссылка Quick Tunnel — ждём подключения к Cloudflare edge..."
      };
    }
    if (lower.includes("auto region blocked on port 7844")) {
      return {
        visible: true,
        sourceLabel,
        text: "Регион Auto заблокирован на порту 7844 — автоматически переключаемся на US..."
      };
    }
    if (lower.startsWith("stopping cloudflared")) {
      return { visible: true, sourceLabel, text: "Останавливаем туннель Cloudflare..." };
    }
    if (lower.includes("cloudflared.exe not found")) {
      return {
        visible: true,
        sourceLabel,
        text: "Не найден cloudflared.exe. Откройте «Мастер настройки» и нажмите «Установить cloudflared»."
      };
    }
    if ((m = raw.match(/^Reconnecting in (\d+)s \(attempt (\d+)\)/i))) {
      return {
        visible: true,
        sourceLabel,
        text: `Переподключаемся через ${m[1]} сек (попытка №${m[2]})...`
      };
    }
    if ((m = raw.match(/^cloudflared exited with status (.+)$/i))) {
      return {
        visible: true,
        sourceLabel,
        text: `Туннель завершился (код: ${m[1]}).`
      };
    }
    if ((m = raw.match(/^Warning: could not attach cloudflared PID (\d+) to Job Object:/i))) {
      return { visible: false, sourceLabel, text: raw };
    }
    if ((m = raw.match(/^cloudflared already installed: (.+)$/i))) {
      return { visible: true, sourceLabel, text: `cloudflared уже установлен: ${m[1]}` };
    }
    if (lower.includes("installing cloudflared via winget")) {
      return { visible: true, sourceLabel, text: "Устанавливаем cloudflared через winget..." };
    }
    if ((m = raw.match(/^cloudflared installed via winget: (.+)$/i))) {
      return { visible: true, sourceLabel, text: `cloudflared успешно установлен: ${m[1]}` };
    }
    if (lower.includes("falling back to direct download")) {
      return {
        visible: true,
        sourceLabel,
        text: "winget недоступен — скачиваем cloudflared напрямую по HTTPS..."
      };
    }
    if ((m = raw.match(/^Downloading cloudflared from (.+)$/i))) {
      return { visible: true, sourceLabel, text: "Скачиваем cloudflared с официального GitHub..." };
    }
    if ((m = raw.match(/^Download progress: (\d+%) \((\d+) MB\)/i))) {
      return { visible: true, sourceLabel, text: `Загрузка: ${m[1]} (${m[2]} МБ)` };
    }
    if ((m = raw.match(/^cloudflared downloaded to (.+)$/i))) {
      return { visible: true, sourceLabel, text: `cloudflared скачан в ${m[1]}` };
    }
    if (lower.includes("[1/4] opening browser")) {
      return {
        visible: true,
        sourceLabel,
        text: "[1/4] Открываем браузер для входа в Cloudflare..."
      };
    }
    if (lower.includes("[1/4] cert.pem already exists")) {
      return {
        visible: true,
        sourceLabel,
        text: "[1/4] Авторизация Cloudflare уже выполнена (cert.pem найден)."
      };
    }
    if ((m = raw.match(/^\[2\/4\] Checking tunnel '(.+)'/i))) {
      return { visible: true, sourceLabel, text: `[2/4] Проверяем туннель «${m[1]}»...` };
    }
    if ((m = raw.match(/^Creating tunnel '(.+)'/i))) {
      return { visible: true, sourceLabel, text: `Создаём туннель «${m[1]}»...` };
    }
    if (lower.includes("[3/4] fetching connector token")) {
      return {
        visible: true,
        sourceLabel,
        text: "[3/4] Получаем токен туннеля и настраиваем DNS..."
      };
    }
    if ((m = raw.match(/^DNS route configured for (.+)\.$/i))) {
      return { visible: true, sourceLabel, text: `DNS-запись настроена для ${m[1]}.` };
    }
    if (lower.startsWith("dns route notice:")) {
      return {
        visible: true,
        sourceLabel,
        text: "DNS-запись уже существует или требует проверки в панели Cloudflare."
      };
    }
    if (lower.includes("[4/4] writing local cloudflare ingress")) {
      return { visible: true, sourceLabel, text: "[4/4] Сохраняем конфиг config.yml..." };
    }
    if ((m = raw.match(/^Tunnel setup complete! Config: (.+)$/i))) {
      return { visible: true, sourceLabel, text: `Готово! Туннель настроен: ${m[1]}` };
    }
    if (raw.startsWith("Missing ") && raw.includes("config.yml")) {
      return {
        visible: true,
        sourceLabel,
        text: "Не найден config.yml. Сначала настройте домен во вкладке «Мастер настройки»."
      };
    }
    if (lower.startsWith("failed to spawn cloudflared")) {
      return { visible: true, sourceLabel, text: `Не удалось запустить cloudflared: ${raw}` };
    }

    return { visible: true, sourceLabel, text: raw };
  }

  function renderLogList(entries, boxId, emptyKey, respectCleanFilter) {
    const query = respectCleanFilter ? logSearchQuery.trim().toLowerCase() : "";
    const lines = [];
    for (const entry of entries) {
      const h = humanizeLogEntry(entry);
      if (respectCleanFilter && !showRawLogs && !h.visible) continue;
      if (!h.text) continue;
      const formatted = `[${entry.ts}] [${h.sourceLabel}] ${h.text}`;
      if (query && !formatted.toLowerCase().includes(query) && !String(entry.line || "").toLowerCase().includes(query)) {
        continue;
      }
      lines.push(formatted);
    }
    const box = byId(boxId);
    if (lines.length === 0) {
      if (query && entries.length > 0) {
        box.textContent = window.t("empty_filtered");
      } else {
        box.textContent = emptyKey ? window.t(emptyKey) : "";
      }
    } else {
      box.textContent = lines.join("\n");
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
        return {
          text: window.t("status_reconnecting"),
          cls: "pill-starting",
          dot: "dot-starting",
          meta: `#${ts.attempt} (${ts.delay_secs}s)`
        };
      case "error":
        return { text: window.t("status_error"), cls: "pill-error", dot: "dot-error", meta: ts.message || window.t("status_error") };
      default:
        return { text: window.t("status_stopped"), cls: "pill-stopped", dot: "dot-stopped", meta: "—" };
    }
  }

  function updateBannerAndHints(snap) {
    const banner = byId("status-banner");
    const bannerText = byId("status-banner-text");
    const ts = snap.tunnel_status || {};

    if (!snap.http_running) {
      if (ts.state === "error") {
        banner.className = "status-banner banner-error";
        bannerText.textContent = window.t("banner_error");
      } else {
        banner.className = "status-banner banner-stopped";
        bannerText.textContent = window.t("banner_stopped");
      }
    } else if (ts.state === "starting") {
      banner.className = "status-banner banner-starting";
      bannerText.textContent = window.t("banner_starting");
    } else if (ts.state === "reconnecting") {
      banner.className = "status-banner banner-starting";
      bannerText.textContent = window.t("banner_reconnecting");
    } else if (ts.state === "error") {
      banner.className = "status-banner banner-error";
      bannerText.textContent = window.t("banner_error");
    } else if (ts.state === "running") {
      banner.className = "status-banner banner-running";
      bannerText.textContent = window.t("banner_running_tunnel");
    } else {
      banner.className = "status-banner banner-running";
      bannerText.textContent = window.t("banner_running_local");
    }

    // Mode explanation hint
    const hintKey =
      selectedMode === "custom"
        ? "hint_mode_custom"
        : selectedMode === "local"
          ? "hint_mode_local"
          : "hint_mode_quick";
    byId("mode-hint").textContent = window.t(hintKey);

    // Auth mode toggle & contextual safety hint
    const onBtn = byId("btn-auth-on");
    const offBtn = byId("btn-auth-off");
    onBtn.classList.toggle("active", Boolean(snap.auth_enabled));
    offBtn.classList.toggle("active", !snap.auth_enabled);

    const authHint = byId("auth-mode-hint");
    const isPublic = selectedMode !== "local" || ts.state === "running";
    if (snap.auth_enabled) {
      authHint.textContent = window.t("hint_auth_protected");
      authHint.className = "control-hint hint-safe";
    } else if (isPublic) {
      authHint.textContent = window.t("hint_auth_open_tunnel");
      authHint.className = "control-hint hint-warn";
    } else {
      authHint.textContent = window.t("hint_auth_open_local");
      authHint.className = "control-hint hint-safe";
    }

    // Dim token controls when No-Token mode is active
    const tokenControls = byId("token-controls");
    tokenControls.classList.toggle("token-disabled", !snap.auth_enabled);
    byId("auth-status-note").textContent = snap.auth_enabled
      ? window.t("auth_enabled_note")
      : window.t("token_disabled_note");
  }

  function renderStatus(snap) {
    state = snap;
    if (!snap) return;

    byId("version-badge").textContent = "v" + snap.version;
    byId("stat-server-val").textContent = "127.0.0.1:" + snap.http_port;

    const srvPill = byId("stat-server-sub");
    if (snap.http_running) {
      srvPill.textContent = window.t("status_running");
      srvPill.className = "stat-pill pill-running";
    } else {
      srvPill.textContent = window.t("status_stopped");
      srvPill.className = "stat-pill pill-stopped";
    }

    const tInfo = tunnelStatusDisplay(snap.tunnel_status);
    byId("stat-tunnel-val").textContent = tInfo.text;
    byId("stat-tunnel-sub").textContent = tInfo.meta;
    byId("stat-tunnel-sub").title = tInfo.meta;

    const dot = byId("sidebar-status-dot");
    dot.className = "status-dot " + (snap.http_running ? (tInfo.dot === "dot-error" ? "dot-error" : "dot-running") : tInfo.dot);

    byId("stat-tools-val").textContent = `${snap.tools_enabled} / ${snap.tools_total}`;
    byId("stat-tools-sub").textContent = snap.config && snap.config.read_only_mode
      ? window.t("stat_tools_ro_fmt")
      : window.t("stat_tools_short");
    byId("stat-vision-val").textContent = String(snap.vision_items);
    byId("stat-vision-sub").textContent = formatBytes(snap.vision_used_bytes);

    byId("public-url-input").value = snap.public_url || snap.local_url || "";
    byId("token-input").value = snap.auth_token || "";

    const startBtn = byId("btn-start-stop");
    if (snap.http_running) {
      startBtn.textContent = window.t("btn_stop");
      startBtn.classList.add("is-stop");
    } else {
      startBtn.textContent = window.t("btn_start");
      startBtn.classList.remove("is-stop");
    }

    refreshSnippetPreview();

    setBadge("env-cf-badge", snap.cloudflared_installed, window.t("env_ok"), window.t("env_missing"));
    setBadge("env-cert-badge", snap.cf_cert_exists, window.t("env_logged_in"), window.t("env_not_logged_in"));
    setBadge("env-cfg-badge", snap.cf_config_exists, window.t("env_configured"), window.t("env_not_configured"));
    setBadge("env-admin-badge", snap.is_elevated, window.t("env_yes"), window.t("env_no"));
    byId("env-cf-path").textContent = snap.cloudflared_path || "";
    byId("cf-ready-row").classList.toggle("hidden", !snap.cloudflared_installed);
    byId("cf-install-row").classList.toggle("hidden", Boolean(snap.cloudflared_installed));
    byId("data-dir-path").textContent = snap.app_data_dir ? snap.app_data_dir : "";

    if (!settingsDirty) {
      populateSettingsForm(snap.config, snap.tool_counts_by_group || {});
      if (snap.config.mode === "custom" || snap.config.mode === "quick") {
        if (selectedMode !== "local") selectedMode = snap.config.mode;
      }
      updateModeButtons();
    }

    updateBannerAndHints(snap);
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
    if (state) updateBannerAndHints(state);
  }

  function populateSettingsForm(cfg, counts) {
    byId("cfg-port").value = cfg.port;
    byId("cfg-mode").value = cfg.mode;
    byId("cfg-protocol").value = cfg.cf_protocol;
    byId("cfg-region").value = cfg.cf_region ?? "us";
    byId("cfg-hostname").value = cfg.hostname || "";
    byId("cfg-tunnel-name").value = cfg.tunnel_name || "universal-os-mcp";
    byId("cfg-auth-enabled").checked = Boolean(cfg.auth_enabled);
    byId("cfg-read-only").checked = Boolean(cfg.read_only_mode);
    byId("cfg-auto-restart").checked = Boolean(cfg.auto_restart);
    byId("cfg-auto-start-server").checked = Boolean(cfg.auto_start_server);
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
      const label = document.createElement("label");
      label.className = "group-tile";

      const info = document.createElement("div");
      info.className = "group-tile-info";

      const name = document.createElement("span");
      name.className = "group-tile-name";
      name.textContent = window.t("group_" + group);

      const count = document.createElement("span");
      count.className = "group-tile-count";
      count.textContent = window.t("tools_count_fmt", { n: counts[group] ?? 0 });

      info.appendChild(name);
      info.appendChild(count);

      const cb = document.createElement("input");
      cb.type = "checkbox";
      cb.id = "grp-" + group;
      cb.checked = cfg.enabled_groups ? Boolean(cfg.enabled_groups[group]) : true;
      cb.addEventListener("change", () => { settingsDirty = true; });

      label.appendChild(info);
      label.appendChild(cb);
      grid.appendChild(label);
    });
  }

  function readSettingsForm() {
    const base = state ? JSON.parse(JSON.stringify(state.config)) : {};
    base.language = window.CURRENT_LANG;
    base.port = parseInt(byId("cfg-port").value, 10) || 8000;
    base.mode = byId("cfg-mode").value === "custom" ? "custom" : "quick";
    base.cf_protocol = byId("cfg-protocol").value || "http2";
    base.cf_region = byId("cfg-region").value;
    base.hostname = byId("cfg-hostname").value.trim();
    base.tunnel_name = byId("cfg-tunnel-name").value.trim() || "universal-os-mcp";
    base.auth_enabled = byId("cfg-auth-enabled").checked;
    base.read_only_mode = byId("cfg-read-only").checked;
    base.auto_restart = byId("cfg-auto-restart").checked;
    base.auto_start_server = byId("cfg-auto-start-server").checked;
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
      const snap = await invoke("get_status");
      renderStatus(snap);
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
    rawAuditRows.forEach((r) => {
      if (r.group_name) groups.add(r.group_name);
    });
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
      if (q) {
        const hay = `${r.tool_name || ""} ${r.group_name || ""} ${r.summary || ""}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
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

      const tdTs = document.createElement("td");
      tdTs.className = "mono";
      tdTs.textContent = (r.ts || "").slice(11, 19) || r.ts;

      const tdTool = document.createElement("td");
      tdTool.className = "mono";
      tdTool.textContent = r.tool_name;

      const tdGroup = document.createElement("td");
      tdGroup.textContent = r.group_name;

      const tdMs = document.createElement("td");
      tdMs.className = "mono";
      tdMs.textContent = String(r.duration_ms);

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
        latestReleaseUrl = res.release_url || "";
        byId("update-banner-text").textContent = window.t("update_available_fmt", { v: res.latest_version });
        byId("update-banner").classList.remove("hidden");
      } else if (!silent && res) {
        showToast(window.t("update_up_to_date", { v: res.current_version }));
      }
    } catch (err) {
      if (!silent) showToast(window.t("update_check_err", { e: String(err) }), true);
    }
  }

  async function setAuthMode(enabled) {
    try {
      const snap = await invoke("set_auth_enabled", { enabled });
      settingsDirty = false;
      renderStatus(snap);
      showToast(window.t(enabled ? "toast_auth_on" : "toast_auth_off"));
      await refreshLogs();
    } catch (err) {
      showToast(String(err), true);
    }
  }

  async function startServerAction() {
    const startTunnel = selectedMode !== "local";
    const modeOverride = selectedMode === "local" ? null : selectedMode;
    try {
      byId("btn-start-stop").disabled = true;
      const snap = await invoke("start_server", { startTunnel, modeOverride });
      renderStatus(snap);
      showToast(window.t("toast_started"));
    } catch (err) {
      showToast(String(err), true);
      await refreshStatus();
    } finally {
      byId("btn-start-stop").disabled = false;
    }
  }

  async function stopServerAction() {
    try {
      byId("btn-start-stop").disabled = true;
      const snap = await invoke("stop_server");
      renderStatus(snap);
      showToast(window.t("toast_stopped"));
    } catch (err) {
      showToast(String(err), true);
    } finally {
      byId("btn-start-stop").disabled = false;
    }
  }

  function wireEvents() {
    // Sidebar tabs
    document.querySelectorAll(".nav-btn").forEach((btn) => {
      btn.addEventListener("click", () => {
        const tab = btn.dataset.tab;
        document.querySelectorAll(".nav-btn").forEach((b) => b.classList.toggle("active", b === btn));
        document.querySelectorAll(".tab-panel").forEach((p) => p.classList.toggle("active", p.id === "tab-" + tab));
        if (tab === "logs") {
          refreshLogs();
          refreshAudit();
        } else if (tab === "setup") {
          refreshStatus();
        }
      });
    });

    // Language switch
    const switchLang = async (lang) => {
      window.applyI18n(lang);
      populateAuditGroupFilter();
      renderAuditTable();
      renderLogList(rawLogEntries, "live-log-box", "empty_logs", true);
      renderLogList(rawSetupEntries, "setup-log", null, false);
      if (state) {
        const cfg = readSettingsForm();
        cfg.language = lang;
        const snap = await invoke("save_settings", { config: cfg });
        settingsDirty = false;
        renderStatus(snap);
      }
    };
    byId("lang-en").addEventListener("click", () => switchLang("en"));
    byId("lang-ru").addEventListener("click", () => switchLang("ru"));

    // Mode bar
    document.querySelectorAll("[data-mode]").forEach((btn) => {
      btn.addEventListener("click", () => {
        selectedMode = btn.dataset.mode;
        updateModeButtons();
      });
    });

    // 1-click Auth toggle
    byId("btn-auth-on").addEventListener("click", () => setAuthMode(true));
    byId("btn-auth-off").addEventListener("click", () => setAuthMode(false));

    // Start / Stop / Restart / Quit
    byId("btn-start-stop").addEventListener("click", () => {
      if (state && state.http_running) stopServerAction();
      else startServerAction();
    });
    byId("btn-restart").addEventListener("click", async () => {
      await stopServerAction();
      await startServerAction();
    });
    byId("btn-quit").addEventListener("click", () => invoke("quit_app"));

    // URL & Health & Token
    byId("btn-copy-url").addEventListener("click", () => copyText(byId("public-url-input").value));
    byId("btn-copy-mcp").addEventListener("click", () => {
      if (state && state.snippets) copyText(state.snippets.mcp_url, window.t("toast_copied_mcp"));
    });
    byId("btn-copy-sse").addEventListener("click", () => {
      if (state && state.snippets) copyText(state.snippets.sse_url, window.t("toast_copied_sse"));
    });
    byId("btn-check-health").addEventListener("click", async () => {
      const out = byId("health-result");
      try {
        const res = await invoke("check_local_health");
        out.textContent = window.t("health_ok_fmt", {
          v: res.version || "?",
          t: res.tools_enabled ?? 0,
          a: window.t(res.auth_enabled ? "health_auth_on" : "health_auth_off")
        });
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
        const modeTxt = res.via_doh
          ? window.t("ext_health_doh", { ip: res.resolved_ip || "?" })
          : window.t("ext_health_dns");
        out.textContent = window.t("ext_health_ok_fmt", {
          s: res.status || 200,
          m: modeTxt,
          v: (res.body && res.body.version) || "?"
        });
      } catch (err) {
        out.textContent = window.t("ext_health_err_fmt", { e: String(err) });
      } finally {
        btn.disabled = false;
      }
    });
    byId("btn-open-update").addEventListener("click", () => {
      if (latestReleaseUrl) invoke("open_url", { url: latestReleaseUrl });
    });
    byId("btn-toggle-token").addEventListener("click", () => {
      tokenVisible = !tokenVisible;
      byId("token-input").type = tokenVisible ? "text" : "password";
      byId("btn-toggle-token").textContent = window.t(tokenVisible ? "btn_hide" : "btn_show");
      refreshSnippetPreview();
    });
    byId("btn-copy-token").addEventListener("click", () => copyText(byId("token-input").value));
    byId("btn-regen-token").addEventListener("click", async () => {
      if (!confirm(window.t("confirm_regen"))) return;
      try {
        const snap = await invoke("regenerate_auth_token");
        renderStatus(snap);
        showToast(window.t("toast_token_regen"));
      } catch (err) {
        showToast(String(err), true);
      }
    });

    // Snippets
    document.querySelectorAll(".snippet-tabs .chip").forEach((chip) => {
      chip.addEventListener("click", () => {
        activeSnippet = chip.dataset.snippet;
        document.querySelectorAll(".snippet-tabs .chip").forEach((c) => c.classList.toggle("active", c === chip));
        refreshSnippetPreview();
      });
    });
    byId("btn-copy-snippet").addEventListener("click", () => {
      if (state) copyText(buildSnippetText(state, activeSnippet, false));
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
      if (!hostname) {
        showToast(window.t("toast_enter_host"), true);
        return;
      }
      const btn = byId("btn-run-wizard");
      btn.disabled = true;
      try {
        const snap = await invoke("setup_custom_domain_cmd", { hostname, tunnelName, region });
        settingsDirty = false;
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
      byId("setup-log").textContent = "";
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
    byId("chk-raw-logs").addEventListener("change", (e) => {
      showRawLogs = Boolean(e.target.checked);
      renderLogList(rawLogEntries, "live-log-box", "empty_logs", true);
    });
    byId("log-search").addEventListener("input", (e) => {
      logSearchQuery = e.target.value || "";
      renderLogList(rawLogEntries, "live-log-box", "empty_logs", true);
    });
    byId("audit-search").addEventListener("input", (e) => {
      auditSearchQuery = e.target.value || "";
      renderAuditTable();
    });
    byId("audit-group").addEventListener("change", (e) => {
      auditGroupFilter = e.target.value || "";
      renderAuditTable();
    });
    byId("audit-errors-only").addEventListener("change", (e) => {
      auditErrorsOnly = Boolean(e.target.checked);
      renderAuditTable();
    });
    byId("btn-copy-logs").addEventListener("click", () => copyText(byId("live-log-box").textContent));
    byId("btn-clear-logs").addEventListener("click", () => {
      rawLogEntries = [];
      renderLogList(rawLogEntries, "live-log-box", "empty_logs", true);
    });
    byId("btn-refresh-audit").addEventListener("click", refreshAudit);

    // Sync region selector between Setup Wizard and Settings
    byId("wiz-region").addEventListener("change", (e) => {
      byId("cfg-region").value = e.target.value;
      settingsDirty = true;
    });
    byId("cfg-region").addEventListener("change", (e) => {
      byId("wiz-region").value = e.target.value;
      settingsDirty = true;
    });

    // Tool-group 1-click presets
    document.querySelectorAll(".preset-btn").forEach((btn) => {
      btn.addEventListener("click", () => {
        const enabledSet = new Set(TOOL_PRESETS[btn.dataset.preset] || TOOL_GROUPS);
        TOOL_GROUPS.forEach((group) => {
          const cb = byId("grp-" + group);
          if (cb) cb.checked = enabledSet.has(group);
        });
        settingsDirty = true;
      });
    });

    // Windows sign-in autostart applies immediately via HKCU Run registry key
    byId("cfg-autostart").addEventListener("change", async (e) => {
      try {
        const snap = await invoke("set_autostart_cmd", { enabled: Boolean(e.target.checked) });
        renderStatus(snap);
      } catch (err) {
        e.target.checked = !e.target.checked;
        showToast(String(err), true);
      }
    });

    // Settings
    document.querySelectorAll("#tab-settings input, #tab-settings select").forEach((el) => {
      if (el.id === "cfg-autostart") return;
      el.addEventListener("change", () => { settingsDirty = true; });
    });
    byId("btn-check-updates").addEventListener("click", () => checkForUpdates(false));
    byId("btn-save-settings").addEventListener("click", async () => {
      try {
        const cfg = readSettingsForm();
        const snap = await invoke("save_settings", { config: cfg });
        settingsDirty = false;
        renderStatus(snap);
        showToast(window.t("toast_saved"));
      } catch (err) {
        showToast(String(err), true);
      }
    });
    byId("btn-open-data-dir").addEventListener("click", () => invoke("open_data_dir"));
  }

  async function init() {
    wireEvents();

    await listen("tunnel-event", (event) => {
      const payload = event.payload;
      if (!payload) return;
      if (payload.kind === "log" && payload.data) {
        pushLiveEntry(payload.data);
      } else if (payload.kind === "status") {
        refreshStatus();
      }
    });

    await listen("app-log", (event) => {
      if (event.payload) pushLiveEntry(event.payload);
    });

    await listen("setup-log", (event) => {
      if (event.payload) pushSetupEntry(event.payload);
    });

    await listen("status-updated", (event) => {
      if (event.payload) renderStatus(event.payload);
      else refreshStatus();
    });

    try {
      const snap = await invoke("get_status");
      window.applyI18n((snap.config && snap.config.language) || "en");
      renderStatus(snap);
    } catch (err) {
      window.applyI18n("en");
      showToast(String(err), true);
    }
    await refreshLogs();
    setTimeout(() => checkForUpdates(true), 4000);

    setInterval(() => {
      if (state && state.http_running) {
        refreshStatus();
      }
    }, 5000);
  }

  document.addEventListener("DOMContentLoaded", init);
})();
