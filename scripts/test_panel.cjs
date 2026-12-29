// Run with node --test scripts/test_panel.cjs. Synthetic DOM + IPC only. No real account or network.
const test = require("node:test");
const assert = require("node:assert/strict");
const {readFileSync} = require("node:fs");
const {join} = require("node:path");
const vm = require("node:vm");
const html = readFileSync(join(__dirname, "../ui/index.html"), "utf8");
const js = ["models", "history", "app"].map(name => readFileSync(join(__dirname, `../ui/${name}.js`), "utf8")).join("\n");
const flush = () => new Promise((resolve) => setImmediate(resolve));
function pending() {
  let resolve, reject;
  const promise = new Promise((ok, fail) => { resolve = ok; reject = fail; });
  return {promise, resolve, reject};
}

const now = Date.parse("2026-01-02T01:00:00Z");
const after = (ms) => new Date(now + ms).toISOString();
const models = [
  {id: "alpha", name: "Alpha", rate: 1.5, effective_rate: 0.5, discount_active: true,
    max_input_tokens: 128000, max_output_tokens: 8000, supports_tools: true,
    badges: [{label: "优惠", active: true}, {label: "夜间", active: false}]},
  {id: "unknown", rate: null, supports_tools: null},
  {id: "beta", rate: 0, is_free: true, supports_vision: true},
];
const quota = {
  remaining: 15.5, total: 200, unit: "credits", reserved: 3, bonus: 50,
  next_expiry_at: after(86_400_000), expiring_amount: 5.5,
  packages: [{name: "套餐 A", remaining: 10, total: 200}, {name: "其他", unit: "GB", remaining: null, total: 5}],
};

// Exercise the shipped markup and script. This fixture models only DOM operations
// the panel uses and makes no claims about browser layout or native tray behavior.
function harness({focused = true, state = {}, handlers = {}} = {}) {
  let time = now, counter = 0;
  const timers = new Map(), calls = [], copied = [], events = {}, storage = new Map();
  const elements = {};
  class Node {
    constructor(tag) {
      this.tagName = tag.toUpperCase();
      this.children = [];
      this.attrs = {};
      this.handlers = {};
      this.style = {};
      this.value = "";
      this.text = "";
      this.className = "";
      this.classList = {
        toggle: (key, enabled) => {
          const names = new Set(this.className.split(" ").filter(Boolean));
          if (enabled) names.add(key);
          else names.delete(key);
          this.className = [...names].join(" ");
        },
        add: (key) => this.classList.toggle(key, true),
        remove: (key) => this.classList.toggle(key, false),
      };
    }
    get textContent() { return this.text + this.children.map((child) => child.textContent).join(""); }
    set textContent(value) { this.text = String(value); this.children = []; }
    set innerHTML(_) { throw Error("Unexpected HTML injection"); }
    getAttribute(key) { return this.attrs[key]; }
    setAttribute(key, value) { this.attrs[key] = String(value); }
    append(...items) { this.children.push(...items); }
    replaceChildren(...items) {
      this.children = items;
      if (this.tagName === "SELECT") this.value = items[0]?.value ?? "";
    }
    addEventListener(type, fn) { this.handlers[type] = fn; }
    emit(type, ev = {}) { this.handlers[type]?.(ev); }
    click() { if (!this.disabled) this.emit("click"); }
    focus() { document.activeElement = this; }
  }
  const document = new Node("document");
  document.createElement = (tag) => new Node(tag);
  document.hasFocus = () => focused;
  document.getElementById = (id) => {
    assert.ok(elements[id], "Panel element missing: " + id);
    return elements[id];
  };
  for (const [, tag, attrs, id] of html.matchAll(/<(\w+)([^>]*?\bid="([^"]+)"[^>]*)>/g)) {
    assert.ok(!elements[id], "Duplicate element: " + id);
    const n = elements[id] = new Node(tag);
    for (const [, key, value] of attrs.matchAll(/([\w-]+)="([^"]*)"/g)) n.setAttribute(key, value);
    n.hidden = /\bhidden\b/.test(attrs);
    n.disabled = /\bdisabled\b/.test(attrs);
  }
  elements["model-sort"].value = "default";
  elements["model-filter"].value = "all";
  const snap = {
    running: true, port: 18766, base_url: "http://127.0.0.1:18766/v1",
    api_key: "synthetic-value-for-panel-tests", variant: "cn", auto_start: true,
    account: {uid: "demo", region: "cn", nickname: "测试账号"},
    preferences: {tray_quota: false, low_credit_threshold: 100, expiry_days: 3},
    usage: {date: "2026-01-02", requests: 5, completed: 3, failed: 1, cancelled: 1,
      known_tokens: 5210, unknown_usage: 2, last_success_at: after(-3000)},
    metrics: {requests_total: 12, errors_total: 1}, ...state,
  };
  const ipc = {
    get_state: () => ({...snap}),
    get_app_version: () => "0.0.0",
    check_update: () => ({available: false}),
    refresh_models: () => models,
    refresh_quota: () => quota,
    set_variant: ({variant}) => Object.assign(snap, {variant}),
    set_preferences: ({preferences, autoStart}) => Object.assign(snap, {preferences, auto_start: autoStart}),
    toggle_server: ({enabled}) => Object.assign(snap, {running: enabled}),
    rotate_api_key: () => snap,
    hide_popover: () => {},
    ...handlers,
  };
  const window = new Node("window");
  window.__TAURI__ = {
    core: {invoke: async (command, args) => {
      calls.push({command, args});
      return ipc[command](args);
    }},
    event: {listen: async (event, callback) => { events[event] = (payload) => callback({payload}); }},
  };
  const env = {
    window, document,
    navigator: {clipboard: {writeText: async (s) => copied.push(s)}},
    localStorage: {getItem: (k) => storage.get(k) || null, setItem: (k, v) => storage.set(k, v)},
    Date: class extends Date { static now() { return time; } },
    setTimeout: (fn, ms) => { timers.set(++counter, {when: time + ms, fn}); return counter; },
    clearTimeout: (key) => timers.delete(key),
  };
  vm.runInNewContext(js, env, {filename: "ui/app.js"});
  async function tick(ms) {
    time += ms;
    for (const [id, t] of timers) {
      if (t.when > time) continue;
      timers.delete(id);
      t.fn();
      await flush();
    }
  }
  return {
    $: document.getElementById, ipc, snap, calls, copied, storage, events, window, tick, document,
    count: (name) => calls.filter((x) => x.command === name).length,
    click: async (id) => { elements[id].click(); await flush(); },
    text: (id) => elements[id].textContent,
  };
}

