const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");
const vm = require("node:vm");

const source = fs.readFileSync(`${__dirname}/content.js`, "utf8");

function target() {
  const listeners = new Map();
  const classes = new Set();
  return {
    listeners,
    style: {},
    offsetWidth: 120,
    offsetHeight: 28,
    addEventListener(type, fn) {
      if (!listeners.has(type)) listeners.set(type, []);
      listeners.get(type).push(fn);
    },
    classList: {
      add(name) { classes.add(name); },
      remove(name) { classes.delete(name); },
      contains(name) { return classes.has(name); },
      toggle(name, force) { force ? classes.add(name) : classes.delete(name); },
    },
    setPointerCapture() {},
    getBoundingClientRect() {
      return { left: Number.parseFloat(this.style.left) - this.offsetWidth, top: Number.parseFloat(this.style.top), right: Number.parseFloat(this.style.left), bottom: Number.parseFloat(this.style.top) + this.offsetHeight };
    },
    querySelector() { return { textContent: "" }; },
    matches() { return true; },
  };
}

async function overlay({ panelHeight = 180 } = {}) {
  const documentListeners = new Map();
  const btn = target(), wrap = target(), panel = target();
  panel.offsetWidth = 320;
  panel.offsetHeight = panelHeight;
  Object.defineProperty(panel, "offsetHeight", { get: () => Math.min(panelHeight, Number.parseFloat(panel.style.maxHeight) || panelHeight) });
  panel.scrollHeight = panelHeight;
  btn.getBoundingClientRect = () => ({ left: 680, top: 110, right: 800, bottom: 138 });
  let frame;
  const video = {
    tagName: "VIDEO",
    currentSrc: "https://example.com/video.mp4",
    getBoundingClientRect: () => ({ left: 100, top: 100, right: 900, bottom: 500, width: 800, height: 400 }),
  };
  const host = { style: {}, attachShadow: () => ({ innerHTML: "", querySelector: (selector) => ({ ".wrap": wrap, ".btn": btn, ".panel": panel })[selector] }) };
  const context = vm.createContext({
    chrome: {
      runtime: { id: "test", sendMessage: async () => ({ items: [] }) },
      i18n: { getMessage: (key) => key === "downloadWithHint" ? "使用 SwiftDL 下载（拖动可移动位置）" : "下载视频" },
      storage: { onChanged: { addListener() {} } },
    },
    document: {
      title: "Test",
      documentElement: { append() {} },
      fullscreenElement: null,
      createElement: () => host,
      addEventListener(type, fn) { (documentListeners.get(type) || documentListeners.set(type, []).get(type)).push(fn); },
      elementsFromPoint: () => [video],
    },
    location: { hostname: "example.com" },
    innerWidth: 1024,
    innerHeight: 768,
    performance: { now: () => 1000 },
    requestAnimationFrame(fn) { frame = fn; return 1; },
    setTimeout() { return 1; },
    clearTimeout() {},
    addEventListener() {},
    removeEventListener() {},
    postMessage() {},
    URL,
    Math,
    WeakMap,
    Set,
    Promise,
  });
  context.window = context;
  vm.runInContext(source, context, { filename: "content.js" });
  await documentListeners.get("mousemove")[0]({ clientX: 500, clientY: 300, composedPath: () => [] });
  assert.ok(wrap.classList.contains("on"));
  frame();
  return { btn, wrap, panel, frame: () => frame(), documentListeners };
}

function fire(element, type, init = {}) {
  const event = {
    type, pointerId: 1, button: 0, detail: 1, clientX: 700, clientY: 120,
    preventDefault() {}, stopPropagation() {}, ...init,
  };
  for (const listener of element.listeners.get(type) || []) listener(event);
}

test("dragged video button moves, stays in the viewport, and suppresses its release click", async () => {
  const { btn, wrap, frame } = await overlay();
  assert.equal(wrap.style.left, "890px");
  assert.equal(wrap.style.top, "110px");
  fire(btn, "pointerdown");
  fire(btn, "pointermove", { clientX: 1100, clientY: 900 });
  assert.equal(wrap.style.left, "1016px");
  assert.equal(wrap.style.top, "732px");
  fire(btn, "pointerup", { clientX: 1100, clientY: 900 });
  fire(btn, "click");
  assert.equal(wrap.classList.contains("open"), false);
  frame();
  assert.equal(wrap.style.left, "1016px");
  assert.equal(wrap.style.top, "732px");
});

