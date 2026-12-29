const test = require("node:test");
const assert = require("node:assert/strict");
const vm = require("node:vm");
const script = require("node:fs").readFileSync(require("node:path").join(__dirname, "../ui/popup.js"), "utf8");

function setup() {
  const calls = [];
  const frames = [];
  const button = {
    setAttribute(key, value) { this[key] = value; },
    addEventListener(name, fn) { this[name] = fn; },
  };
  const child = {
    bottom: 250,
    getClientRects: () => [{}],
    getBoundingClientRect() { return { bottom: this.bottom }; },
  };
  const body = { children: [child], scrollTop: 0, getBoundingClientRect: () => ({ top: 50 }) };
  const window = {
    __TAURI__: { core: { invoke(name, args) {
      calls.push([name, args.height ?? args.pinned]);
      return Promise.resolve(args.pinned);
    } } },
    addEventListener(name, fn) { this[name] = fn; },
  };
  const document = {
    getElementById: id => id === "pin-btn" ? button : body,
    querySelector: selector => ({ getBoundingClientRect: () => ({ height: selector === ".head" ? 50 : 40 }) }),
  };
  let resize;
  vm.runInNewContext(script, {
    window, document,
    getComputedStyle: () => ({ paddingTop: "0px", paddingBottom: "9px", marginBottom: "2px" }),
    requestAnimationFrame: fn => frames.push(fn),
    ResizeObserver: class {
      constructor(fn) { resize = fn; }
      observe() {}
    },
  });
  return { window, body, child, button, calls, resize, flush: () => frames.shift()() };
}

test("滚动和重排不重复请求，收起内容与重新打开时重新测量", () => {
  const { window, body, child, calls, resize, flush } = setup();
  flush();
  body.scrollTop = 100;
  child.bottom = 150;
  resize();
  window.resize();
  flush();
  child.bottom = 120;
  resize();
  flush();
  window.focus();
  flush();
  assert.deepEqual(calls, [["fit_panel", 301], ["fit_panel", 271], ["fit_panel", 271]]);
});

test("固定只持续到隐藏，隐藏前发出的请求不能恢复固定", async () => {
  const { window, button, calls } = setup();
  await button.click();
  assert.equal(window.popup.isPinned(), true);
  assert.equal(button["aria-pressed"], "true");
  window.popup.reset();
  const request = button.click();
  window.popup.reset();
  await request;
  assert.equal(window.popup.isPinned(), false);
  assert.equal(button["aria-pressed"], "false");
  assert.deepEqual(calls, [["set_pinned", true], ["set_pinned", true]]);
});