test("hidden startup stays idle, reopen coalesces focus and uses TTL", async () => {
  const h = harness({focused: false});
  await flush();
  assert.equal(h.count("get_state"), 1);
  assert.equal(h.count("refresh_models"), 0);
  assert.equal(h.count("refresh_quota"), 0);
  h.events["panel-opened"]();
  h.window.emit("focus");
  await flush();
  assert.equal(h.count("refresh_quota"), 1);
  assert.equal(h.count("refresh_models"), 1);
  await h.click("toggle-key-btn");
  assert.equal(h.text("api-key-display"), h.snap.api_key);
  h.events["panel-hidden"]();
  assert.ok(!h.text("api-key-display").includes(h.snap.api_key));
  await h.tick(20000);
  h.events["panel-opened"]();
  await flush();
  assert.equal(h.count("refresh_quota"), 1);
  h.events["panel-hidden"]();
  await h.tick(50000);
  assert.equal(h.count("get_state"), 3);
  h.events["panel-opened"]();
  await flush();
  assert.equal(h.count("refresh_quota"), 2);
});

test("quota settles separately and never shows a prior package or false success on failure", async () => {
  const slow = pending();
  const h = harness({handlers: {refresh_models: () => slow.promise}});
  await flush();
  assert.equal(h.text("quota-remaining"), "15.5");
  assert.match(h.text("quota-alert"), /偏低.*5.5.*到期/);
  assert.match(h.text("pkg-list"), /套餐 A.*— \/ 5 GB/);
  assert.match(h.text("models-stamp"), /刷新中/);
  slow.resolve(models);
  await flush();
  h.ipc.refresh_quota = async () => { throw Error("unavailable"); };
  h.ipc.refresh_models = async () => { throw Error("<b>raw payload</b>"); };
  await h.click("refresh-btn");
  assert.equal(h.text("pkg-list"), "");
  assert.equal(h.text("quota-remaining"), "—");
  assert.match(h.text("toast"), /额度、模型刷新失败/);
  assert.doesNotMatch(h.text("model-list"), /payload/);
  h.$("model-search").emit("input");
  assert.match(h.text("model-list"), /失败/);
});

