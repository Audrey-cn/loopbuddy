const test = require("node:test");
const assert = require("node:assert/strict");
const {readFileSync} = require("node:fs");
const {join} = require("node:path");
const vm = require("node:vm");
const source = readFileSync(join(__dirname, "../ui/models.js"), "utf8");

function fixture() {
  const fields = new Map();
  function element(tag, cls, text = "") {
    const attrs = {};
    return {
      tag, cls, textContent: text, children: [], style: {}, value: "",
      classList: {add() {}},
      append(...nodes) { this.children.push(...nodes); },
      replaceChildren(...nodes) { this.children = nodes; },
      setAttribute(key, value) { attrs[key] = value; },
      getAttribute(key) { return attrs[key]; },
      addEventListener(event, handler) { this[event] = handler; },
    };
  }
  function $(id) {
    if (!fields.has(id)) fields.set(id, element("div"));
    return fields.get(id);
  }
  $("model-sort").value = "default";
  const snap = {variant: "cn"};
  const data = [
    {id: "a", discount_active: true, discount_end_at: "2099-03-02T00:00:00Z",
      supports_tools: true, supports_vision: true},
    {id: "b", supports_tools: true, discount_active: true, next_change_at: "2099-01-01T00:00:00Z"},
    {id: "c", supports_vision: true},
    {id: "d", discount_active: true, discount_end_at: "2000-01-01T00:00:00Z"},
  ];
  const window = {};
  const store = new Map();
  vm.runInNewContext(source, {window, localStorage: {
    getItem: (key) => store.get(key), setItem: (key, text) => store.set(key, text),
  }});
  const messages = [];
  const catalog = window.createCatalog({
    $, element, setText: (id, text) => { $(id).textContent = text; },
    dateTime: String, fmt: String, toast: (text) => messages.push(text),
    copy: async (id) => id !== "b", getSnap: () => snap, getModels: () => data,
  });
  catalog.render();
  const [toggle, chips, history, comparison] = $("catalog-tools").children;
  const rows = () => $("model-list").children;
  return {$, snap, data, catalog, rows, toggle, chips, history, comparison, messages};
}

test("filters intersect, favorites precede default order and stay region-scoped", () => {
  const {rows, toggle, chips, snap, catalog} = fixture();
  rows()[2].children[1].click();
  assert.equal(rows()[0].children[0].title, "复制模型 ID · c");
  toggle.click();
  for (const chip of chips.children.filter((btn) => ["视觉", "工具调用"].includes(btn.textContent))) {
    chip.click();
  }
  assert.equal(rows().length, 1);
  assert.equal(rows()[0].children[0].title, "复制模型 ID · a");
  snap.variant = "global";
  catalog.reset();
  catalog.render();
  assert.equal(rows()[0].children[1].textContent, "☆");
});

test("only active discount end dates appear and unknown capabilities remain distinct", () => {
  const {rows} = fixture();
  const meta = (i) => rows()[i].children[0].children[1].children[0].textContent;
  assert.match(meta(0), /优惠至 2099-03-02/);
  assert.equal(meta(1), "优惠中");
  assert.match(meta(3), /已结束/);
  const [, , toggle, , details] = rows()[0].children;
  assert.equal(details.hidden, true);
  toggle.click();
  assert.equal(details.hidden, false);
  assert.match(details.children[1].textContent, /推理 未知/);
});

test("comparison is limited to three and drops missing models on refresh", () => {
  const {rows, comparison, messages, data, catalog} = fixture();
  for (let i = 0; i < 4; i++) rows()[i].children[3].click();
  assert.match(messages[0], /最多对比 3/);
  assert.match(comparison.children[0].style.gridTemplateColumns, /repeat\(3/);
  data.shift();
  catalog.render();
  assert.match(comparison.children[0].style.gridTemplateColumns, /repeat\(2/);
  catalog.reset();
  catalog.render();
  assert.equal(comparison.hidden, true);
});

test("recent copies exclude failures and late completions from a previous account", async () => {
  const {rows, history, catalog} = fixture();
  for (const index of [0, 1, 2, 0]) await rows()[index].children[0].click();
  assert.deepEqual(history.children.map((node) => node.textContent), ["最近复制", "a", "c"]);
  const pending = rows()[3].children[0].click();
  catalog.reset();
  catalog.render();
  await pending;
  assert.equal(history.hidden, true);
});

test("completed models from this catalog take priority over recent copies", async () => {
  const {rows, history, catalog, snap} = fixture();
  await rows()[0].children[0].click();
  snap.recent_models = ["missing", "c", "a"];
  catalog.renderHistory();
  assert.deepEqual(history.children.map(node => node.textContent), ["最近使用","c","a"]);
});
