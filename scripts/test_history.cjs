const test = require("node:test");
const assert = require("node:assert/strict");
const {readFileSync} = require("node:fs");
const {join} = require("node:path");
const vm = require("node:vm");

test("history displays missing, zero and partial counts and clears stale rows on error", () => {
  const createElement = tag => ({
    tag,
    children: [],
    style: {},
    attrs: {},
    append(...nodes) { this.children.push(...nodes); },
    replaceChildren(...nodes) { this.children = nodes; },
    setAttribute(name, value) { this.attrs[name] = value; },
    set textContent(text) { this.children = []; this.text = text; },
  });
  const root = createElement("section");
  const document = {createElement, getElementById: id => id === "usage-history" ? root : null};
  const window = {};
  vm.runInNewContext(readFileSync(join(__dirname, "../ui/history.js"), "utf8"), {window, document});
  const rows = [null, 0, 5, 10, 1, null, 4].map((requests, i) => ({
    requests, date: "2026-01-0" + (i + 1), incomplete: i === 2,
  }));
  window.renderHistory(rows);
  const list = root.children[1];
  assert.equal(list.children.length, 7);
  const cells = i => list.children[i].children;
  assert.equal(cells(0)[2].text, "无记录");
  assert.equal(cells(1)[2].text, "0 次");
  assert.equal(cells(2)[2].text, "5 次 · 不完整");
  assert.equal(cells(2)[1].children[0].style.width, "50%");
  assert.equal(cells(3)[1].children[0].style.width, "100%");
  assert.equal(cells(6)[0].attrs.datetime, "2026-01-07");
  window.renderHistory(null);
  assert.equal(root.children.length, 0);
  assert.match(root.text, /暂不可用/);
});