test("late old-region and same-account replies cannot replace newer results", async () => {
  const a = pending(), b = pending();
  const h = harness({handlers: {refresh_quota: () => a.promise, refresh_models: () => b.promise}});
  await flush();
  h.ipc.refresh_models = () => [{id: "global-model"}];
  h.ipc.refresh_quota = () => ({remaining: 22});
  await h.click("var-global");
  a.resolve(quota);
  b.resolve(models);
  await flush();
  assert.equal(h.text("quota-remaining"), "22");
  assert.match(h.text("model-list"), /global-model/);
  assert.equal(h.$("var-global").getAttribute("aria-pressed"), "true");
  const slow = pending();
  h.ipc.refresh_quota = () => slow.promise;
  await h.click("refresh-quota-btn");
  h.ipc.refresh_quota = () => ({remaining: 33});
  await h.click("refresh-btn");
  slow.resolve(quota);
  await flush();
  assert.equal(h.text("quota-remaining"), "33");
});

test("model and quota schedule boundaries refresh once, hidden views never poll", async () => {
  const h = harness({handlers: {
    refresh_models: () => [{...models[0], next_change_at: after(1500)}],
    refresh_quota: () => ({...quota, next_expiry_at: after(2000)}),
  }});
  await flush();
  h.ipc.refresh_models = () => [{id: "next"}];
  h.ipc.refresh_quota = () => ({remaining: 0, total: 0});
  await h.tick(1501);
  assert.equal(h.count("refresh_models"), 2);
  assert.match(h.text("model-list"), /next/);
  await h.tick(500);
  assert.equal(h.text("quota-remaining"), "0");
  assert.match(h.text("quota-total"), /0 积分/);
  assert.equal(h.$("quota-bar").hidden, true);
  h.events["panel-hidden"]();
  await h.tick(3600000);
  assert.equal(h.count("refresh_quota"), 2);
});

test("hung command releases refresh control, ignores late results, login recovery resets scope", async () => {
  const slow = pending();
  const h = harness({handlers: {refresh_models: () => slow.promise}});
  await flush();
  await h.tick(46000);
  assert.equal(h.$("refresh-btn").disabled, false);
  assert.match(h.text("models-stamp"), /失败/);
  h.snap.account = null;
  await h.click("refresh-btn");
  slow.resolve(models);
  await flush();
  assert.match(h.text("notice-text"), /登录/);
  assert.equal(h.text("pkg-list"), "");
  assert.doesNotMatch(h.text("model-list"), /alpha/);
  h.snap.account = {uid: "new"};
  h.ipc.refresh_models = () => models;
  await h.click("retry-btn");
  assert.match(h.text("model-list"), /alpha/);
  assert.equal(h.$("notice").hidden, true);
});

test("capabilities require explicit true, unknown rates sort last and favorites are region-scoped", async () => {
  const h = harness();
  await flush();
  const rows = () => h.$("model-list").children;
  const choose = (id, option) => { h.$(id).value = option; h.$(id).emit("change"); };
  choose("model-sort", "asc");
  assert.match(rows()[0].textContent, /beta/);
  choose("model-sort", "desc");
  assert.match(rows()[2].textContent, /unknown/);
  choose("model-filter", "tools");
  assert.equal(rows().length, 1);
  assert.match(rows()[0].textContent, /128K.*未生效/);
  const [copyButton, favorite] = rows()[0].children;
  assert.equal(copyButton.tagName, "BUTTON");
  copyButton.click();
  favorite.click();
  assert.equal(favorite.getAttribute("aria-pressed"), "true");
  assert.deepEqual(h.copied, ["alpha"]);
  assert.deepEqual([...h.storage.values()], ['["alpha"]']);
  choose("model-filter", "all");
  await h.click("favorites-btn");
  assert.equal(rows().length, 1);
  await h.click("var-global");
  assert.match(h.text("model-list"), /没有匹配/);
  await h.click("var-cn");
  assert.match(h.text("model-list"), /alpha/);
});