test("a click below the drag threshold still opens the media menu", async () => {
  const { btn, wrap } = await overlay();
  fire(btn, "pointerdown");
  fire(btn, "pointermove", { clientX: 702, clientY: 122 });
  fire(btn, "pointerup", { clientX: 702, clientY: 122 });
  fire(btn, "click");
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(wrap.classList.contains("open"), true);
});

test("touch dragging does not suppress a later keyboard click", async () => {
  const { btn, wrap, frame } = await overlay();
  fire(btn, "pointerdown", { pointerType: "touch" });
  fire(btn, "pointermove", { pointerType: "touch", clientX: 730, clientY: 150 });
  fire(btn, "pointerup", { pointerType: "touch", clientX: 730, clientY: 150 });
  fire(btn, "lostpointercapture", { pointerType: "touch" });
  fire(btn, "click", { detail: 0 });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(wrap.classList.contains("open"), true);
  frame();
});

test("a short touch drag suppresses its pointer click but not a later keyboard click", async () => {
  const { btn, wrap } = await overlay();
  fire(btn, "pointerdown", { pointerType: "touch" });
  fire(btn, "pointermove", { pointerType: "touch", clientX: 706, clientY: 120 });
  fire(btn, "pointerup", { pointerType: "touch", clientX: 706, clientY: 120 });
  fire(btn, "lostpointercapture", { pointerType: "touch" });
  fire(btn, "click", { pointerType: "touch" });
  assert.equal(wrap.classList.contains("open"), false);
  fire(btn, "click", { detail: 0 });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(wrap.classList.contains("open"), true);
});

test("a normal menu stays below the button when it already fits", async () => {
  const { btn, wrap, panel, frame } = await overlay({ panelHeight: 350 });
  fire(btn, "click", { detail: 0 });
  await new Promise((resolve) => setImmediate(resolve));
  frame();
  assert.equal(wrap.classList.contains("above"), false);
  assert.equal(wrap.style.top, "110px");
  assert.equal(panel.style.maxHeight, "616px");
});

test("an open panel stays reachable at the left and bottom viewport edges", async () => {
  const { btn, wrap, frame } = await overlay();
  fire(btn, "pointerdown");
  fire(btn, "pointermove", { clientX: 50, clientY: 700 });
  fire(btn, "pointerup", { clientX: 50, clientY: 700 });
  fire(btn, "pointerdown", { clientX: 50, clientY: 700 });
  fire(btn, "click");
  assert.equal(wrap.classList.contains("open"), true);
  await new Promise((resolve) => setImmediate(resolve));
  frame();
  assert.ok(wrap.getBoundingClientRect().left >= 8);
  assert.ok(wrap.classList.contains("open"));
  assert.ok(wrap.classList.contains("above"), JSON.stringify({ style: wrap.style, rect: wrap.getBoundingClientRect() }));
  fire(btn, "click", { detail: 0 });
  frame();
  assert.equal(wrap.classList.contains("above"), false);
  assert.equal(wrap.style.left, "150px");
  assert.equal(wrap.style.top, "690px");
});

test("a long menu keeps its scroll limit and uses the larger space above at the bottom edge", async () => {
  const { btn, wrap, panel, frame } = await overlay({ panelHeight: 1078 });
  fire(btn, "click", { detail: 0 });
  await new Promise((resolve) => setImmediate(resolve));
  frame();
  assert.equal(wrap.classList.contains("above"), false);
  assert.equal(panel.style.maxHeight, "616px");
  frame();
  assert.equal(panel.style.maxHeight, "616px");
  fire(btn, "click", { detail: 0 });
  fire(btn, "pointerdown");
  fire(btn, "pointermove", { clientX: 50, clientY: 700 });
  fire(btn, "pointerup", { clientX: 50, clientY: 700 });
  fire(btn, "pointerdown", { clientX: 50, clientY: 700 });
  fire(btn, "click");
  await new Promise((resolve) => setImmediate(resolve));
  frame();
  assert.equal(wrap.classList.contains("above"), true);
  assert.equal(panel.style.maxHeight, "676px");
  frame();
  assert.equal(panel.style.maxHeight, "676px");
});

test("both locale catalogs retain the complete Chinese download messages", () => {
  const en = JSON.parse(fs.readFileSync(`${__dirname}/_locales/en/messages.json`, "utf8"));
  const zh = JSON.parse(fs.readFileSync(`${__dirname}/_locales/zh_CN/messages.json`, "utf8"));
  assert.deepEqual(Object.keys(zh), Object.keys(en));
  assert.equal(zh.downloadWith.message, "使用 SwiftDL 下载");
  assert.equal(zh.downloadVideo.message, "下载视频");
  assert.equal(zh.downloadWithHint.message, "使用 SwiftDL 下载（拖动可移动位置）");
});
