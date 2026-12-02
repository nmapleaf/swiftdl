const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");
const vm = require("node:vm");

const source = fs.readFileSync(`${__dirname}/background.js`, "utf8");

function extensionContext({ chromium = true, messages = {} } = {}) {
  const listeners = {};
  const calls = [];
  const event = (name) => ({
    addListener(fn) { (listeners[name] ||= []).push(fn); },
  });
  const storageArea = () => ({
    async get(defaults) {
      if (typeof defaults === "string") return defaults === "checkedIn" ? { checkedIn: true } : {};
      return { ...defaults };
    },
    async set() {},
    async remove() {},
  });
  const chrome = {
    storage: { sync: storageArea(), local: storageArea(), session: storageArea() },
    tabs: { onCreated: event("tabCreated"), onUpdated: event("tabUpdated"), onRemoved: event("tabRemoved") },
    downloads: {
      onCreated: event("created"),
      ...(chromium ? { onDeterminingFilename: event("determiningFilename") } : {}),
      async cancel(id) { calls.push(["cancel", id]); },
      async erase({ id }) { calls.push(["erase", id]); },
      async download({ url }) { calls.push(["download", url]); },
    },
    webRequest: {
      onHeadersReceived: event("headersReceived"),
      onResponseStarted: event("responseStarted"),
    },
    cookies: { async getAll() { return []; } },
    runtime: {
      lastError: null,
      onInstalled: event("installed"), onStartup: event("startup"), onMessage: event("message"),
      async sendNativeMessage(_host, message) { calls.push(["native", message]); return { ok: true }; },
    },
    action: { setBadgeBackgroundColor() {}, setBadgeText() {} },
    contextMenus: {
      onClicked: event("menuClicked"),
      update(_id, _props, callback) { callback(); },
      create() {},
    },
    i18n: { getMessage(key) { return messages[key] || ""; } },
  };
  const context = vm.createContext({
    chrome, console: { log() {} }, navigator: { userAgent: "test" },
    URL, Date, Map, Promise, fetch: async () => { throw new Error("no network in tests"); },
    setTimeout(fn) { fn(); return 0; },
  });
  vm.runInContext(source, context, { filename: "background.js" });
  return { calls, chrome, context, listeners };
}

const download = { id: 1, url: "https://example.com/file.zip", state: "in_progress", totalBytes: 2048 };

test("Chromium takes a download before its save dialog", async () => {
  const { calls, listeners } = extensionContext();
  assert.equal(listeners.determiningFilename.length, 1);
  assert.equal(listeners.created.length, 1);
  let suggested = false;
  assert.equal(listeners.determiningFilename[0](download, () => { suggested = true; }), true);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(suggested, false);
  assert.deepEqual(calls.slice(0, 2), [["cancel", 1], ["erase", 1]]);
});

test("Chromium leaves a non-download page alone", async () => {
  const { calls, listeners } = extensionContext();
  let suggested = false;
  listeners.determiningFilename[0]({ ...download, state: "complete" }, () => { suggested = true; });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(suggested, true);
  assert.equal(calls.length, 0);
});

test("Firefox listens for downloadable page responses and preserves filename*", async () => {
  const { calls, listeners } = extensionContext({ chromium: false });
  assert.equal(listeners.headersReceived.length, 1);
  const result = await listeners.headersReceived[0]({
    requestId: "abc", method: "GET", statusCode: 200, url: "https://example.com/file.zip",
    documentUrl: "https://example.com/",
    responseHeaders: [
      { name: "Content-Type", value: "application/octet-stream" },
      { name: "Content-Disposition", value: "attachment; filename*=UTF-8''r%C3%A9sum%C3%A9.zip" },
      { name: "Content-Length", value: "2048" },
    ],
  });
  assert.equal(result.cancel, true);
  await new Promise((resolve) => setImmediate(resolve));
  const native = calls.find(([kind, message]) => kind === "native" && message.type === "download");
  assert.equal(native[1].filename, "résumé.zip");
});

test("Firefox does not cancel HTML or shown application types", async () => {
  const { calls, listeners } = extensionContext({ chromium: false });
  for (const contentType of ["text/html", "application/pdf", "application/json"]) {
    const result = await listeners.headersReceived[0]({
      requestId: contentType, method: "GET", statusCode: 200, url: "https://example.com/page",
      responseHeaders: [{ name: "Content-Type", value: contentType }],
    });
    assert.equal(result.cancel, undefined);
  }
  assert.equal(calls.length, 0);
});