test("local doctor, Dispatch copies and usage are distinct from upstream testing", async () => {
  const h = harness({handlers: {doctor: () => ({ok: false, checks: [
    {label: "本机服务", status: "error", detail: "端口冲突", action: "更改端口"},
  ]})}});
  await flush();
  await h.click("doctor-btn");
  assert.match(h.text("checks"), /异常.*更改端口/);
  h.window.emit("keydown", {key: "Escape"});
  assert.equal(h.$("home").hidden, false);
  await h.click("dispatch-btn");
  for (const id of ["dispatch-url-btn", "dispatch-model-btn", "dispatch-key-btn"]) await h.click(id);
  assert.deepEqual(h.copied, [h.snap.base_url, "alpha", h.snap.api_key]);
  assert.equal(h.count("refresh_models"), 1);
  assert.match(h.text("usage-btn"), /今日 5.*5,210/);
  assert.equal(h.text("usage-unknown"), "2");
  assert.equal(h.text("req-count"), "12");
});

test("settings validate integers, port failures preserve the active port, rotation needs confirmation", async () => {
  const h = harness({handlers: {set_port: () => { throw Error("busy"); }}});
  await flush();
  await h.click("settings-btn");
  h.$("low-threshold").value = "0.5";
  await h.click("save-settings-btn");
  assert.equal(h.count("set_preferences"), 0);
  h.$("low-threshold").value = "0";
  h.$("expiry-days").value = "0";
  h.$("auto-start").checked = false;
  h.$("tray-quota").checked = true;
  await h.click("save-settings-btn");
  assert.equal(h.snap.auto_start, false);
  assert.equal(h.snap.running, true);
  assert.equal(h.snap.preferences.tray_quota, true);
  assert.equal(h.$("quota-alert").hidden, true);
  h.$("port-input").value = "20000";
  await h.click("apply-port-btn");
  assert.equal(h.$("port-input").value, "18766");
  await h.click("rotate-key-btn");
  await h.click("cancel-rotate-btn");
  assert.equal(h.count("rotate_api_key"), 0);
  await h.click("rotate-key-btn");
  await h.click("rotate-key-btn");
  assert.equal(h.count("rotate_api_key"), 1);
});

test("updates bind confirmation to the displayed version and re-prompt on change", async () => {
  const release = {currentVersion: "1", version: "2", available: true};
  const h = harness({handlers: {
    check_update: () => ({...release}),
    install_update_and_restart: () => { release.version = "3"; throw Error("UPDATE_CHANGED"); },
  }});
  await flush();
  await h.click("install-update-btn");
  assert.equal(h.count("install_update_and_restart"), 0);
  await h.click("install-update-btn");
  const cmd = h.calls.find((c) => c.command === "install_update_and_restart");
  assert.equal(cmd.args.expectedVersion, "2");
  assert.match(h.text("update-title-text"), /v3/);
  assert.match(h.text("update-status"), /重新确认/);
  await h.click("install-update-btn");
  assert.equal(h.count("install_update_and_restart"), 1);
});

test("manual update channel offers the releases page only", async () => {
  const h = harness({state: {update_mode: "manual", usage: null}, handlers: {
    check_update: () => ({available: true, version: "2"}), open_releases: () => {},
  }});
  await flush();
  assert.match(h.text("usage-btn"), /不可用/);
  assert.match(h.text("install-update-btn"), /下载页/);
  await h.click("install-update-btn");
  assert.equal(h.count("open_releases"), 1);
  assert.equal(h.count("install_update_and_restart"), 0);
});

test("native visible flag covers a missed open event and hidden windows skip remote reads", async () => {
  const shown = harness({focused: false, state: {visible: true}});
  const hidden = harness({focused: true, state: {visible: false}});
  await flush();
  assert.equal(shown.count("refresh_models"), 1);
  assert.equal(hidden.count("refresh_models"), 0);
  assert.equal(hidden.count("check_update"), 0);
});

