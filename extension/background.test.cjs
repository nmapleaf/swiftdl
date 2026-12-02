const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");
const vm = require("node:vm");

const source = fs.readFileSync(`${__dirname}/background.js`, "utf8");

function extensionContext({ chromium = true, messages = {}, settings = {}, cancelError = null } = {}) {
  const listeners = {};
  const calls = [];
  const event = (name) => ({
    addListener(fn) { (listeners[name] ||= []).push(fn); },
  });
  const storageArea = () => ({
    async get(defaults) {
      if (typeof defaults === "string") return defaults === "checkedIn" ? { checkedIn: true } : {};
      const stored = typeof defaults === "object" && defaults !== null && !Array.isArray(defaults) ? settings : {};
      return { ...defaults, ...stored };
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
      async cancel(id) {
        calls.push(["cancel", id]);
        if (cancelError) throw new Error(cancelError);
      },
      async erase({ id }) { calls.push(["erase", id]); },
      async download({ url }) { calls.push(["download", url]); },
    },
    webRequest: {
      onSendHeaders: event("sendHeaders"),
      onHeadersReceived: event("headersReceived"),
      onResponseStarted: event("responseStarted"),
      onCompleted: event("requestCompleted"),
      onErrorOccurred: event("requestError"),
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
    URL, Date, Map, Promise,
    fetch: async () => { throw new Error("no network in tests"); },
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
  assert.equal(suggested, true);
  assert.deepEqual(calls.slice(0, 2), [["cancel", 1], ["erase", 1]]);
});

test("Chromium answers the filename callback and leaves the download alone when cancellation fails", async () => {
  const { calls, listeners } = extensionContext({ cancelError: "cancel refused" });
  let suggested = 0;
  listeners.determiningFilename[0](download, () => { suggested += 1; });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(suggested, 1);
  assert.deepEqual(calls, [["cancel", 1]]);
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
    documentUrl: "https://parent.example/private?token=1", originUrl: "https://example.com/",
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
  assert.equal(native[1].referrer, "");
});

test("Firefox forwards only the current request's Referer, not parent URLs or response headers", async () => {
  const { calls, listeners } = extensionContext({ chromium: false });
  const request = {
    requestId: "referrer", method: "GET", statusCode: 200, url: "https://example.com/file.zip",
    documentUrl: "https://parent.example/private?token=1", originUrl: "https://example.com/",
    responseHeaders: [{ name: "Content-Type", value: "application/octet-stream" }],
  };
  await listeners.headersReceived[0]({ ...request, responseHeaders: [...request.responseHeaders, { name: "Referer", value: "https://attacker.example/" }] });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(calls.find(([kind, message]) => kind === "native" && message.type === "download")[1].referrer, "");

  listeners.sendHeaders[0]({ requestId: "actual-referrer", requestHeaders: [{ name: "Referer", value: "https://example.com/source" }] });
  await listeners.headersReceived[0]({ ...request, requestId: "actual-referrer", documentUrl: "https://example.com/" });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(calls.filter(([kind, message]) => kind === "native" && message.type === "download")[1][1].referrer, "https://example.com/source");

  listeners.sendHeaders[0]({ requestId: "redirected", requestHeaders: [{ name: "Referer", value: "https://old.example/" }] });
  listeners.sendHeaders[0]({ requestId: "redirected", requestHeaders: [{ name: "Referer", value: "https://new.example/" }] });
  await listeners.headersReceived[0]({ ...request, requestId: "redirected", url: "https://cdn.example.net/file.zip", documentUrl: "https://example.com/" });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(calls.filter(([kind, message]) => kind === "native" && message.type === "download")[2][1].referrer, "https://new.example/");
  listeners.requestCompleted[0]({ requestId: "redirected" });
  await listeners.headersReceived[0]({ ...request, requestId: "redirected", documentUrl: "https://example.com/" });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(calls.filter(([kind, message]) => kind === "native" && message.type === "download")[3][1].referrer, "");
});

test("Firefox honors the app's explicit browser-download marker before tab events", async () => {
  const { calls, listeners } = extensionContext({ chromium: false });
  const request = {
    requestId: "app-browser", method: "GET", statusCode: 200,
    url: "https://example.com/file.zip#swiftdl-browser",
    responseHeaders: [{ name: "Content-Type", value: "application/octet-stream" }],
  };
  assert.equal((await listeners.headersReceived[0](request)).cancel, undefined);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(calls.some(([kind]) => kind === "cancel" || kind === "native"), false);
});

test("Firefox keeps the app's browser choice across redirects", async () => {
  const { calls, listeners } = extensionContext({ chromium: false });
  const request = {
    requestId: "app-redirect", method: "GET", statusCode: 302,
    url: "https://example.com/export#swiftdl-browser", responseHeaders: [],
  };
  assert.equal((await listeners.headersReceived[0](request)).cancel, undefined);
  const result = await listeners.headersReceived[0]({
    ...request, statusCode: 200, url: "https://cdn.example.net/report.zip#download",
    responseHeaders: [{ name: "Content-Type", value: "application/octet-stream" }],
  });
  assert.equal(result.cancel, undefined);
  await listeners.created[0]({ ...download, url: "https://cdn.example.net/report.zip#download" });
  assert.equal(calls.some(([kind]) => kind === "cancel" || kind === "native"), false);
});

test("Firefox leaves empty 204 and 205 responses alone but takes a zero-byte file", async () => {
  const { calls, listeners } = extensionContext({ chromium: false });
  for (const statusCode of [204, 205, 200]) {
    const result = await listeners.headersReceived[0]({
      requestId: `empty-${statusCode}`, method: "GET", statusCode, url: "https://example.com/file.zip",
      responseHeaders: [
        { name: "Content-Type", value: "application/octet-stream" },
        { name: "Content-Length", value: "0" },
      ],
    });
    assert.equal(result.cancel, statusCode === 200 ? true : undefined);
  }
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(calls.filter(([kind, message]) => kind === "native" && message.type === "download").length, 1);
});

test("Firefox keeps a disabled parent or origin site's decision through onCreated", async () => {
  for (const disabled of ["example.com", "parent.example"]) {
    const { calls, listeners } = extensionContext({ chromium: false, settings: { disabledSites: [disabled] } });
    const request = {
      requestId: "disabled", method: "GET", statusCode: 200, url: "https://example.com/file.zip",
      documentUrl: "https://parent.example/", originUrl: "https://example.com/",
      responseHeaders: [{ name: "Content-Type", value: "application/octet-stream" }],
    };
    if (disabled === "parent.example") assert.notEqual(request.documentUrl, request.originUrl);
    assert.equal((await listeners.headersReceived[0](request)).cancel, undefined);
    await listeners.created[0]({ ...download, referrer: "https://other.example/" });
    assert.equal(calls.some(([kind]) => kind === "cancel" || kind === "native"), false);
  }
});

test("Firefox remembers Alt bypass when the browser download is created", async () => {
  const { calls, listeners } = extensionContext({ chromium: false });
  const request = {
    requestId: "alt", method: "GET", statusCode: 200, url: "https://example.com/file.zip",
    responseHeaders: [{ name: "Content-Type", value: "application/octet-stream" }],
  };
  let bypassAccepted = false;
  listeners.message[0]({ type: "bypass" }, { tab: {} }, ({ ok }) => { bypassAccepted = ok; });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(bypassAccepted, true);
  assert.equal((await listeners.headersReceived[0](request)).cancel, undefined);
  await listeners.created[0]({ ...download, finalUrl: "https://cdn.example.net/file.zip" });
  assert.equal(calls.some(([kind]) => kind === "cancel" || kind === "native"), false);
  await listeners.created[0]({ ...download, id: 2 });
  assert.equal(calls.some(([kind]) => kind === "cancel"), true);
});

test("Firefox keeps one browser-only decision per parallel same-URL download", async () => {
  const { calls, listeners } = extensionContext({ chromium: false });
  const request = {
    requestId: "alt", method: "GET", statusCode: 200, url: "https://example.com/file.zip",
    responseHeaders: [{ name: "Content-Type", value: "application/octet-stream" }],
  };
  for (const requestId of ["alt-1", "alt-2"]) {
    listeners.message[0]({ type: "bypass" }, { tab: {} }, () => {});
    await new Promise((resolve) => setImmediate(resolve));
    assert.equal((await listeners.headersReceived[0]({ ...request, requestId })).cancel, undefined);
  }
  await listeners.created[0]({ ...download, id: 1 });
  await listeners.created[0]({ ...download, id: 2 });
  assert.equal(calls.some(([kind]) => kind === "cancel" || kind === "native"), false);
  await listeners.created[0]({ ...download, id: 3 });
  assert.deepEqual(calls.slice(0, 2), [["cancel", 3], ["erase", 3]]);
});

test("Firefox only-onCreated downloads do not leave an Alt bypass for the next one", async () => {
  const { calls, listeners } = extensionContext({ chromium: false });
  let bypassAccepted = false;
  listeners.message[0]({ type: "bypass" }, { tab: {} }, ({ ok }) => { bypassAccepted = ok; });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(bypassAccepted, true);
  await listeners.created[0](download);
  assert.equal(calls.some(([kind]) => kind === "cancel" || kind === "native"), false);
  await listeners.created[0]({ ...download, id: 2 });
  assert.deepEqual(calls.slice(0, 2), [["cancel", 2], ["erase", 2]]);
});

test("Firefox expires a browser-only decision when no download is created", async () => {
  const { calls, context, listeners } = extensionContext({ chromium: false });
  vm.runInContext("rememberFirefoxDownload('https://example.com/file.zip', Date.now() - 1)", context);
  await listeners.created[0](download);
  assert.equal(calls.some(([kind]) => kind === "cancel"), true);
});

test("Firefox does not cancel HTML or shown application types", async () => {
  const { calls, listeners } = extensionContext({ chromium: false });
  for (const contentType of ["text/html", "application/pdf", "application/json", "application/manifest+json", "application/problem+json"]) {
    const result = await listeners.headersReceived[0]({
      requestId: contentType, method: "GET", statusCode: 200, url: "https://example.com/page",
      responseHeaders: [{ name: "Content-Type", value: contentType }],
    });
    assert.equal(result.cancel, undefined);
  }
  assert.equal(calls.length, 0);
});
