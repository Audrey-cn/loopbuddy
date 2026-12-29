"use strict";

window.createCatalog = function ({$, element, setText, fmt, dateTime, toast, copy, getSnap, getModels}) {
  const capabilities = {tools: "工具调用", vision: "视觉", reasoning: "推理"};
  const filters = {free: "免费", discount: "优惠中", ...capabilities, long: "≥128K"};
  const rate = (m) => m.effective_rate ?? m.rate;
  const rateLabel = (r) => {
    if (!Number.isFinite(r)) return "倍率未知";
    return r > 0 && r < 0.005 ? "<0.005x" : `${r.toFixed(2)}x`;
  };
  const price = (m) => m.is_free ? "免费" : rateLabel(rate(m));
  const context = (n) => n >= 1000 && n % 1000 === 0 ? `${n / 1000}K` : fmt(n);
  const favoriteKey = () => `loopbuddy.favorites.${getSnap()?.variant}`;
  const sessionFavorites = new Map();
  const selected = new Set();
  const expanded = new Set();
  const comparing = new Set();
  let favorites = new Set();
  let recent = [];
  let emptyMessage = "等待加载模型列表…";

  function readFavorites() {
    if (sessionFavorites.has(favoriteKey())) return sessionFavorites.get(favoriteKey());
    try {
      const stored = JSON.parse(localStorage.getItem(favoriteKey()));
      return new Set(Array.isArray(stored) ? stored.filter((id) => typeof id === "string") : []);
    } catch {
      return new Set();
    }
  }

  function button(cls, label, action) {
    const btn = element("button", cls, label);
    btn.type = "button";
    btn.addEventListener("click", action);
    return btn;
  }

  const chips = element("div", "catalog-chips");
  const history = element("div", "catalog-history");
  const comparison = element("div", "catalog-compare");
  const filterButtons = new Map();
  for (const [key, label] of Object.entries(filters)) {
    const btn = button("", label, () => {
      if (selected.has(key)) selected.delete(key);
      else selected.add(key);
      $("model-filter").value = selected.size === 1 ? [...selected][0] : "all";
      refresh();
    });
    filterButtons.set(key, btn);
    chips.append(btn);
  }
  const toggle = button("catalog-toggle", "组合筛选", () => {
    chips.hidden = !chips.hidden;
    toggle.setAttribute("aria-expanded", String(!chips.hidden));
  });
  chips.hidden = true;
  toggle.setAttribute("aria-expanded", "false");
  const hint = element("span", "catalog-copy-hint", "点模型名复制 ID");
  $("catalog-tools").replaceChildren(toggle, chips, history, comparison, hint);

  function matches(m, key) {
    if (key === "free") return m.is_free;
    if (key === "discount") return m.discount_active;
    if (key === "long") return m.max_input_tokens >= 128000;
    return m[`supports_${key}`] === true;
  }

  function filteredModels(data) {
    const query = $("model-search").value.trim().toLowerCase();
    const sort = $("model-sort").value;
    const onlyFavorites = $("favorites-btn").getAttribute("aria-pressed") === "true";
    const results = data.filter((m) =>
      (!onlyFavorites || favorites.has(m.id)) &&
      (!query || `${m.name || ""} ${m.id}`.toLowerCase().includes(query)) &&
      [...selected].every((key) => matches(m, key)));
    const score = sort === "context" ? (m) => m.max_input_tokens : rate;
    return results.sort((a, b) => {
      const pinned = Number(favorites.has(b.id)) - Number(favorites.has(a.id));
      if (pinned || sort === "default") return pinned;
      const x = score(a), y = score(b);
      if (Number.isFinite(x) !== Number.isFinite(y)) return Number.isFinite(x) ? -1 : 1;
      return (sort === "asc" ? x - y : y - x) || a.id.localeCompare(b.id);
    });
  }

  function favoriteButton(m) {
    const btn = button("favorite", "", () => {
      if (favorites.has(m.id)) favorites.delete(m.id);
      else favorites.add(m.id);
      try {
        localStorage.setItem(favoriteKey(), JSON.stringify([...favorites]));
      } catch {
        sessionFavorites.set(favoriteKey(), favorites);
        toast("本地存储不可用，收藏仅本次有效");
      }
      paint();
      refresh();
      if ($("favorites-btn").getAttribute("aria-pressed") === "true") $("favorites-btn").focus();
      else findRow(m.id)?.children[1].focus?.();
    });
    function paint() {
      const checked = favorites.has(m.id);
      btn.textContent = checked ? "★" : "☆";
      btn.setAttribute("aria-pressed", String(checked));
      btn.title = checked ? "取消收藏" : "收藏";
      btn.setAttribute("aria-label", `${btn.title} ${m.id}`);
    }
    paint();
    return btn;
  }

  function copyButton(m, cls, label) {
    const btn = button(cls, label, async () => {
      const session = recent;
      if (await copy(m.id, `模型 ID · ${m.id}`, btn) && session === recent) {
        const index = recent.indexOf(m.id);
        if (index >= 0) recent.splice(index, 1);
        recent.unshift(m.id);
        recent.length = Math.min(recent.length, 3);
        renderHistory();
      }
    });
    btn.title = `复制模型 ID · ${m.id}`;
    btn.setAttribute("aria-label", btn.title);
    return btn;
  }

  // Preserve the distinguishing version suffix. The complete ID stays in the tooltip and details.
  const compactId = (id) => id.length > 22 ? id.slice(0, 10) + "…" + id.slice(-9) : id;
  function renderHistory() {
    const byId = new Map((getModels() || []).map((m) => [m.id, m]));
    const used = (getSnap()?.recent_models || []).filter(id => byId.has(id));
    const entries = (used.length ? used : recent).filter((id) => byId.has(id)).map((id) => copyButton(byId.get(id), "", compactId(id)));
    history.hidden = !entries.length;
    history.replaceChildren(element("span", "", used.length ? "最近使用" : "最近复制"), ...entries);
  }

  function capability(m, key) {
    const value = m[`supports_${key}`];
    return value === true ? "支持" : value === false ? "不支持" : "未知";
  }

  function deadline(m) {
    const end = Date.parse(m.discount_end_at);
    if (!m.discount_active || !Number.isFinite(end)) return "";
    return end > Date.now() ? `优惠至 ${dateTime(m.discount_end_at)}` : "优惠已结束，请刷新";
  }

  function findRow(id) {
    return Array.from($("model-list").children).find(row => row.modelId === id);
  }

  function compareButton(m) {
    const checked = comparing.has(m.id);
    const btn = button("catalog-select", checked ? "移除" : "对比", () => {
      if (comparing.has(m.id)) comparing.delete(m.id);
      else if (comparing.size < 3) comparing.add(m.id);
      else return toast("最多对比 3 款模型");
      refresh();
      findRow(m.id)?.children[3].focus?.({preventScroll: true});
      if (comparing.size >= 2) comparison.scrollIntoView?.({block: "nearest"});
    });
    btn.setAttribute("aria-label", `${btn.textContent} ${m.id}`);
    btn.setAttribute("aria-pressed", String(checked));
    return btn;
  }

  function renderComparison(data) {
    const byId = new Map(data.map((m) => [m.id, m]));
    for (const id of comparing) if (!byId.has(id)) comparing.delete(id);
    comparison.hidden = !comparing.size;
    if (!comparing.size) return;
    const models = [...comparing].map((id) => byId.get(id));
    const grid = element("div", "catalog-grid");
    grid.style.gridTemplateColumns = `64px repeat(${models.length}, minmax(0, 1fr))`;
    grid.append(element("span", "", "模型"));
    for (const m of models) {
      const head = element("div", "", compactId(m.id));
      head.title = m.id;
      head.append(compareButton(m));
      grid.append(head);
    }
    if (models.length > 1) {
      const rows = [
        ["倍率", price], ["输入", (m) => context(m.max_input_tokens)],
        ["输出", (m) => context(m.max_output_tokens)],
        ...Object.entries(capabilities).map(([key, label]) => [label, (m) => capability(m, key)]),
      ];
      for (const [label, value] of rows) {
        grid.append(element("span", "", label));
        for (const m of models) grid.append(element("span", "", value(m)));
      }
    }
    comparison.replaceChildren(grid);
    if (models.length === 1) comparison.append(element("p", "", "再选 1–2 款模型对比"));
  }

  function modelRow(m) {
    const item = element("li", "model-item");
    item.modelId = m.id;
    const btn = copyButton(m, "model-copy");
    const title = element("span");
    const amount = element("span", "model-rate", price(m));
    if (m.discount_active || m.is_free) amount.classList.add("positive");
    title.append(element("span", "model-name", m.name || m.id), amount);
    const meta = element("span", "model-meta");
    if (!m.discount_active) {
      for (const [key, label] of Object.entries(capabilities)) {
        if (m[`supports_${key}`] === true) meta.append(element("span", "", label));
      }
    }
    if (m.max_input_tokens) meta.append(element("span", "", `${context(m.max_input_tokens)} 输入`));
    const end = deadline(m);
    if (end) meta.append(element("span", "catalog-end", end));
    else if (m.discount_active) meta.append(element("span", "model-badge", "优惠中"));
    btn.append(title, meta);
    btn.setAttribute("aria-label", `复制模型 ID ${m.id}，${btn.textContent}`);

    const info = element("div", "catalog-details");
    info.append(element("div", "model-id", m.id));
    const facts = [m.vendor, `${context(m.max_output_tokens)} 输出`];
    if (m.discount_active && Number.isFinite(m.rate)) facts.push(`原倍率 ${rateLabel(m.rate)}`);
    for (const [key, label] of Object.entries(capabilities)) facts.push(`${label} ${capability(m, key)}`);
    info.append(element("p", "", facts.filter(Boolean).join(" · ")));
    if (m.description) info.append(element("p", "", m.description));
    for (const badge of m.badges || []) {
      const label = badge.active ? badge.label : `${badge.label} · 未生效`;
      info.append(element("p", "", badge.text ? `${label} · ${badge.text}` : label));
    }
    const details = button("catalog-detail-toggle", "", () => {
      if (expanded.has(m.id)) expanded.delete(m.id);
      else expanded.add(m.id);
      paintDetails();
    });
    function paintDetails() {
      info.hidden = !expanded.has(m.id);
      details.textContent = info.hidden ? "详情" : "收起";
      details.setAttribute("aria-expanded", String(!info.hidden));
      details.setAttribute("aria-label", `${details.textContent} ${m.id}`);
    }
    paintDetails();
    item.append(btn, favoriteButton(m), details, compareButton(m), info);
    return item;
  }

  function refresh() {
    const data = getModels() || [];
    const results = filteredModels(data);
    setText("model-count", results.length === data.length ? data.length : `${results.length}/${data.length}`);
    toggle.textContent = selected.size ? `组合筛选 · ${selected.size}` : "组合筛选";
    for (const [key, btn] of filterButtons) btn.setAttribute("aria-pressed", String(selected.has(key)));
    renderHistory();
    renderComparison(data);
    const empty = data.length ? "没有匹配的模型，请调整筛选条件" : emptyMessage;
    $("model-list").replaceChildren(...(results.length ? results.map(modelRow) : [element("li", "model-empty", empty)]));
  }

  function render(message) {
    emptyMessage = message || "暂无可用模型";
    refresh();
  }

  function reset() {
    favorites = readFavorites();
    recent = [];
    expanded.clear();
    comparing.clear();
  }

  $("model-search").addEventListener("input", refresh);
  $("model-sort").addEventListener("change", refresh);
  $("model-filter").addEventListener("change", () => {
    selected.clear();
    const key = $("model-filter").value;
    if (key !== "all") selected.add(key);
    refresh();
  });
  $("favorites-btn").addEventListener("click", () => {
    const checked = $("favorites-btn").getAttribute("aria-pressed") !== "true";
    $("favorites-btn").setAttribute("aria-pressed", String(checked));
    setText("favorites-btn", checked ? "★" : "☆");
    refresh();
  });
  reset();
  return {render, reset, renderHistory};
};