test("switching enterprise under one account invalidates pending results", async () => {
  const slow = pending();
  const h = harness({handlers: {refresh_quota: () => slow.promise}});
  await flush();
  h.snap.account.enterprise_id = "other";
  h.ipc.refresh_quota = () => ({remaining: 0.001, unit: "credits"});
  await h.tick(10000);
  slow.resolve(quota);
  await flush();
  assert.equal(h.text("quota-remaining"), "<0.01");
  assert.equal(h.text("pkg-list"), "");
});

test("a mismatched installer falls back to manual download only until the next check", async () => {
  const h = harness({handlers: {
    check_update: () => ({available: true, version: "2"}),
    install_update_and_restart: () => { throw Error("UPDATE_MANUAL"); },
    open_releases: () => {},
  }});
  await flush();
  await h.click("install-update-btn");
  await h.click("install-update-btn");
  assert.match(h.text("install-update-btn"), /下载页/);
  await h.click("install-update-btn");
  assert.equal(h.count("open_releases"), 1);
  await h.click("check-update-btn");
  assert.match(h.text("install-update-btn"), /下载并重启/);
});

test("open panel refreshes after one minute, keeps keyboard focus and avoids retry loops", async () => {
  const h = harness();
  await flush();
  const firstButton = h.$("model-list").children[0].children[0];
  firstButton.focus();
  for (let i = 0; i < 6; i++) await h.tick(10000);
  assert.equal(h.count("refresh_models"), 2);
  assert.equal(h.count("refresh_quota"), 2);
  assert.equal(h.$("model-list").children[0].children[0], firstButton);
  h.ipc.refresh_quota = () => { throw Error("offline"); };
  await h.tick(60000);
  assert.equal(h.count("refresh_quota"), 3);
  await h.tick(60000);
  assert.equal(h.count("refresh_quota"), 3);
  assert.equal(h.count("refresh_models"), 4);
  assert.match(h.text("quota-stamp"), /失败/);
});

test("exact previous-region 10 cannot overwrite the current 20 or its package", async () => {
  const cn = pending(), oldModels = pending();
  const h = harness({handlers:{refresh_models: () => oldModels.promise, refresh_quota: () => cn.promise}});
  await flush();
  h.ipc.refresh_quota = () => ({remaining:20,packages:[{name:"global plan"}]});
  h.ipc.refresh_models = () => [{id:"global-sample"}];
  await h.click("var-global");
  assert.equal(h.text("quota-remaining"), "20");
  cn.resolve({remaining:10,packages:[{name:"cn plan"}]});
  oldModels.resolve([{id:"cn-sample"}]);
  await flush();
  assert.equal(h.text("quota-remaining"), "20");
  assert.match(h.text("pkg-list"), /global plan/);
  assert.match(h.text("model-list"), /global-sample/);
  assert.equal(h.$("dispatch-model").value, "global-sample");
});

test("a failed statistics write cannot be mistaken for a complete bill", async () => {
  const h = harness();
  await flush();
  h.snap.usage = {...h.snap.usage, incomplete: true};
  await h.tick(10000);
  assert.match(h.text("usage-btn"), /不完整/);
  assert.match(h.text("usage-date"), /不完整/);
});

test("earlier package reset triggers an independent refresh before the account reset", async () => {
  const h = harness({handlers: {
    refresh_quota: () => ({...quota, reset_time: after(86400000), packages:[{name:"A",reset_time:after(2000)}]}),
  }});
  await flush();
  h.ipc.refresh_quota = () => ({remaining:220});
  await h.tick(2100);
  assert.equal(h.text("quota-remaining"), "220");
  assert.equal(h.count("refresh_models"), 1);
});

test("failed update that also fails to restart the listener shows the service recovery step", async () => {
  const h = harness({handlers:{
    check_update: () => ({available: true, version: "2"}),
    install_update_and_restart: () => { h.snap.running = false; throw Error("UPDATE_RESTORE_FAILED"); },
  }});
  await flush();
  await h.click("install-update-btn");
  await h.click("install-update-btn");
  assert.match(h.text("status-label"), /已停止/);
  assert.match(h.text("update-status"), /自检/);
});

