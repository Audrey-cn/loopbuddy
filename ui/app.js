(() => {
  const invoke = window.__TAURI__?.core?.invoke;
  const listen = window.__TAURI__?.event?.listen;

  const els = {
    statusDot: document.getElementById("status-dot"),
    statusLabel: document.getElementById("status-label"),
    powerToggle: document.getElementById("power-toggle"),
    baseUrl: document.getElementById("base-url"),
    apiKeyDisplay: document.getElementById("api-key-display"),
    copyUrlBtn: document.getElementById("copy-url-btn"),
    copyKeyBtn: document.getElementById("copy-key-btn"),
    toggleKeyBtn: document.getElementById("toggle-key-btn"),
    rotateKeyBtn: document.getElementById("rotate-key-btn"),
    varCn: document.getElementById("var-cn"),
    varGlobal: document.getElementById("var-global"),
    portInput: document.getElementById("port-input"),
    applyPortBtn: document.getElementById("apply-port-btn"),
    refreshBtn: document.getElementById("refresh-btn"),
    accountLine: document.getElementById("account-line"),
    quotaRemaining: document.getElementById("quota-remaining"),
    quotaTotal: document.getElementById("quota-total"),
    quotaBarFill: document.getElementById("quota-bar-fill"),
    pkgList: document.getElementById("pkg-list"),
    reqCount: document.getElementById("req-count"),
    errCount: document.getElementById("err-count"),
    modelCount: document.getElementById("model-count"),
    modelSearch: document.getElementById("model-search"),
    modelList: document.getElementById("model-list"),
    toast: document.getElementById("toast"),
    appVersion: document.getElementById("app-version"),
    checkUpdateBtn: document.getElementById("check-update-btn"),
    updateCard: document.getElementById("update-card"),
    updateTitleText: document.getElementById("update-title-text"),
    updateNotes: document.getElementById("update-notes"),
    updateBarWrap: document.getElementById("update-bar-wrap"),
    updateBarFill: document.getElementById("update-bar-fill"),
    updateStatus: document.getElementById("update-status"),
    installUpdateBtn: document.getElementById("install-update-btn"),
    updateDismissBtn: document.getElementById("update-dismiss-btn"),
  };

  let currentState = null;
  let allModels = [];
  let revealKey = false;
  let toastTimer = null;
  let updateInfo = null;
  let updateBusy = false;
  let updateDismissed = false;

  const fmtInt = (n) => Number(n).toLocaleString("en-US", { maximumFractionDigits: 0 });
  const fmt2 = (n) =>
    Number(n).toLocaleString("en-US", { minimumFractionDigits: 2, maximumFractionDigits: 2 });

  function showToast(msg) {
    els.toast.textContent = msg;
    els.toast.classList.add("visible");
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => els.toast.classList.remove("visible"), 2000);
  }

  function maskKey(key) {
    if (!key) return "--";
    if (revealKey) return key;
    if (key.length <= 12) return "••••••••";
    return `${key.slice(0, 6)}••••••${key.slice(-4)}`;
  }

  async function copyText(text, label) {
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      showToast(`已复制 ${label}`);
      return;
    } catch {
      // Fall back to native macOS pbcopy via Tauri command
    }
    try {
      await invoke("copy_to_clipboard", { text });
      showToast(`已复制 ${label}`);
    } catch {
      showToast("复制失败，请手动选中复制");
    }
  }

  function renderState(snap) {
    currentState = snap;
    els.statusDot.classList.toggle("running", Boolean(snap.running));
    els.statusLabel.textContent = snap.running
      ? `运行中 · 端口 ${snap.port}`
      : "已停止 · 打开开关启动";
    els.powerToggle.checked = Boolean(snap.running);
    els.baseUrl.textContent = snap.base_url;
    els.apiKeyDisplay.textContent = maskKey(snap.api_key);
    els.toggleKeyBtn.textContent = revealKey ? "隐藏" : "显示";

    els.varCn.classList.toggle("active", snap.variant === "cn");
    els.varGlobal.classList.toggle("active", snap.variant === "global");

    if (document.activeElement !== els.portInput) {
      els.portInput.value = String(snap.port);
    }

    els.reqCount.textContent = String(snap.metrics?.requests_total ?? 0);
    els.errCount.textContent = String(snap.metrics?.errors_total ?? 0);

    if (snap.account) {
      const shortUid = snap.account.uid ? snap.account.uid.slice(0, 8) : null;
      const name = snap.account.nickname || shortUid || "已登录";
      const tag = snap.account.is_expired ? " · Token 已过期（将自动刷新）" : "";
      els.accountLine.textContent = `${name} · ${snap.account.region.toUpperCase()}${tag}`;
      els.accountLine.classList.remove("error");
    } else {
      els.accountLine.textContent = snap.account_error || "未检测到本机 WorkBuddy 登录凭证";
      els.accountLine.classList.add("error");
    }
  }

  function renderQuota(credits) {
    if (!credits) return;
    els.pkgList.innerHTML = "";
    if (credits.unlimited) {
      els.quotaRemaining.textContent = "不限量";
      els.quotaTotal.textContent = "";
      els.quotaBarFill.style.width = "100%";
    } else {
      const rem = credits.remaining;
      const tot = credits.total;
      if (typeof rem === "number" && typeof tot === "number" && tot > 0) {
        els.quotaRemaining.textContent = fmtInt(rem);
        els.quotaTotal.textContent = `/ ${fmtInt(tot)} ${credits.unit || "credits"}`;
        const pct = Math.max(0, Math.min(100, (rem / tot) * 100));
        els.quotaBarFill.style.width = `${pct.toFixed(1)}%`;
      } else if (typeof rem === "number") {
        els.quotaRemaining.textContent = fmtInt(rem);
        els.quotaTotal.textContent = credits.unit || "credits";
        els.quotaBarFill.style.width = "100%";
      } else {
        els.quotaRemaining.textContent = "--";
        els.quotaTotal.textContent = "";
        els.quotaBarFill.style.width = "0%";
      }
    }

    for (const pkg of credits.packages || []) {
      const row = document.createElement("div");
      row.className = "pkg";
      const name = document.createElement("span");
      name.textContent = pkg.name;
      const val = document.createElement("span");
      val.className = "mono";
      val.textContent = `${fmt2(pkg.remaining)} / ${fmt2(pkg.total)}`;
      row.append(name, val);
      els.pkgList.appendChild(row);
    }
  }

  function filteredModels() {
    const q = (els.modelSearch.value || "").trim().toLowerCase();
    if (!q) return allModels;
    return allModels.filter(
      (m) => m.id.toLowerCase().includes(q) || (m.name || "").toLowerCase().includes(q)
    );
  }

  function hexToRgba(hex, alpha) {
    const m = /^#?([0-9a-f]{6})$/i.exec(hex || "");
    if (!m) return null;
    const n = parseInt(m[1], 16);
    return `rgba(${(n >> 16) & 255}, ${(n >> 8) & 255}, ${n & 255}, ${alpha})`;
  }

  const fmtRate = (r) => `${Number(r).toFixed(2)}x`;

  function renderModels() {
    const models = filteredModels();
    els.modelCount.textContent = String(allModels.length);
    els.modelList.innerHTML = "";

    if (!models.length) {
      const li = document.createElement("li");
      li.className = "model-empty";
      li.textContent = allModels.length ? "没有匹配的模型" : "暂无可用模型";
      els.modelList.appendChild(li);
      return;
    }

    for (const m of models) {
      const li = document.createElement("li");
      li.className = "model-item";

      const tips = [`${m.name || m.id}（${m.id}）`];
      if (typeof m.rate === "number") {
        tips.push(
          m.discount_active && typeof m.effective_rate === "number"
            ? `倍率 ${fmtRate(m.effective_rate)}（原价 ${fmtRate(m.rate)}，优惠生效中）`
            : `倍率 ${fmtRate(m.rate)}`
        );
      }
      if (m.description) tips.push(m.description);
      for (const b of m.badges || []) {
        if (b.text) tips.push(`${b.label}：${b.text}`);
      }
      tips.push("点击复制模型 ID");
      li.title = tips.join("\n");
      li.addEventListener("click", () => copyText(m.id, `模型 ID (${m.id})`));

      const name = document.createElement("span");
      name.className = "model-name";
      name.textContent = m.name || m.id;
      li.appendChild(name);

      if (m.badges && m.badges.length) {
        const box = document.createElement("span");
        box.className = "model-badges";
        for (const b of m.badges) {
          const pill = document.createElement("span");
          pill.className = b.active ? "model-badge" : "model-badge inactive";
          pill.textContent = b.label;
          if (b.color) {
            pill.style.color = b.color;
            const soft = hexToRgba(b.color, 0.14);
            if (soft) pill.style.backgroundColor = soft;
          }
          box.appendChild(pill);
        }
        li.appendChild(box);
      }

      const id = document.createElement("span");
      id.className = "model-id";
      id.textContent = m.id;
      li.appendChild(id);

      if (typeof m.effective_rate === "number" || typeof m.rate === "number") {
        const rate = document.createElement("span");
        const eff = typeof m.effective_rate === "number" ? m.effective_rate : m.rate;
        rate.className = m.discount_active ? "model-rate discounted" : "model-rate";
        rate.textContent = fmtRate(eff);
        if (m.discount_active && typeof m.rate === "number" && m.rate !== eff) {
          const was = document.createElement("span");
          was.className = "was";
          was.textContent = fmtRate(m.rate);
          rate.appendChild(was);
        }
        li.appendChild(rate);
      }

      if (m.is_free) {
        const tag = document.createElement("span");
        tag.className = "model-tag";
        tag.textContent = "FREE";
        li.appendChild(tag);
      }
      els.modelList.appendChild(li);
    }
  }

  function fmtBytes(n) {
    if (!Number.isFinite(n) || n <= 0) return "0 B";
    if (n < 1024) return `${n} B`;
    if (n < 1024 * 1024) return `${(n / 1024).toFixed(0)} KB`;
    return `${(n / 1024 / 1024).toFixed(1)} MB`;
  }

  function renderUpdateCard() {
    const hasUpdate = Boolean(updateInfo && updateInfo.available);
    const show = hasUpdate && !updateDismissed && !updateBusy;
    els.updateCard.hidden = !(hasUpdate && !updateDismissed);
    els.checkUpdateBtn.classList.toggle("available", hasUpdate);
    if (!hasUpdate) {
      els.checkUpdateBtn.textContent = "检查更新";
      return;
    }
    els.checkUpdateBtn.textContent = `有更新 v${updateInfo.version}`;
    els.updateTitleText.textContent = `发现新版本 v${updateInfo.version}`;
    els.updateNotes.textContent = updateInfo.notes || `更新到 v${updateInfo.version}，重启后生效。`;
    if (!updateBusy) {
      els.updateStatus.textContent = `当前 v${updateInfo.currentVersion}`;
      els.installUpdateBtn.disabled = false;
      els.installUpdateBtn.textContent = "下载并重启更新";
      els.updateDismissBtn.disabled = false;
      els.updateDismissBtn.hidden = false;
    }
    void show;
  }

  function setUpdateUi(phase, message, pct) {
    els.updateCard.hidden = false;
    els.updateDismissBtn.hidden = true;
    els.installUpdateBtn.disabled = true;
    els.installUpdateBtn.textContent =
      phase === "installing" ? "正在安装…" :
      phase === "restarting" ? "正在重启…" : "下载中…";
    els.updateStatus.textContent = message || "";
    if (typeof pct === "number" && Number.isFinite(pct)) {
      els.updateBarWrap.hidden = false;
      els.updateBarFill.style.width = `${Math.max(0, Math.min(100, pct))}%`;
    } else if (phase === "installing" || phase === "restarting") {
      els.updateBarWrap.hidden = false;
      els.updateBarFill.style.width = "100%";
    }
  }

  async function runCheckUpdate(silent) {
    if (!invoke) return null;
    if (!silent) {
      els.checkUpdateBtn.disabled = true;
      els.checkUpdateBtn.textContent = "检查中…";
    }
    try {
      const res = await invoke("check_update");
      updateInfo = res;
      if (res.currentVersion) {
        els.appVersion.textContent = `v${res.currentVersion}`;
      }
      if (res.available) {
        if (!silent) updateDismissed = false;
        renderUpdateCard();
        if (!silent) showToast(`发现新版本 v${res.version}`);
      } else {
        updateDismissed = false;
        renderUpdateCard();
        if (!silent) showToast(`已是最新版本 v${res.currentVersion}`);
      }
      return res;
    } catch (err) {
      if (!silent) {
        showToast(`检查更新失败：${String(err).replace(/^Error:\s*/, "")}`);
      }
      return null;
    } finally {
      els.checkUpdateBtn.disabled = false;
      renderUpdateCard();
    }
  }

  async function installUpdate() {
    if (!invoke || updateBusy || !updateInfo?.available) return;
    updateBusy = true;
    updateDismissed = false;
    updateInfo = { ...updateInfo, available: true };
    setUpdateUi("downloading", `正在下载 v${updateInfo.version}…`, 0);
    try {
      await invoke("install_update_and_restart");
    } catch (err) {
      updateBusy = false;
      renderUpdateCard();
      showToast(`更新失败：${String(err).replace(/^Error:\s*/, "")}`);
    }
  }

  async function refreshState() {
    if (!invoke) return;
    const snap = await invoke("get_state");
    renderState(snap);
  }

  async function refreshUpstream() {
    if (!invoke) return;
    els.refreshBtn.disabled = true;
    els.refreshBtn.textContent = "刷新中…";
    try {
      const [quotaRes, modelsRes] = await Promise.allSettled([
        invoke("refresh_quota"),
        invoke("refresh_models"),
      ]);
      if (quotaRes.status === "fulfilled") {
        renderQuota(quotaRes.value);
      } else {
        els.quotaRemaining.textContent = "不可用";
        els.quotaTotal.textContent = "";
        els.quotaBarFill.style.width = "0%";
      }
      if (modelsRes.status === "fulfilled") {
        allModels = modelsRes.value;
        renderModels();
      } else {
        allModels = [];
        els.modelList.innerHTML = `<li class="model-empty">模型拉取失败：${String(modelsRes.reason)}</li>`;
        els.modelCount.textContent = "0";
      }
    } finally {
      els.refreshBtn.disabled = false;
      els.refreshBtn.textContent = "刷新";
    }
  }

  els.powerToggle.addEventListener("change", async () => {
    if (!invoke) return;
    const next = els.powerToggle.checked;
    try {
      const snap = await invoke("toggle_server", { enabled: next });
      renderState(snap);
      showToast(snap.running ? `已启动（${snap.base_url}）` : "代理服务已停止");
    } catch (err) {
      els.powerToggle.checked = !next;
      showToast(`切换失败：${err}`);
    }
  });

  els.copyUrlBtn.addEventListener("click", () => {
    if (currentState) copyText(currentState.base_url, "API 地址");
  });

  els.copyKeyBtn.addEventListener("click", () => {
    if (currentState) copyText(currentState.api_key, "API 密钥");
  });

  els.toggleKeyBtn.addEventListener("click", () => {
    revealKey = !revealKey;
    if (currentState) renderState(currentState);
  });

  els.rotateKeyBtn.addEventListener("click", async () => {
    if (!invoke) return;
    try {
      const snap = await invoke("rotate_api_key");
      renderState(snap);
      showToast("已轮换本地 API 密钥");
    } catch (err) {
      showToast(`轮换失败：${err}`);
    }
  });

  for (const btn of [els.varCn, els.varGlobal]) {
    btn.addEventListener("click", async () => {
      if (!invoke) return;
      const variant = btn.dataset.variant;
      if (currentState && currentState.variant === variant) return;
      try {
        const snap = await invoke("set_variant", { variant });
        renderState(snap);
        showToast(`已切换至${variant === "cn" ? "国内版" : "国际版"}`);
        await refreshUpstream();
      } catch (err) {
        showToast(`切换失败：${err}`);
      }
    });
  }

  els.applyPortBtn.addEventListener("click", async () => {
    if (!invoke) return;
    const port = Number(els.portInput.value);
    if (!Number.isInteger(port) || port < 1024 || port > 65535) {
      showToast("端口需在 1024–65535 之间");
      return;
    }
    try {
      const snap = await invoke("set_port", { port });
      renderState(snap);
      els.portInput.value = String(snap.port);
      showToast(`已切换端口至 ${snap.port}`);
    } catch (err) {
      showToast(`修改端口失败：${err}`);
    }
  });

  els.portInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") els.applyPortBtn.click();
  });

  els.modelSearch.addEventListener("input", renderModels);

  els.refreshBtn.addEventListener("click", async () => {
    await refreshState();
    await refreshUpstream();
    showToast("已刷新状态与额度");
  });

  window.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && invoke) {
      invoke("hide_popover").catch(() => {});
    }
  });

  els.checkUpdateBtn.addEventListener("click", () => {
    updateDismissed = false;
    runCheckUpdate(false);
  });

  els.updateDismissBtn.addEventListener("click", () => {
    updateDismissed = true;
    els.updateCard.hidden = true;
  });

  els.installUpdateBtn.addEventListener("click", installUpdate);

  if (listen) {
    listen("update-available", (event) => {
      updateInfo = event.payload;
      if (updateInfo?.currentVersion) els.appVersion.textContent = `v${updateInfo.currentVersion}`;
      updateDismissed = false;
      renderUpdateCard();
      showToast(`发现新版本 v${updateInfo.version}`);
    }).catch(() => {});
    listen("update-none", () => {
      updateInfo = { currentVersion: (updateInfo?.currentVersion ?? "").replace(/^v/, ""), available: false };
      renderUpdateCard();
      showToast("已是最新版本");
    }).catch(() => {});
    listen("update-error", (event) => {
      showToast(`检查更新失败：${event.payload || "网络错误"}`);
    }).catch(() => {});
    listen("update-progress", (event) => {
      const p = event.payload || {};
      const dl = Number(p.downloaded) || 0;
      const total = p.contentLength ? Number(p.contentLength) : null;
      if (p.phase === "started") {
        updateBusy = true;
        setUpdateUi("downloading", p.message || "正在准备下载…", 0);
      } else if (p.phase === "downloading") {
        updateBusy = true;
        const pct = total && total > 0 ? (dl / total) * 100 : null;
        const msg = total && total > 0
          ? `正在下载 v${p.version} · ${fmtBytes(dl)} / ${fmtBytes(total)}（${pct.toFixed(0)}%）`
          : `正在下载 v${p.version} · ${fmtBytes(dl)}`;
        setUpdateUi("downloading", msg, pct ?? undefined);
      } else if (p.phase === "installing") {
        updateBusy = true;
        setUpdateUi("installing", p.message || "正在安装并重启…", 100);
      } else if (p.phase === "restarting") {
        updateBusy = true;
        setUpdateUi("restarting", p.message || "正在重启 LoopBuddy…", 100);
      }
    }).catch(() => {});
  }

  async function boot() {
    if (!invoke) {
      els.statusLabel.textContent = "预览模式（未连接 Tauri 运行时）";
      return;
    }
    try {
      const ver = await invoke("get_app_version").catch(() => null);
      if (ver) els.appVersion.textContent = `v${ver}`;
      await refreshState();
      await refreshUpstream();
    } catch (err) {
      showToast(`初始化失败：${err}`);
    }
    runCheckUpdate(true);
    setInterval(() => {
      refreshState().catch(() => {});
    }, 5000);
  }

  boot();
})();
