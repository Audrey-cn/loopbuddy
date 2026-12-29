(() => {
  const invoke = window.__TAURI__?.core?.invoke;
  const button = document.getElementById("pin-btn");
  const body = document.getElementById("body");
  const header = document.querySelector(".head");
  const footer = document.querySelector(".foot");
  let pinned = false;
  let generation = 0;
  let frame = 0;
  let lastHeight = 0;

  function renderPin() {
    button.setAttribute("aria-pressed", String(pinned));
    button.title = pinned ? "取消固定" : "临时固定窗口";
    button.setAttribute("aria-label", button.title);
  }

  function reset() {
    generation++;
    pinned = false;
    button.disabled = !invoke;
    renderPin();
    lastHeight = 0;
  }

  button.addEventListener("click", async () => {
    const current = generation;
    button.disabled = true;
    try {
      const result = await invoke("set_pinned", { pinned: !pinned });
      if (current === generation) {
        pinned = result;
        renderPin();
      }
    } catch {
      if (current === generation) button.title = "固定状态更新失败，请重试";
    } finally {
      if (current === generation) button.disabled = false;
    }
  });

  function measure() {
    const style = getComputedStyle(body);
    const padding = parseFloat(style.paddingTop) + parseFloat(style.paddingBottom);
    let bottom = 0;
    for (const child of body.children) {
      if (!child.getClientRects().length) continue;
      const margin = parseFloat(getComputedStyle(child).marginBottom);
      bottom = Math.max(bottom, child.getBoundingClientRect().bottom + margin);
    }
    const content = bottom - body.getBoundingClientRect().top + body.scrollTop;
    return Math.ceil(header.getBoundingClientRect().height + footer.getBoundingClientRect().height
      + Math.max(0, content) + padding);
  }

  function schedule() {
    if (!invoke || frame) return;
    frame = requestAnimationFrame(() => {
      frame = 0;
      const height = measure();
      if (height === lastHeight || height <= 0) return;
      lastHeight = height;
      invoke("fit_panel", { height }).catch(() => {
        if (lastHeight === height) lastHeight = 0;
      });
    });
  }

  function fit() {
    lastHeight = 0;
    schedule();
  }

  window.popup = { isPinned: () => pinned, reset, fit };
  reset();
  const observer = new ResizeObserver(schedule);
  observer.observe(header);
  observer.observe(footer);
  for (const child of body.children) observer.observe(child);
  window.addEventListener("focus", fit);
  window.addEventListener("resize", schedule);
  schedule();
})();
