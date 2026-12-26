(() => {
  "use strict";
  const invoke = window.__TAURI__?.core?.invoke;
  const listen = window.__TAURI__?.event?.listen;
  const $ = (id) => document.getElementById(id);
  const on = (id, fn) => $(id).addEventListener("click", fn);
  const setText = (id, value) => {
    if ($(id).textContent !== String(value)) $(id).textContent = value;
  };
  const element = (tag, cls, text) => {
    const el = document.createElement(tag);
    if (cls) el.className = cls;
    if (text != null) el.textContent = text;
    return el;
  };
  const fmt = (n) => {
    if (!Number.isFinite(n)) return "—";
    return n > 0 && n < 0.01 ? "<0.01" : n.toLocaleString("en-US", {maximumFractionDigits: 2});
  };
  const clock = (ms) => new Date(ms).toLocaleTimeString("zh-CN", {hour: "2-digit", minute: "2-digit", hour12: false});
  const dateTime = (s) => Number.isFinite(Date.parse(s))
    ? new Date(s).toLocaleString("zh-CN", {month: "numeric", day: "numeric", hour: "2-digit", minute: "2-digit", hour12: false})
    : "时间未知";

  let snap = null;
  let scope = null;
  let visible = false;
  let panelEpoch = 0;
  let page = "home";
  let returnTo = null;
  let scrollTop = 0;
  let reveal = false;
  let writing = false;
  let stateVersion = 0;
  let toastTimer;
  let stateTimer;
  let lastError = "";
  let reading = false;
  const maxAge = 60_000;

  function toast(message) {
    setText("toast", message);
    $("toast").classList.add("visible");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => $("toast").classList.remove("visible"), 3000);
  }

  // Bound UI waits even if a native command never replies. Native calls may still
  // settle later, so each read also checks that it still owns the current view.
  async function request(command, args, ms = 15000) {
    let timeout;
    try {
      return await Promise.race([
        invoke(command, args),
        new Promise((_, reject) => {
          timeout = setTimeout(() => reject(new Error("timeout")), ms);
        }),
      ]);
    } finally {
      clearTimeout(timeout);
    }
  }

  async function copy(text, label) {
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
    } catch {
      try {
        await request("copy_to_clipboard", {text});
      } catch {
        toast("复制失败，请手动选择并复制");
        return;
      }
    }
    toast(`已复制${label}`);
  }

  function showKey(show) {
    reveal = show;
    const key = snap?.api_key;
    setText("api-key-display", !key ? "—" : show ? key : `${key.slice(0, 6)}••••••${key.slice(-4)}`);
    setText("toggle-key-btn", show ? "隐藏" : "显示");
    $("toggle-key-btn").setAttribute("aria-label", show ? "隐藏密钥" : "显示密钥");
  }

  function renderUsage() {
    const u = snap.usage;
    const known = u?.requests && u.unknown_usage === u.requests ? null : u?.known_tokens;
    setText("usage-btn", u?.incomplete ? "今日统计不完整 · 查看详情 ›" : u ? `今日 ${fmt(u.requests)} 次 · 已知 ${fmt(known)} tokens ›` : "今日用量不可用 ›");
    $("usage-btn").setAttribute("aria-label", `${$("usage-btn").textContent} 查看详情`);
    setText("usage-date", u ? `本机今日对话 · ${u.date}${u.incomplete ? " · 记录不完整，以下仅含已保存的用量" : ""}` : "今日统计暂不可用，请重新检测本机服务。");
    for (const key of ["requests", "completed", "failed", "cancelled"]) {
      setText(`usage-${key}`, fmt(u?.[key]));
    }
    setText("usage-tokens", fmt(known));
    setText("usage-unknown", fmt(u?.unknown_usage));
    setText("last-success", u?.last_success_at
      ? `本机最近一次成功对话 · ${dateTime(u.last_success_at)}`
      : "今日暂无成功记录，对话能力尚未验证。");
    $("last-failure").hidden = !u?.last_error_at;
    if (u?.last_error_at) setText("last-failure", `本机最近一次失败 · ${dateTime(u.last_error_at)}`);
    setText("req-count", fmt(snap.metrics?.requests_total));
    setText("err-count", fmt(snap.metrics?.errors_total));
  }

  function notice() {
    const messages = [];
    if (lastError) messages.push(lastError);
    if (snap?.startup_error && !snap.running) messages.push("启动失败，请自检并确认端口可用。");
    if (snap && !snap.account) {
      const product = snap.variant === "cn" ? "WorkBuddy 国内版" : "WorkBuddy 国际版";
      messages.push(`请先在 ${product} 登录，再重新检测。`);
    } else if (snap?.account?.is_expired) {
      messages.push("登录状态已过期，如刷新失败请重新登录 WorkBuddy。");
    }
    setText("notice-text", messages.join(" "));
    $("notice").hidden = messages.length === 0;
  }

  function controls() {
    for (const id of ["power-toggle", "var-cn", "var-global", "save-settings-btn", "apply-port-btn", "rotate-key-btn"]) {
      $(id).disabled = !snap || writing;
    }
    for (const id of ["copy-url-btn", "copy-key-btn", "toggle-key-btn", "dispatch-key-btn", "dispatch-url-btn"]) {
      $(id).disabled = !snap;
    }
    $("refresh-btn").disabled = writing || models.busy;
    $("refresh-quota-btn").disabled = writing || quota.busy;
  }

  function renderState(next) {
    const nextScope = JSON.stringify([
      next.variant, !!next.account, next.account?.uid, next.account?.enterprise_id, next.account?.nickname,
    ]);
    const changed = nextScope !== scope;
    if (changed || snap?.api_key !== next.api_key) reveal = false;
    const modeChanged = !snap || next.update_mode !== snap.update_mode;
    const preferencesChanged = JSON.stringify(next.preferences) !== JSON.stringify(snap?.preferences);
    snap = next;
    lastError = "";
    if (modeChanged && update && !$("update-card").hidden) showUpdate(update);
    scope = nextScope;
    if (changed) {
      favorites = readFavorites();
      resetResource(quota);
      resetResource(models);
      $("pkg-details").open = false;
    } else if (preferencesChanged) {
      renderQuota(quota.data);
    }
    $("status-dot").classList.toggle("running", next.running);
    setText("status-label", next.running ? `本机已启动 · ${next.port}` : "本机已停止");
    $("power-toggle").checked = next.running;
    setText("base-url", next.base_url);
    setText("dispatch-url", next.base_url);
    showKey(reveal);
    for (const variant of ["cn", "global"]) {
      $(`var-${variant}`).setAttribute("aria-pressed", String(next.variant === variant));
    }
    const account = next.account;
    const name = account ? account.nickname || account.uid?.slice(0, 8) || "已登录" : "未检测到登录";
    const region = account?.region?.toUpperCase();
    setText("account-line", region ? `${name} · ${region}` : name);
    $("account-line").title = $("account-line").textContent;
    if (page !== "settings") fillSettings();
    notice();
    controls();
    renderUsage();
    return changed;
  }

  // Local state reads never race a write or overwrite a newer snapshot.
  async function readState() {
    if (!invoke || writing) return null;
    const version = ++stateVersion;
    reading = true;
    try {
      const next = await request("get_state");
      return version === stateVersion ? renderState(next) : null;
    } catch {
      if (version !== stateVersion) return null;
      scope = null;
      resetResource(quota);
      resetResource(models);
      showKey(false);
      lastError = "本机状态读取失败，请重新检测。";
      setText("status-label", "本机状态未知");
      setText("account-line", "账号状态未知");
      $("status-dot").classList.remove("running");
      notice();
      controls();
      return null;
    } finally {
      if (version === stateVersion) reading = false;
    }
  }

  async function change(command, args, success, failure) {
    if (!snap || writing) return;
    writing = true;
    stateVersion++;
    reading = false;
    controls();
    try {
      const next = await request(command, args, 30000);
      const changed = renderState(next);
      toast(success(next));
      if (changed && visible) refreshResources([quota, models]);
      return next;
    } catch (err) {
      if (String(err).includes("UPDATE_BUSY")) toast("正在更新，请稍后再切换服务");
      else if (String(err).includes("CONFIG_CHANGED")) toast("配置已由其他进程更新，请重新启动 LoopBuddy");
      else if (String(err).includes("CONFIG_BUSY")) toast("正在保存其他更改，请稍后重试");
      else toast(failure);
      $("power-toggle").checked = snap.running;
      return null;
    } finally {
      writing = false;
      controls();
    }
  }

  function renderQuota(c) {
    $("pkg-list").replaceChildren();
    $("pkg-details").hidden = true;
    $("quota-alert").hidden = true;
    $("quota-bar").hidden = true;
    setText("quota-total", "");
    if (!c) {
      setText("quota-remaining", "—");
      return;
    }
    const unit = c.unit || "credits";
    const hasTotal = Number.isFinite(c.total);
    const hasBalance = Number.isFinite(c.remaining);
    const preferences = snap.preferences ?? {};
    const alerts = [];
    const low = !c.unlimited && unit === "credits" && hasBalance &&
      preferences.low_credit_threshold > 0 && c.remaining <= preferences.low_credit_threshold;
    if (low) alerts.push(`余额偏低，剩余 ${fmt(c.remaining)} 积分`);
    const left = Date.parse(c.next_expiry_at) - Date.now();
    if (preferences.expiry_days > 0 && left > 0 && left <= preferences.expiry_days * 86_400_000) {
      const amount = Number.isFinite(c.expiring_amount) ? `${fmt(c.expiring_amount)} 积分` : "套餐";
      alerts.push(`${amount}将于 ${dateTime(c.next_expiry_at)} 到期`);
    }
    setText("quota-remaining", c.unlimited ? "不限量" : fmt(c.remaining));
    setText("quota-total", c.unlimited ? "" : `${hasTotal ? "/ " + fmt(c.total) + " " : ""}${unit}`);
    if (!c.unlimited && hasTotal && c.total > 0 && hasBalance) {
      $("quota-bar").hidden = false;
      $("quota-bar").classList.toggle("low", low);
      $("quota-bar-fill").style.width = `${Math.max(0, Math.min(100, 100 * c.remaining / c.total))}%`;
    }
    $("quota-alert").hidden = !alerts.length;
    setText("quota-alert", alerts.join("。"));
    const details = [];
    if (c.reset_time) details.push(`${dateTime(c.reset_time)} 重置`);
    if (Number.isFinite(c.reserved)) details.push(`预留 ${fmt(c.reserved)}`);
    if (Number.isFinite(c.bonus)) details.push(`赠送 ${fmt(c.bonus)}`);
    setText("quota-extra", details.join(" · "));
    $("quota-extra").hidden = !details.length;
    const packages = c.packages ?? [];
    $("pkg-details").hidden = !packages.length && !details.length;
    setText("pkg-count", packages.length || "");
    for (const pkg of packages) {
      const row = element("li");
      const title = element("div", "pkg-title");
      title.append(element("span", "", pkg.name),
        element("span", "", `${fmt(pkg.remaining)} / ${fmt(pkg.total)} ${pkg.unit || unit}`));
      row.append(title);
      const info = [];
      if (pkg.expired) info.push("已到期");
      else if (pkg.expires_at) info.push(`${dateTime(pkg.expires_at)} 到期`);
      if (pkg.reset_time) info.push(`${dateTime(pkg.reset_time)} 重置`);
      if (Number.isFinite(pkg.reserved)) info.push(`预留 ${fmt(pkg.reserved)}`);
      if (info.length) row.append(element("p", "pkg-info", info.join(" · ")));
      $("pkg-list").append(row);
    }
  }

  // Only public model IDs are persisted, independently for CN and Global.
  let favorites = new Set();
  const sessionFavorites = new Map();
  const favoriteKey = () => `loopbuddy.favorites.${snap.variant}`;
  function readFavorites() {
    if (sessionFavorites.has(favoriteKey())) return sessionFavorites.get(favoriteKey());
    try {
      const stored = JSON.parse(localStorage.getItem(favoriteKey()));
      return new Set(Array.isArray(stored) ? stored.filter((id) => typeof id === "string") : []);
    } catch {
      return new Set();
    }
  }
  const capabilities = {tools: "工具调用", vision: "视觉", reasoning: "推理"};
  const rate = (m) => m.effective_rate ?? m.rate;
  const rateLabel = (r) => {
    if (!Number.isFinite(r)) return "倍率未知";
    return r > 0 && r < 0.005 ? "<0.005x" : `${r.toFixed(2)}x`;
  };
  const contextLabel = (n) => n >= 1000 && n % 1000 === 0 ? `${n / 1000}K` : fmt(n);

  function filteredModels(data) {
    const query = $("model-search").value.trim().toLowerCase();
    const filter = $("model-filter").value;
    const sort = $("model-sort").value;
    const results = data.filter((m) => {
      if ($("favorites-btn").getAttribute("aria-pressed") === "true" && !favorites.has(m.id)) return false;
      if (query && !`${m.name || ""} ${m.id}`.toLowerCase().includes(query)) return false;
      if (filter === "free") return m.is_free;
      if (filter === "discount") return m.discount_active;
      if (filter === "long") return m.max_input_tokens >= 128000;
      if (filter in capabilities) return m[`supports_${filter}`] === true;
      return true;
    });
    if (sort && sort !== "default") {
      const score = sort === "context" ? (m) => m.max_input_tokens : rate;
      results.sort((a, b) => {
        const x = score(a), y = score(b);
        if (Number.isFinite(x) !== Number.isFinite(y)) return Number.isFinite(x) ? -1 : 1;
        return (sort === "asc" ? x - y : y - x) || a.id.localeCompare(b.id);
      });
    }
    return results;
  }

  function favoriteButton(model) {
    const btn = element("button", "favorite");
    btn.type = "button";
    function paint() {
      const selected = favorites.has(model.id);
      btn.textContent = selected ? "★" : "☆";
      btn.setAttribute("aria-pressed", String(selected));
      btn.setAttribute("aria-label", `收藏 ${model.id}`);
      btn.title = selected ? "取消收藏" : "收藏";
    }
    paint();
    btn.addEventListener("click", () => {
      if (favorites.has(model.id)) favorites.delete(model.id);
      else favorites.add(model.id);
      try { localStorage.setItem(favoriteKey(), JSON.stringify([...favorites])); }
      catch {
        sessionFavorites.set(favoriteKey(), favorites);
        toast("本地存储不可用，收藏仅本次有效");
      }
      if ($("favorites-btn").getAttribute("aria-pressed") === "true") {
        renderModels();
        $("favorites-btn").focus();
      } else paint();
    });
    return btn;
  }

  function modelRow(m) {
    const item = element("li", "model-item");
    const button = element("button", "model-copy");
    button.type = "button";
    const title = element("span");
    title.append(element("span", "model-name", m.name || m.id));
    const base = m.rate, effective = rate(m);
    const price = element("span", "model-rate", m.is_free ? "免费" : rateLabel(effective));
    if (m.discount_active || m.is_free) price.classList.add("positive");
    if (m.discount_active && Number.isFinite(base) && base !== effective) {
      price.append(element("s", "", rateLabel(base)));
    }
    title.append(price);
    const meta = element("span", "model-meta");
    if (m.name && m.name !== m.id) meta.append(element("span", "model-id", m.id));
    if (m.max_input_tokens) meta.append(element("span", "", `${contextLabel(m.max_input_tokens)} 输入`));
    if (m.max_output_tokens) meta.append(element("span", "", `${contextLabel(m.max_output_tokens)} 输出`));
    for (const [key, label] of Object.entries(capabilities)) {
      if (m[`supports_${key}`] === true) meta.append(element("span", "", label));
    }
    const tips = [m.id, m.description];
    for (const b of m.badges || []) {
      const pill = element("span", b.active ? "model-badge" : "model-badge inactive",
        b.active ? b.label : `${b.label} · 未生效`);
      meta.append(pill);
      if (b.text) tips.push(`${b.label} · ${b.text}`);
    }
    button.title = [...tips.filter(Boolean), "点击复制模型 ID"].join("\n");
    button.append(title, meta);
    button.setAttribute("aria-label", `复制模型 ID ${m.id}，${title.textContent}，${meta.textContent}`);
    button.addEventListener("click", () => copy(m.id, `模型 ID · ${m.id}`));
    item.append(button, favoriteButton(m));
    return item;
  }

  function renderModels() {
    const data = models.data || [];
    const results = filteredModels(data);
    setText("model-count", results.length === data.length ? data.length : `${results.length}/${data.length}`);
    const empty = data.length ? "没有匹配的模型，请调整筛选条件" : models.error || (models.busy
      ? "正在读取可用模型…" : !snap?.account ? "登录后可查看模型" : "暂无可用模型");
    $("model-list").replaceChildren(...(results.length ? results.map(modelRow) : [element("li", "model-empty", empty)]));
  }

  function renderProviderModels(data) {
    const select = $("dispatch-model");
    const previous = select.value;
    const options = (data || []).map((m) => {
      const option = element("option", "", m.id);
      option.value = m.id;
      return option;
    });
    select.replaceChildren(...(options.length ? options : [element("option", "", "暂无可选模型")]));
    if (options.some((o) => o.value === previous)) select.value = previous;
    select.disabled = $("dispatch-model-btn").disabled = !options.length;
  }

  // Quota and models settle independently. A per-resource ticket is needed
  // even with the same account (two manual requests can finish out of order).
  const quota = {name: "quota", label: "额度", draw: renderQuota, ticket: 0};
  const models = {name: "models", label: "模型", ticket: 0, draw(data) {
    renderModels();
    renderProviderModels(data);
  }};
  function paintStamp(r) {
    const id = `${r.name}-stamp`;
    const stale = r.at && Date.now() - r.at >= maxAge;
    const stamp = r.at ? `${clock(r.at)} 更新` : "";
    setText(id, r.busy ? "刷新中…" : r.error ? "读取失败，请重试" : stale ? `${stamp} · 待刷新` : stamp);
    $(id).classList.toggle("warning", !!(r.error || stale));
  }

  function resetResource(r) {
    r.ticket++;
    clearTimeout(r.timer);
    r.at = 0;
    r.data = null;
    r.busy = false;
    r.error = "";
    r.boundary = Infinity;
    r.draw(null);
    paintStamp(r);
  }

  function boundaryOf(r, data) {
    const dates = r === models ? data.map((m) => m.next_change_at)
      : [data.next_expiry_at, data.reset_time, ...(data.packages || []).flatMap((p) => p.expired ? [] : [p.expires_at, p.reset_time])];
    const now = Date.now();
    return dates.reduce((min, date) => {
      const time = Date.parse(date);
      return time > now ? Math.min(min, time) : min;
    }, Infinity);
  }

  function scheduleBoundary(r) {
    clearTimeout(r.timer);
    const wait = r.boundary - Date.now();
    if (visible && Number.isFinite(wait) && wait <= 2_147_483_647) {
      r.timer = setTimeout(() => {
        if (!visible || writing) return;
        if (Date.now() < r.boundary) return scheduleBoundary(r);
        resetResource(r);
        refreshResource(r);
      }, Math.max(0, wait));
    }
  }

  async function refreshResource(r) {
    const ticket = ++r.ticket;
    const owner = scope;
    let redraw = true;
    const current = () => ticket === r.ticket && owner === scope;
    clearTimeout(r.timer);
    r.busy = true;
    r.error = "";
    if (!r.data) r.draw(null);
    paintStamp(r);
    controls();
    try {
      const data = await request(`refresh_${r.name}`, undefined, 45000);
      if (!current()) return null;
      r.boundary = boundaryOf(r, data);
      r.at = Date.now();
      // Keep keyboard focus and selection when a background read changes nothing.
      redraw = r !== models || !r.data?.length || JSON.stringify(data) !== JSON.stringify(r.data);
      r.data = data;
      scheduleBoundary(r);
      return true;
    } catch {
      if (!current()) return null;
      r.at = 0;
      r.boundary = Infinity;
      r.data = null;
      r.error = `${r.label}读取失败，请检查登录和网络后重试`;
      return false;
    } finally {
      if (current()) {
        r.busy = false;
        if (redraw) r.draw(r.data);
        paintStamp(r);
        controls();
      }
    }
  }

  async function refreshResources(resources, manual = false) {
    if (!snap?.account || !visible) return;
    const status = await Promise.all(resources.map(refreshResource));
    if (!manual || status.includes(null) || !visible) return;
    const failed = resources.filter((_, i) => !status[i]);
    if (failed.length) toast(`${failed.map((r) => r.label).join("、")}刷新失败，请检查登录和网络`);
    else toast(`已刷新${resources.map((r) => r.label).join("与")}`);
  }

  async function refresh(manual = false, resources = [quota, models]) {
    const changed = await readState();
    if (changed === null || !visible) return;
    if (changed) resources = [quota, models];
    const due = resources.filter((r) => {
      if (Date.now() >= r.boundary) resetResource(r);
      else scheduleBoundary(r);
      return manual || (!r.busy && Date.now() - r.at >= maxAge);
    });
    if (due.length) await refreshResources(due, manual);
  }

  // Failed reads wait for an explicit retry or the next open. Successful
  // snapshots refresh independently, including while the panel stays open.
  async function poll() {
    if (!visible) return;
    const changed = reading ? null : await readState();
    if (!visible) return;
    if (changed) refreshResources([quota, models]);
    for (const r of [quota, models]) {
      if (changed === false && snap?.account && !writing && !r.busy && r.at) {
        if (r.boundary <= Date.now()) {
          resetResource(r);
          refreshResource(r);
        } else if (Date.now() - r.at >= maxAge) refreshResource(r);
      }
      paintStamp(r);
    }
    clearTimeout(stateTimer);
    stateTimer = setTimeout(poll, 10000);
  }

  const pages = {settings: "设置", doctor: "本机自检", dispatch: "接入 Dispatch", usage: "用量详情"};
  function openPage(id) {
    const home = id === "home";
    if (!home && page === "home") {
      returnTo = document.activeElement;
      scrollTop = $("body").scrollTop;
    }
    page = id;
    showKey(false);
    confirmRotation(false);
    $("home").hidden = !home;
    $("subpage").hidden = home;
    for (const key of Object.keys(pages)) $(key).hidden = key !== id;
    if (home) {
      $("body").scrollTop = scrollTop;
      returnTo?.focus();
    } else {
      setText("page-title", pages[id]);
      $("body").scrollTop = 0;
      $("back-btn").focus();
    }
    if (id === "settings") fillSettings();
    if (id === "doctor") runDoctor();
  }

  let diagnosis = 0;
  async function runDoctor() {
    if (!invoke) return;
    const id = ++diagnosis;
    $("check-btn").disabled = true;
    $("checks").replaceChildren();
    setText("doctor-status", "正在检查本机状态…");
    try {
      const result = await request("doctor");
      if (id !== diagnosis) return;
      const labels = {ok: "正常", warn: "提示", error: "异常", unknown: "待验证"};
      for (const check of result.checks) {
        const row = element("li");
        const color = check.status === "ok" ? "positive" : check.status === "error" ? "danger" : "warning";
        row.append(element("strong", color, `${check.label} · ${labels[check.status] || labels.unknown}`));
        if (check.detail) row.append(element("p", "", check.detail));
        if (check.action) row.append(element("p", "action", check.action));
        $("checks").append(row);
      }
      setText("doctor-status", result.ok ? "本机检查完成，实际对话结果可在今日用量中查看。" : "请按提示处理后重新自检。");
    } catch {
      if (id === diagnosis) setText("doctor-status", "自检未完成，请重试或重启 LoopBuddy。");
    } finally {
      if (id === diagnosis) $("check-btn").disabled = false;
    }
  }

  function fillSettings() {
    if (!snap) return;
    $("port-input").value = String(snap.port);
    $("auto-start").checked = snap.auto_start;
    $("tray-quota").checked = !!snap.preferences?.tray_quota;
    $("expiry-days").value = String(snap.preferences?.expiry_days ?? 3);
    $("low-threshold").value = String(snap.preferences?.low_credit_threshold ?? 100);
  }

  function integer(id, min, max) {
    const raw = $(id).value.trim();
    const n = Number(raw);
    return raw && Number.isInteger(n) && n >= min && n <= max ? n : null;
  }

  function saveSettings() {
    const threshold = integer("low-threshold", 0, 4294967295);
    const days = integer("expiry-days", 0, 65535);
    if (threshold === null || days === null) {
      toast("请填写有效的非负整数");
      $(threshold === null ? "low-threshold" : "expiry-days").focus();
      return;
    }
    const preferences = {
      ...snap.preferences,
      tray_quota: $("tray-quota").checked,
      low_credit_threshold: threshold,
      expiry_days: days,
    };
    return change("set_preferences", {preferences, autoStart: $("auto-start").checked},
      () => "偏好已保存", "偏好未保存，请检查设置后重试");
  }

  function confirmRotation(ready) {
    $("cancel-rotate-btn").hidden = !ready;
    setText("rotate-key-btn", ready ? "确认轮换，原密钥将失效" : "轮换密钥");
  }

  on("settings-btn", () => openPage(page === "settings" ? "home" : "settings"));
  on("usage-btn", () => openPage(page === "usage" ? "home" : "usage"));
  on("doctor-btn", () => openPage("doctor"));
  on("dispatch-btn", () => openPage("dispatch"));
  on("back-btn", () => openPage("home"));
  on("check-btn", runDoctor);
  on("save-settings-btn", saveSettings);
  on("cancel-rotate-btn", () => confirmRotation(false));
  on("rotate-key-btn", async () => {
    if ($("cancel-rotate-btn").hidden) return confirmRotation(true);
    confirmRotation(false);
    await change("rotate_api_key", {}, () => "密钥已轮换，请更新客户端配置", "密钥轮换失败，请重新检测");
  });
  on("apply-port-btn", async () => {
    const port = integer("port-input", 1024, 65535);
    if (port === null) return toast("端口需在 1024–65535 之间");
    await change("set_port", {port}, (s) => `端口已更改为 ${s.port}`, "端口更改失败，请确认目标端口未被占用");
    $("port-input").value = String(snap.port);
  });
  $("port-input").addEventListener("keydown", (event) => {
    if (event.key === "Enter") $("apply-port-btn").click();
  });
  $("power-toggle").addEventListener("change", () => {
    change("toggle_server", {enabled: $("power-toggle").checked},
      (s) => s.running ? `本机服务已启动 · ${s.port}` : "本机服务已停止", "切换失败，请运行本机自检");
  });
  for (const variant of ["cn", "global"]) {
    on(`var-${variant}`, () => {
      if (variant === snap?.variant) return;
      return change("set_variant", {variant}, () => variant === "cn" ? "已切换至国内版" : "已切换至国际版",
        "版本切换失败，请重新检测");
    });
  }
  on("retry-btn", () => refresh(true));
  on("refresh-btn", () => refresh(true));
  on("refresh-quota-btn", () => refresh(true, [quota]));
  on("toggle-key-btn", () => showKey(!reveal));
  for (const id of ["copy-url-btn", "dispatch-url-btn"]) on(id, () => copy(snap?.base_url, "API 地址"));
  for (const id of ["copy-key-btn", "dispatch-key-btn"]) on(id, () => copy(snap?.api_key, "API 密钥"));
  on("dispatch-model-btn", () => copy($("dispatch-model").value, "模型 ID"));
  $("model-search").addEventListener("input", renderModels);
  $("model-filter").addEventListener("change", renderModels);
  $("model-sort").addEventListener("change", renderModels);
  on("favorites-btn", () => {
    const selected = $("favorites-btn").getAttribute("aria-pressed") !== "true";
    $("favorites-btn").setAttribute("aria-pressed", String(selected));
    setText("favorites-btn", selected ? "★" : "☆");
    renderModels();
  });

  // Confirm the version the user actually saw, including during a recheck.
  let update = null;
  let confirming = false;
  let installing = false;
  let checkVersion = 0;
  let checkedAtLaunch = false;

  function showUpdate(info, message) {
    if (installing) return;
    update = info?.available ? info : null;
    confirming = false;
    $("update-card").hidden = !update;
    $("check-update-btn").classList.toggle("available", !!update);
    $("check-update-btn").disabled = false;
    setText("check-update-btn", update ? `有更新 v${update.version}` : "检查更新");
    if (info?.currentVersion) setText("app-version", `v${info.currentVersion}`);
    if (!update) return;
    const manual = update.manual || snap?.update_mode === "manual";
    $("update-dismiss-btn").hidden = false;
    $("cancel-update-btn").hidden = true;
    $("install-update-btn").disabled = !snap;
    $("update-bar-wrap").hidden = true;
    setText("update-title-text", `发现新版本 v${update.version}`);
    setText("update-notes", update.notes || "");
    setText("install-update-btn", manual ? "打开下载页" : "下载并重启更新");
    setText("update-status", message || (manual ? "当前安装方式需手动更新。" : `当前 v${update.currentVersion}`));
  }

  async function checkUpdate(silent = false, message = "") {
    if (!invoke || installing) return;
    const id = ++checkVersion;
    if (!silent) {
      $("check-update-btn").disabled = true;
      setText("check-update-btn", "检查中…");
      $("body").scrollTop = 0;
    }
    try {
      const result = await request("check_update", undefined, 30000);
      if (id !== checkVersion) return;
      showUpdate(result, message);
      if (!result.available && !silent) toast("已是最新版本");
    } catch {
      if (id !== checkVersion) return;
      showUpdate(update);
      if (!silent) toast("检查更新失败，请检查网络后重试");
    }
  }

  function progress(p) {
    const total = Number(p.contentLength);
    const pct = total > 0 ? Math.min(100, Math.max(0, Math.round(100 * p.downloaded / total))) : null;
    const ready = p.phase === "installing" || p.phase === "restarting";
    $("update-bar-wrap").hidden = !ready && pct === null;
    $("update-bar-fill").style.width = `${ready ? 100 : pct ?? 0}%`;
    const size = `${(Number(p.downloaded || 0) / 1048576).toFixed(1)} MB`;
    setText("update-status", p.message || `已下载 ${size}${pct === null ? "" : " · " + pct + "%"}`);
    setText("install-update-btn", ready ? "正在安装并重启…" : "正在下载…");
  }

  async function installUpdate() {
    if (!invoke || installing || !update) return;
    if (update.manual || snap?.update_mode === "manual") {
      try { await request("open_releases"); }
      catch { toast("打开下载页失败，请从 LoopBuddy 的 GitHub Releases 下载"); }
      return;
    }
    if (!confirming) {
      confirming = true;
      $("cancel-update-btn").hidden = false;
      setText("update-status", "更新会重启本机服务。请先等待当前对话结束。");
      setText("install-update-btn", `确认更新至 v${update.version}`);
      return;
    }
    installing = true;
    checkVersion++;
    $("cancel-update-btn").hidden = true;
    $("update-dismiss-btn").hidden = true;
    $("check-update-btn").disabled = true;
    $("install-update-btn").disabled = true;
    progress({phase: "started", message: "正在检查版本…"});
    try {
      // Restart terminates this webview. Never retry or time out an in-flight installation.
      await invoke("install_update_and_restart", {expectedVersion: update.version});
    } catch (err) {
      installing = false;
      if (String(err).includes("UPDATE_CHANGED")) {
        showUpdate(null);
        await checkUpdate(false, "可用版本已变化，请核对更新说明后重新确认。");
      } else if (String(err).includes("UPDATE_RESTORE_FAILED")) {
        await readState();
        showUpdate(update, "更新失败且本机服务未能恢复。请运行自检，检查端口后重新启动服务。");
      } else if (String(err).includes("UPDATE_MANUAL")) {
        showUpdate({...update, manual: true}, "更新包与当前安装方式不同，请前往发布页手动下载。");
      } else {
        showUpdate(update, "更新未完成，请检查网络或稍后重试。");
      }
    }
  }

  on("check-update-btn", () => checkUpdate());
  on("update-dismiss-btn", () => {
    showUpdate(update);
    $("update-card").hidden = true;
  });
  on("cancel-update-btn", () => showUpdate(update));
  on("install-update-btn", installUpdate);

  function closePanel() {
    panelEpoch++;
    visible = false;
    clearTimeout(stateTimer);
    clearTimeout(quota.timer);
    clearTimeout(models.timer);
    showKey(false);
    confirmRotation(false);
    if (confirming && !installing) showUpdate(update);
  }

  function openPanel(useInitialState = false) {
    if (!invoke || visible) return;
    panelEpoch++;
    visible = true;
    if (useInitialState === true) refreshResources([quota, models]);
    else refresh();
    clearTimeout(stateTimer);
    stateTimer = setTimeout(poll, 10000);
    if (!checkedAtLaunch) {
      checkedAtLaunch = true;
      checkUpdate(true);
    }
  }

  window.addEventListener("keydown", (event) => {
    if (event.key !== "Escape" || event.defaultPrevented || event.isComposing) return;
    if (confirming && !installing) showUpdate(update);
    else if (!$("cancel-rotate-btn").hidden) confirmRotation(false);
    else if (page !== "home") openPage("home");
    else if (invoke) invoke("hide_popover").catch(() => {});
  });
  window.addEventListener("focus", openPanel);
  window.addEventListener("blur", closePanel);
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) closePanel();
    else if (document.hasFocus()) openPanel();
  });

  if (listen) {
    const subscribe = (name, fn) => listen(name, fn).catch(() => {});
    subscribe("panel-opened", openPanel);
    subscribe("panel-hidden", closePanel);
    subscribe("update-available", (event) => {
      checkVersion++;
      showUpdate(event.payload);
      $("body").scrollTop = 0;
    });
    subscribe("update-none", () => {
      checkVersion++;
      showUpdate(null);
      toast("已是最新版本");
    });
    subscribe("update-busy", () => toast("正在更新，完成前请勿退出"));
    subscribe("update-error", () => toast("检查更新失败，请检查网络"));
    subscribe("update-progress", (event) => {
      if (installing) progress(event.payload);
    });
  }
  if (!invoke) {
    setText("status-label", "预览模式 · 未连接本机服务");
    return;
  }
  controls();
  request("get_app_version").then((v) => setText("app-version", `v${v}`)).catch(() => {});
  // The native focus event can precede IPC listener registration. Trust its
  // visibility bit on first load unless a newer open/hide event already won.
  readState().then((changed) => {
    const shown = snap?.visible ?? (!document.hidden && (document.hasFocus?.() ?? true));
    if (!panelEpoch && shown) openPanel(changed !== null);
  });
})();
