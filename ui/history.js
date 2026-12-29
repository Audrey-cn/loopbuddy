window.renderHistory = (rows) => {
  const container = document.getElementById("usage-history");
  if (!container) return;
  if (!Array.isArray(rows) || rows.length !== 7) {
    container.textContent = "近 7 天用量暂不可用";
    return;
  }

  const element = (tag, text) => {
    const node = document.createElement(tag);
    node.textContent = text;
    return node;
  };
  const heading = element("h3", "近 7 天 · 本机请求");
  const list = document.createElement("ul");
  list.setAttribute("aria-label", "每日请求次数");
  const peak = Math.max(1, ...rows.map(day => day.requests ?? 0));
  for (const day of rows) {
    const item = document.createElement("li");
    const date = element("time", day.date.slice(5));
    date.setAttribute("datetime", day.date);
    const track = document.createElement("span");
    track.className = "history-track";
    track.setAttribute("aria-hidden", "true");
    const bar = document.createElement("span");
    bar.style.width = (day.requests ?? 0) / peak * 100 + "%";
    track.append(bar);
    const count = day.requests == null ? "无记录" : day.requests.toLocaleString("zh-CN") + " 次";
    item.append(date, track, element("span", count + (day.incomplete ? " · 不完整" : "")));
    list.append(item);
  }
  const scope = element("p", "本机按自然日保存近 7 天汇总，含今天。历史仅记录请求数、已知 tokens 和用量未知次数。");
  scope.className = "hint";
  container.replaceChildren(heading, list, scope);
};