test("first-run setup groups all three copies and feedback stays on the control", async () => {
  const h = harness();
  await flush();
  assert.equal(h.$("welcome").hidden, false);
  await h.click("first-connect");
  assert.equal(h.$("welcome").hidden, true);
  assert.equal(h.$("direct").hidden, false);
  for (const id of ["copy-url-btn", "copy-key-btn", "direct-model-btn"]) {
    await h.click(id);
    assert.match(h.$(id).className, /copied/);
  }
  assert.deepEqual(h.copied, [h.snap.base_url, h.snap.api_key, "alpha"]);
  assert.equal(h.text("toast"), "");
  await h.tick(1600);
  assert.doesNotMatch(h.$("copy-url-btn").className, /copied/);
  await h.click("connect-btn");
  h.window.emit("keydown", {key: "k", ctrlKey: true, preventDefault() {}});
  assert.equal(h.document.activeElement, h.$("model-search"));
  await h.click("dispatch-btn");
  await h.click("back-btn");
  assert.equal(h.$("welcome").hidden, true);
});

test("quota-only avoids catalog reads on open, timer and manual refresh", async () => {
  const h = harness({state:{running:false, preferences:{quota_only:true, tray_service:true}}});
  await flush();
  assert.equal(h.$("catalog").hidden, true);
  assert.equal(h.$("connect").hidden, true);
  assert.equal(h.$("power-wrap").hidden, true);
  await h.tick(61000);
  await h.click("refresh-btn");
  assert.equal(h.count("refresh_models"), 0);
  assert.equal(h.count("refresh_quota"), 3);
  await h.click("settings-btn");
  assert.equal(h.$("tray-service").checked, true);
  h.$("only-quota").checked = false;
  await h.click("save-settings-btn");
  assert.equal(h.count("refresh_models"), 1);
  assert.equal(h.$("catalog").hidden, false);
  assert.equal(h.count("toggle_server"), 0);
});

test("verification is explicit, single-flight, cancelled on blur and tied to choice", async () => {
  const answer = pending();
  const h = harness({handlers:{verify_model: () => answer.promise}});
  await flush();
  await h.click("first-connect");
  await h.click("verify-btn");
  assert.match(h.text("verify-warning"), /alpha.*消耗积分/);
  h.window.emit("blur");
  await h.click("verify-send");
  assert.equal(h.count("verify_model"), 0);
  h.window.emit("focus");
  await flush();
  await h.click("verify-btn");
  await h.click("verify-send");
  await h.click("verify-send");
  assert.equal(h.count("verify_model"), 1);
  assert.equal(h.calls.find(x => x.command === "verify_model").args.model, "alpha");
  h.$("direct-model").value = "beta";
  h.$("direct-model").emit("change");
  answer.resolve();
  await flush();
  assert.doesNotMatch(h.text("verify-state"), /已收到/);
  await h.click("verify-btn");
  await h.click("verify-send");
  assert.match(h.text("verify-state"), /已收到/);
  assert.equal(h.count("verify_model"), 2);
});

test("quota distinguishes no login, zero, unknown and a future expiry beyond warning days", async () => {
  const h = harness({handlers:{refresh_quota:()=>({...quota,remaining:0,next_expiry_at:after(10*86400000)})}});
  await flush();
  assert.match(h.text("cycle"), /用完.*到期/);
  h.ipc.refresh_quota = () => ({remaining:null});
  await h.click("refresh-quota-btn");
  assert.match(h.text("cycle"), /未提供/);
  h.snap.account = null;
  await h.click("retry-btn");
  assert.equal(h.$("balance").hidden, true);
  assert.equal(h.$("catalog").hidden, true);
  assert.match(h.text("notice-text"), /登录/);
});

test("history is read on demand, doctor recovery opens settings without testing chat", async () => {
  const h = harness({handlers:{usage_history:()=>[],doctor:()=>({ok:false,checks:[
    {id:"server",label:"服务",status:"error",action:"检查端口"}
  ]})}});
  await flush();
  assert.equal(h.count("usage_history"), 0);
  await h.click("usage-btn");
  assert.equal(h.count("usage_history"), 1);
  assert.match(h.text("usage-history"), /暂不可用/);
  await h.click("doctor-btn");
  h.$("checks").children[0].children.at(-1).click();
  assert.equal(h.$("settings").hidden, false);
  assert.equal(h.count("verify_model"), 0);
});
