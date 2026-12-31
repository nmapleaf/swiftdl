// SwiftDL main window. Talks to the Rust backend through api.ts; opened
// in a normal browser, mock.ts stands in for the backend.

import "./focus";
import "./styles.css";
import { invoke, listen, currentWindow, $ } from "./api";
import type { Item, Settings, IntegrationStatus, BrowserStatus, Incoming, ProbeInfo, Header, Status, Commands, UpdateInfo, UpdateSnapshot, PhoneLink, AiSetup, PowerEvent } from "./api";
import { icon, CATS, catOf, parts, bytes, speed, dur, esc, host, segBar, defaultCategories, isAbsolute } from "./util";
import type { Category } from "./util";
import { normalizeLanguage, translate, localizedUpdateError, localizedRenameError, renameSelectionEnd, draftLanguage, unchangedDraft, messages, pluralKey, type MessageKey } from "./i18n";
import { beginPlaylistRequest, finishPlaylistRequest, cancelPlaylistRequest } from "./playlist-request";
import { openUpdatePage } from "./update-open";
import { normalizeUpdateInterval, deriveSettingsUpdate, updateSettingsDraft, installBusy, acceptUpdateSnapshot, stashUpdateSnapshot, drainPendingUpdate, phaseAfterPendingUpdate, type UpdatePhase, type UpdateCheck, type SettingsUpdateStatus, type SettingsUpdateAction, type UpdateInterval } from "./update-state";
import { expandPastedLinks, firstUrl, urlDisplayName } from "./links";
import { renameShortcutTarget, shouldResetRenameOnClose, replaceRenamedItem, resolveRenamableItem } from "./rename";
import { createPowerState, applyPowerEvent, requestPowerCancel, type PowerUpdate } from "./power-dialog";

let currentLanguage = "en";
export const t = (key: MessageKey, values: Record<string, string | number> = {}) => translate(currentLanguage, key, values);
type CountKey = "composer.metalinkAdded" | "toast.adding" | "playlist.downloadCount" | "grab.downloadCount" | "grab.review";
const countText = (key: CountKey, count: number) => t(pluralKey(key, count), { count });
// Translate in place: icons and listeners on the surrounding controls survive.
function applyLanguage(language?: string | null) {
  currentLanguage = normalizeLanguage(language);
  document.documentElement.lang = currentLanguage;
  document.querySelectorAll<HTMLElement>("[data-i18n]").forEach((el) => {
    const key = el.dataset.i18n as MessageKey;
    el.textContent = t(key, el.dataset.ratio ? { ratio: el.dataset.ratio } : {});
  });
  document.querySelectorAll<HTMLInputElement>("[data-i18n-placeholder]").forEach((el) => { el.placeholder = t(el.dataset.i18nPlaceholder as MessageKey); });
  document.querySelectorAll<HTMLElement>("[data-i18n-title]").forEach((el) => { el.title = t(el.dataset.i18nTitle as MessageKey); });
  document.querySelectorAll<HTMLElement>("[data-i18n-aria-label]").forEach((el) => { el.setAttribute("aria-label", t(el.dataset.i18nAriaLabel as MessageKey)); });
  $("set-proxy").placeholder = t("settings.none");
  $("set-debrid").placeholder = t("settings.notUsed");
  $("set-bind").placeholder = t("settings.any");
  $("set-subs").placeholder = t("settings.none");
  $("set-api-secret").placeholder = t("settings.secretPlaceholder");
  renderStartAt();
  renderLimits();
  apiHint();
  renderBrowserPanel();
  if (setCats.length) renderCats();
  $("set-cats-edit").textContent = t($("set-cats-panel").hidden ? "settings.edit" : "browser.done");
  if ($("dlg-phone").open) renderPhoneDialog();
  if ($("dlg-ai").open) renderAiDialog();
  if ($("dlg-ext").open) renderExtensionGuide(guideBrowser);
  if (state.version) $("version").textContent = t("about.version", { version: state.version });
  renderDynamicChrome();
  renderUpdate();
  syncSettingsUpdate();
  if (state.settings) render();
}

const appWindow = currentWindow();
// Refresh visible dynamic UI without discarding dialog input or selections.
function renderDynamicChrome() {
  renderOnboard();
  renderWhenDoneBanner();
  // Do not show a completed operation's notification in a different language.
  $("toasts").querySelectorAll<HTMLElement>(".toast").forEach((el) => { if (el.dataset.language !== currentLanguage) el.remove(); });
  if (menuContext) {
    const { x, y, above, kind } = menuContext;
    const focused = document.activeElement instanceof HTMLElement && $("menu").contains(document.activeElement)
      ? (document.activeElement as HTMLElement).dataset.i : undefined;
    if (kind === "item") itemMenu(menuContext.item, x, y, above);
    else if (kind === "many") manyMenu(menuContext.items, x, y, above);
    else showMenuAt(x, y, { ...menuContext, kind, above }, limitEntries());
    if (focused !== undefined) $("menu").querySelector<HTMLButtonElement>(`button[data-i="${focused}"]:not(:disabled)`)?.focus();
  }
  if ($("dlg-palette").open) {
    const focused = document.activeElement instanceof HTMLElement && $("pal-list").contains(document.activeElement)
      ? document.activeElement.dataset.command : undefined;
    const previous = focused || selectable()[pal.sel]?.id;
    renderPalette();
    pal.sel = previous ? selectable().findIndex((item) => item.id === previous) : -1;
    renderPalette();
  }
  if ($("dlg-delete").open) renderDelete(false);
  if ($("dlg-rename").open && renameRawError !== null) showRenameError(renameRawError);
  if ($("dlg-add").open) {
    renderChips();
    setState(add.kind, add.kind === "error" ? t(add.errorKey, { error: add.error }) : "");
  }
  if ($("dlg-playlist").open) { renderPlaylistControls(); renderPlaylistState(); }
  if ($("dlg-grab").open) { renderGrabHeader(); renderGrabControls(); renderGrabState(); }
  if (powerState.active && $("dlg-power").open) renderPowerDialog();
}
const target = (e: Event) => e.target as HTMLElement;

const hydrate = () => document.querySelectorAll<HTMLElement>("i[data-icon]").forEach((el) => {
  const tpl = document.createElement("template");
  tpl.innerHTML = icon(el.dataset.icon || "file");
  const svg = tpl.content.firstElementChild as SVGElement;
  if (el.className) svg.classList.add(...el.className.split(" "));
  el.replaceWith(svg);
});

const cat = (it: { category: string }) => CATS[it.category] || CATS.Other;
const typeIcon = (name: string) => `<span class="ni-type" style="--c:${(CATS[name] || CATS.Other).color}">${icon((CATS[name] || CATS.Other).icon)}</span>`;
const ftile = (it: { category: string }, lg = false) => `<div class="ftile ${lg ? "lg" : ""}" style="--c:${cat(it).color}">${icon(cat(it).icon)}</div>`;

// Status glyph: a progress ring that fills clockwise while downloading
// (pause bars inside when paused), a dotted ring when queued, and filled
// badges for done and failed.
type StatusLike = { status: Status; size: number | null; downloaded: number };
function statusIcon(it: StatusLike) {
  const s = it.status;
  if (s === "completed") return `<svg class="status" viewBox="0 0 16 16"><circle cx="8" cy="8" r="7.25" fill="var(--green)"/><path d="m5.1 8.2 2 2 3.8-4" fill="none" stroke="#fff" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>`;
  if (s === "error") return `<svg class="status" viewBox="0 0 16 16"><circle cx="8" cy="8" r="7.25" fill="var(--red)"/><path d="M8 4.6v4.2" stroke="#fff" stroke-width="1.7" stroke-linecap="round"/><circle cx="8" cy="11.2" r="1" fill="#fff"/></svg>`;
  if (s === "queued") return `<svg class="status" viewBox="0 0 16 16"><circle cx="8" cy="8" r="6.4" fill="none" stroke="var(--faint)" stroke-width="1.7" stroke-linecap="round" stroke-dasharray="0.1 3.25"/></svg>`;
  const color = s === "paused" ? "var(--amber)" : "var(--accent)";
  const r = 6.4, c = 2 * Math.PI * r, p = Math.max(0.03, Math.min(1, pct(it) / 100));
  const inner = s === "paused"
    ? `<path d="M6.6 6v4M9.4 6v4" stroke="${color}" stroke-width="1.5" stroke-linecap="round"/>`
    : `<path d="M8 5.4v4.6M6.1 8.3 8 10.2l1.9-1.9" fill="none" stroke="${color}" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/>`;
  return `<svg class="status" viewBox="0 0 16 16"><circle cx="8" cy="8" r="${r}" fill="none" stroke="var(--track)" stroke-width="1.7"/><circle cx="8" cy="8" r="${r}" fill="none" stroke="${color}" stroke-width="1.7" stroke-linecap="round" stroke-dasharray="${(c * p).toFixed(2)} ${c.toFixed(2)}" transform="rotate(-90 8 8)"/>${inner}</svg>`;
}

const pct = (it: StatusLike) => (it.size ? Math.min(100, (it.downloaded / it.size) * 100) : it.status === "completed" ? 100 : 0);
const eta = (it: Item) => (it.speed > 0 && it.size ? (it.size - it.downloaded) / it.speed : Infinity);
// Place in the waiting line (1 = next).
const queuePos = (it: Item) => state.items.filter((i) => i.status === "queued").findIndex((i) => i.id === it.id) + 1;
const isActive = (it: Item) => it.status === "downloading" || it.status === "queued";
const ext = (name: string) => (/\.([a-z0-9]{1,5})$/i.exec(name || "") || [])[1]?.toUpperCase() || "";
const STATUS: Record<Status, MessageKey> = { downloading: "status.downloading", queued: "status.queued", paused: "status.paused", completed: "status.completed", error: "status.error" };

// ---------- state ----------
const HISTORY = 120;
const LIMITS = [0, 256, 1024, 5120, 10240];
interface State {
  version: string;
  items: Item[]; settings: Settings | null; view: string; search: string; selected: number | null; picked: Set<number>; pending: Incoming[];
  speedHist: Map<number, number[]>; totalHist: number[]; typesOpen: boolean; integration: IntegrationStatus | null;
}
const state: State = {
  version: "",
  items: [], settings: null, view: "all", search: "", selected: null, picked: new Set<number>(), pending: [],
  speedHist: new Map(), totalHist: [], typesOpen: true, integration: null,
};
let selecting = false;
const settings = (): Settings => state.settings as Settings;
interface View { name: MessageKey; icon: string; test: (i: Item) => boolean }
const VIEWS: Record<string, View> = {
  all: { name: "nav.all", icon: "inbox", test: () => true },
  active: { name: "nav.active", icon: "arrowDown", test: (i) => i.status !== "completed" && i.status !== "error" },
  completed: { name: "nav.completed", icon: "doneCircle", test: (i) => i.status === "completed" },
  failed: { name: "nav.failed", icon: "alert", test: (i) => i.status === "error" },
};
const localizedWhen = (ms: number | null | undefined) => {
  if (!ms) return "";
  const date = new Date(ms), now = new Date(), minutes = Math.round((now.getTime() - date.getTime()) / 60000);
  if (minutes < 1) return t("time.justNow");
  if (minutes < 60) return t("time.minutesAgo", { count: minutes });
  if (date.toDateString() === now.toDateString()) return date.toLocaleTimeString(currentLanguage, { hour: "numeric", minute: "2-digit" });
  const yesterday = new Date(now); yesterday.setDate(now.getDate() - 1);
  return date.toDateString() === yesterday.toDateString() ? t("time.yesterday") : date.toLocaleDateString(currentLanguage, { month: "short", day: "numeric" });
};
const categoryName = (name: string) => `category.${name}` in messages.en ? t(`category.${name}` as MessageKey) : name;
const byId = (id: number | null) => state.items.find((i) => i.id === id);
function visible() {
  const v = VIEWS[state.view];
  const q = state.search.trim().toLowerCase();
  return state.items.filter((it) => (v ? v.test(it) : it.category === state.view) &&
    (!q || it.filename.toLowerCase().includes(q) || it.url.toLowerCase().includes(q)));
}
const GROUPS: [Status, MessageKey][] = [
  ["downloading", "status.downloading"], ["queued", "status.queued"], ["paused", "status.paused"], ["error", "status.error"], ["completed", "status.completed"],
];
function grouped(list: Item[]) {
  return GROUPS.map(([s, title]) => {
    const items = list.filter((i) => i.status === s);
    // Waiting downloads are listed in the order they will start.
    const queue = new Map(state.items.map((i, n) => [i.id, n]));
    items.sort(s === "completed" ? (a, b) => (b.completedAt || 0) - (a.completedAt || 0)
      : s === "queued" ? (a, b) => (queue.get(a.id) || 0) - (queue.get(b.id) || 0)
      : (a, b) => b.addedAt - a.addedAt);
    return { s, title, items };
  }).filter((g) => g.items.length);
}
const orderIds = () => grouped(visible()).flatMap((g) => g.items.map((i) => i.id));

// ---------- charts ----------
function areaChart(canvas: HTMLCanvasElement, data: number[], { grid = false, fill = true } = {}) {
  const dpr = devicePixelRatio || 1, w = canvas.clientWidth, h = canvas.clientHeight;
  if (!w || !h) return;
  if (canvas.width !== Math.round(w * dpr)) { canvas.width = Math.round(w * dpr); canvas.height = Math.round(h * dpr); }
  const ctx = canvas.getContext("2d")!;
  ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
  ctx.clearRect(0, 0, w, h);
  const css = getComputedStyle(document.documentElement);
  const accent = css.getPropertyValue("--accent").trim();
  const line = css.getPropertyValue("--border").trim();
  const faint = css.getPropertyValue("--faint").trim();
  const max = Math.max(1, ...data) * 1.2;
  // With a scale, labels get their own margin on the right so the graph
  // never draws over them.
  const gutter = grid ? 58 : 0;
  const pw = w - gutter, top = grid ? 6 : 2, bottom = grid ? 6 : 2;
  const yOf = (v: number) => h - bottom - (v / max) * (h - top - bottom);
  if (grid) {
    ctx.lineWidth = 1;
    ctx.font = `500 10.5px ${css.getPropertyValue("--font")}`;
    ctx.textBaseline = "middle";
    const hasData = data.some((v) => v > 0);
    for (const frac of [1 / 1.2, 0.5 / 1.2, 0]) {
      const y = Math.round(yOf(max * frac)) + 0.5;
      ctx.strokeStyle = line;
      ctx.setLineDash(frac ? [3, 3] : []);
      ctx.beginPath(); ctx.moveTo(0, y); ctx.lineTo(pw, y); ctx.stroke();
      ctx.fillStyle = faint;
      if (hasData || !frac) ctx.fillText(frac ? speed(max * frac) : "0", pw + 8, y);
    }
    ctx.setLineDash([]);
  }
  const n = HISTORY, span = Math.max(Math.min(data.length, n), 30) - 1;
  const pts = data.slice(-n).map((v, i, a): [number, number] => [pw - (a.length - 1 - i) * (pw / span), yOf(v)]);
  if (pts.length < 2) return;
  const path = new Path2D();
  pts.forEach(([x, y], i) => {
    if (!i) path.moveTo(x, y);
    else { const [px, py] = pts[i - 1], cx = (px + x) / 2; path.bezierCurveTo(cx, py, cx, y, x, y); }
  });
  const area = new Path2D(path);
  area.lineTo(pts[pts.length - 1][0], h - bottom); area.lineTo(pts[0][0], h - bottom); area.closePath();
  const g = ctx.createLinearGradient(0, 0, 0, h);
  g.addColorStop(0, accent + "40"); g.addColorStop(1, accent + "00");
  if (fill) { ctx.fillStyle = g; ctx.fill(area); }
  ctx.strokeStyle = accent; ctx.lineWidth = 1.5; ctx.stroke(path);
}

// ---------- sidebar ----------
function renderNav() {
  const count = (fn: (i: Item) => boolean) => state.items.filter(fn).length;
  const live = state.items.some((i) => i.status === "downloading");
  const item = (view: string, label: string, ic: string, n: number, extra = "") =>
    `<button class="nav-item ${state.view === view ? "on" : ""}" data-view="${view}"><span class="ni-icon">${ic}</span><span class="ni-label">${label}</span>${extra}<span class="ni-count">${n || ""}</span></button>`;
  let html = item("all", t("nav.all"), icon("inbox"), state.items.length) +
    item("active", t("nav.active"), icon("arrowDown"), count(VIEWS.active.test), live ? '<span class="ni-live"></span>' : "") +
    item("completed", t("nav.completed"), icon("doneCircle"), count(VIEWS.completed.test));
  const failed = count(VIEWS.failed.test);
  if (failed || state.view === "failed") html += item("failed", t("nav.failed"), icon("alert"), failed);
  html += `<button class="nav-sec ${state.typesOpen ? "" : "closed"}" data-toggle="types">${t("nav.types")} ${icon("chevDown")}</button>`;
  if (state.typesOpen) for (const name of Object.keys(CATS)) html += item(name, categoryName(name), typeIcon(name), count((i) => i.category === name));
  if ($("nav").innerHTML !== html) $("nav").innerHTML = html;

  const active = state.items.filter((i) => i.status === "downloading");
  const queued = state.items.filter((i) => i.status === "queued").length;
  const total = active.reduce((s, i) => s + (i.speed || 0), 0);
  const [v, u] = total > 0 ? parts(total) : ["0", "B"];
  $("net-speed").textContent = v;
  $("net-unit").textContent = `${u}/s`;
  const left = active.reduce((s, i) => s + Math.max(0, (i.size || 0) - i.downloaded), 0);
  const queuedText = queued ? t("nav.queued", { count: queued }) : "";
  $("net-foot").textContent = active.length
    ? t("nav.remaining", { summary: t("nav.activeQueued", { active: active.length, queued: currentLanguage === "en" && queued ? `, ${queuedText}` : queued ? `，${queuedText}` : "" }), size: bytes(left) })
    : queuedText || t("nav.idle");
  const lim = state.settings?.speedLimitKib || 0;
  $("limit-btn").textContent = lim ? `≤ ${bytes(lim * 1024)}/s` : t("nav.noLimit");
  $("limit-btn").classList.toggle("on", !!lim);
  areaChart($("net-graph"), state.totalHist);
}

// ---------- header ----------
function renderHeader(list: Item[]) {
  if (selecting && !list.length) {
    selecting = false;
    state.picked.clear();
  }
  const v = VIEWS[state.view];
  $("h-icon").innerHTML = v ? icon(v.icon) : typeIcon(state.view);
  $("h-name").textContent = v ? t(v.name) : categoryName(state.view);
  $("h-count").textContent = list.length ? String(list.length) : "";
  $("btn-pause-all").hidden = !list.some(isActive);
  $("btn-resume-all").hidden = !list.some((i) => i.status === "paused" || i.status === "error");
  $("btn-select").hidden = !list.length;
  $("btn-select").textContent = t(selecting ? "action.done" : "action.select");
  $("btn-select").title = t(selecting ? "action.selectDoneHint" : "action.selectHint");
  const showBulk = selecting || state.picked.size > 1;
  $("bulk-bar").hidden = !showBulk || !list.length;
  if (showBulk && list.length) {
    const pickedItems = list.filter((i) => state.picked.has(i.id));
    const n = pickedItems.length;
    $("bulk-count").textContent = t("bulk.selected", { count: n });
    $("bulk-all").textContent = t(list.length && n === list.length ? "common.selectNone" : "common.selectAll");
    $("bulk-pause").disabled = !pickedItems.some(isActive);
    $("bulk-resume").disabled = !pickedItems.some((i) => i.status === "paused" || i.status === "error");
    $("bulk-delete").disabled = !n;
  }
}

// ---------- list ----------
interface RowEl extends HTMLDivElement { _c: HTMLElement[]; _k: string[] }
const rowEls = new Map<number, RowEl>(), headEls = new Map<string, HTMLDivElement>();
function makeRow(id: number): RowEl {
  const el = document.createElement("div") as RowEl;
  el.className = "row"; el.dataset.id = String(id);
  el.innerHTML = `<span class="r-status"></span><div class="r-main"></div><div class="r-meta"></div>`;
  el._c = [...el.children] as HTMLElement[]; el._k = [];
  return el;
}
function set(el: RowEl, i: number, html: string) { if (el._k[i] !== html) { el._k[i] = html; el._c[i].innerHTML = html; } }
function meta(it: Item) {
  const p = Math.floor(pct(it));
  const mini = (cls: string) => `<span class="mini ${cls}"><i style="width:${pct(it)}%"></i></span><span class="pct">${it.size ? p + "%" : ""}</span>`;
  switch (it.status) {
    case "downloading":
      return `${mini("")}<span class="m-size">${bytes(it.downloaded)} / ${bytes(it.size)}</span><span class="m-speed">${it.speed > 0 ? speed(it.speed) : t("status.connecting")}</span><span class="m-eta">${dur(eta(it))}</span>`;
    case "queued": return `${mini("queued")}<span class="m-size">${it.size ? bytes(it.size) : "—"}</span><span class="m-speed" style="color:var(--muted);font-weight:500">${t("status.queued")} · #${queuePos(it)}</span><span class="m-eta"></span>`;
    case "paused": return `${mini("paused")}<span class="m-size">${bytes(it.downloaded)} / ${bytes(it.size)}</span><span class="m-speed" style="color:var(--amber);font-weight:500">${t("status.paused")}</span><span class="m-eta"></span>`;
    case "error": return `<span class="m-size">${bytes(it.size)}</span><span class="m-when">${localizedWhen(it.addedAt)}</span>`;
    default: return `<span class="cat"><i style="background:${cat(it).color}"></i>${esc(categoryName(it.category))}</span><span class="m-size">${bytes(it.size)}</span><span class="m-when">${localizedWhen(it.completedAt)}</span>`;
  }
}
function updateRow(el: RowEl, it: Item) {
  el.classList.toggle("sel", selecting ? state.picked.has(it.id) : state.selected === it.id || state.picked.has(it.id));
  if (selecting) {
    const label = t("bulk.selectItem", { name: it.filename });
    const existing = el._c[0].firstElementChild as HTMLInputElement | null;
    if (existing?.classList.contains("r-check")) {
      existing.checked = state.picked.has(it.id);
      if (existing.getAttribute("aria-label") !== label) existing.setAttribute("aria-label", label);
      el._k[0] = "check";
    } else {
      el._k[0] = "check";
      el._c[0].innerHTML = `<input type="checkbox" class="r-check" aria-label="${esc(label)}"${state.picked.has(it.id) ? " checked" : ""}>`;
    }
  } else {
    set(el, 0, statusIcon(it));
  }
  const e = ext(it.filename);
  set(el, 1, `<span class="r-name" title="${esc(it.filename)}">${esc(it.filename.replace(/\.[^.]+$/, "") || it.filename)}</span>${e ? `<span class="r-ext">${e}</span>` : ""}${it.status === "error" ? `<span class="r-err">${esc(it.error || "Failed")}</span>` : ""}`);
  set(el, 2, meta(it));
}
function renderList() {
  const list = visible();
  const nodes = [];
  for (const g of grouped(list)) {
    let h = headEls.get(g.s);
    if (!h) { h = document.createElement("div"); h.className = "ghead"; headEls.set(g.s, h); }
    const right = g.s === "downloading" ? speed(g.items.reduce((s, i) => s + (i.speed || 0), 0)) : g.s === "completed" ? bytes(g.items.reduce((s, i) => s + (i.size || 0), 0)) : "";
    const html = `${statusIcon({ status: g.s, size: 4, downloaded: 3 })}<span>${t(g.title)}</span><span class="gc">${g.items.length}</span><span class="gr">${right}</span>${g.s === "completed" ? `<button type="button" class="gclear" data-clear title="${esc(t("action.clearFinishedHint"))}">${t("action.clear")}</button>` : ""}`;
    if (h.innerHTML !== html) h.innerHTML = html;
    nodes.push(h);
    for (const it of g.items) {
      let el = rowEls.get(it.id);
      if (!el) { el = makeRow(it.id); rowEls.set(it.id, el); }
      updateRow(el, it);
      nodes.push(el);
    }
  }
  for (const id of rowEls.keys()) if (!byId(id)) rowEls.delete(id);
  const root = $("rows");
  if (root.children.length !== nodes.length || nodes.some((n, i) => root.children[i] !== n)) root.replaceChildren(...nodes);

  $("empty").hidden = list.length > 0;
  if (!list.length) {
    const q = state.search.trim();
    $("empty-title").textContent = t(q ? "empty.searchTitle" : state.items.length ? "empty.filteredTitle" : "empty.title");
    $("empty-text").textContent = t(q ? "empty.searchText" : state.items.length ? "empty.filteredText" : "empty.text");
    $("empty-actions").hidden = !!q || state.items.length > 0;
  }
  return list;
}

// ---------- inspector ----------
let insKey: string | null = null;
function renderInspector() {
  const panel = $("inspector");
  const it = byId(state.selected);
  if (!it) { panel.hidden = true; insKey = null; return; }
  panel.hidden = false;
  const key = `${it.id}:${it.status}:${currentLanguage}:${it.filename}:${it.category || catOf(it.filename)}`;
  const dl = it.status === "downloading";
  if (insKey !== key) {
    insKey = key;
    panel.innerHTML = `<div class="ins-scroll">
        <div class="ins-top"><span class="ins-glyph">${icon(cat(it).icon)}</span><div class="ins-head"><div class="ins-title">${esc(it.filename)}</div><div class="ins-meta" id="ins-chips"></div></div><button class="sq-btn" data-ins="close" title="${esc(t("common.closeEsc"))}">${icon("x")}</button></div>
        <div class="ins-sec"><div class="ins-sec-head">${t("inspector.progress")}<span id="ins-pct"></span></div><div class="segbar" id="ins-bar"></div><dl class="props" id="ins-stats"></dl></div>
        <div class="ins-sec" id="ins-graph-sec"><div class="ins-sec-head">${t("inspector.speed")}<span id="ins-peak"></span></div><canvas id="ins-graph"></canvas></div>
        <div class="ins-sec"><div class="ins-sec-head">${t("inspector.details")}</div><dl class="props" id="ins-props"></dl></div>
      </div>
      <div class="ins-foot" id="ins-foot"></div>`;
  }
  const finishing = dl && !!it.size && it.downloaded >= it.size;
  const meta = `<span class="st-${it.status}">${finishing ? t("status.finishing") : t(STATUS[it.status])}</span><span class="trunc">${esc(t("inspector.from", { host: host(it.url) }))}</span>`;
  if ($("ins-chips").innerHTML !== meta) $("ins-chips").innerHTML = meta;

  $("ins-pct").textContent = it.size ? `${Math.floor(pct(it))}%` : "";
  const bar = $("ins-bar");
  bar.className = `segbar ${it.status}`;
  segBar(bar, null, undefined, pct(it));
  const row = (k: MessageKey, v: string) => `<dt>${t(k)}</dt><dd><span>${v}</span></dd>`;
  const stats = it.status === "completed"
    ? row("inspector.size", bytes(it.size)) + row("inspector.finished", localizedWhen(it.completedAt) || "—") + (it.verified ? row("inspector.checksum", t("inspector.sha256")) : "")
    : row("inspector.downloaded", it.size ? t("inspector.receivedOf", { received: bytes(it.downloaded), total: bytes(it.size) }) : bytes(it.downloaded)) +
      (dl && !finishing ? row("inspector.speed", speed(it.speed)) + row("inspector.timeLeft", dur(eta(it))) : "") +
      (dl && it.connections ? row("inspector.connections", String(it.connections)) : "");
  if ($("ins-stats").innerHTML !== stats) $("ins-stats").innerHTML = stats;

  const hist = state.speedHist.get(it.id) || [];
  $("ins-graph-sec").hidden = !hist.some((v: number) => v > 0);
  if (!$("ins-graph-sec").hidden) { areaChart($("ins-graph"), hist, { fill: false }); $("ins-peak").textContent = t("inspector.peak", { speed: speed(Math.max(...hist)) }); }

  const dir = it.path.replace(/[\\/][^\\/]*$/, "");
  const props = `
    <dt>${t("inspector.location")}</dt><dd><span class="link" data-ins="folder" title="${esc(it.path)}">${esc(dir)}</span><button class="copy" data-ins="copy-path" title="${esc(t("action.copyPath"))}">${icon("copy")}</button></dd>
    <dt>${t("inspector.source")}</dt><dd><span title="${esc(it.url)}">${esc(it.url)}</span><button class="copy" data-ins="copy" title="${esc(t("action.copyLink"))}">${icon("copy")}</button></dd>
    <dt>${t("inspector.resumable")}</dt><dd><span>${t(it.resumable ? "common.yes" : "common.noResume")}</span></dd>
    <dt>${t("inspector.added")}</dt><dd><span>${new Date(it.addedAt).toLocaleString(currentLanguage, { dateStyle: "medium", timeStyle: "short" })}</span></dd>
    ${it.error ? `<dt>${t("inspector.error")}</dt><dd><span style="color:var(--red)" title="${esc(it.error)}">${esc(it.error)}</span></dd>` : ""}`;
  if ($("ins-props").innerHTML !== props) $("ins-props").innerHTML = props;

  const primary = it.status === "completed" ? `<button class="btn primary" data-ins="open">${t("common.open")}</button>`
    : it.status === "error" ? `<button class="btn" data-ins="browser" title="${esc(t("action.browserHint"))}">${t("action.downloadBrowser")}</button><button class="btn primary" data-ins="resume">${t("action.retry")}</button>`
    : isActive(it) ? `<button class="btn" data-ins="pause">${t("action.pause")}</button>`
    : `<button class="btn primary" data-ins="resume">${t("action.resume")}</button>`;
  const windowBtn = isActive(it) || it.status === "paused" ? `<button class="btn" data-ins="window">${t("action.showWindow")}</button>` : "";
  const foot = `<button class="btn" data-ins="folder">${t("action.showFolder")}</button>${primary}${windowBtn}<button class="btn icon" data-ins="more" title="${esc(t("action.more"))}">${icon("more")}</button>`;
  if ($("ins-foot").innerHTML !== foot) $("ins-foot").innerHTML = foot;
}

// ---------- browser integration ----------
let loadedOnce = false;
async function loadIntegration() {
  const before = state.integration?.lastSeen || 0;
  try { state.integration = await invoke("integration_status"); } catch { state.integration = null; }
  const now = state.integration;
  // The extension checks in as soon as it is added or reloaded: say so at once.
  if (now?.lastSeen && now.lastSeen > before && (!before || $("dlg-ext").open)) {
    const who = now.browsers.filter((x) => x.lastSeen).sort((x, y) => (y.lastSeen || 0) - (x.lastSeen || 0))[0];
    if ($("dlg-ext").open) $("dlg-ext").close();
    if (loadedOnce) toast(t("browser.connectedToast", { browser: who?.name || t("browser.yourBrowser") }), "ok");
  }
  loadedOnce = true;
  renderOnboard();
  if ($("dlg-settings").open) renderBrowserPanel();
}
const installedBrowsers = (): BrowserStatus[] => (state.integration?.browsers || []).filter((b) => b.installed);
function renderOnboard() {
  const card = $("onboard");
  const i = state.integration;
  const show = !!i && !i.lastSeen && !state.settings?.onboardingDismissed && installedBrowsers().length > 0;
  card.hidden = !show;
  if (!show || !i) return;
  // Until the extension is on the Chrome Web Store, store buttons would lead
  // to a missing page, so offer the guided manual install instead.
  const actions = i.storeAvailable
    ? installedBrowsers().slice(0, 3).map((b) => `<button class="link-btn" data-store="${b.id}">${t("onboard.addTo", { browser: b.name })}</button>`).join("")
    : `<button class="link-btn" data-guide>${t("onboard.addExtension")}</button>`;
  const html = `<span class="ob-icon">${icon("globe")}</span>
    <span class="ob-text"><b>${t("onboard.title")}</b>${t("onboard.description")}</span>
    <span class="ob-actions">${actions}<button class="sq-btn" data-dismiss title="${esc(t("action.dismiss"))}">${icon("x")}</button></span>`;
  // innerHTML never reads back identical, so compare with what we wrote last;
  // rebuilding it on every poll replaced the button mid-click.
  if (card.dataset.html !== html) { card.innerHTML = html; card.dataset.html = html; }
}
// A one-shot power action is set: keep it visible while it is armed so it can
// be cancelled before the next completion triggers it.
function renderWhenDoneBanner() {
  const card = $("when-done");
  const choice = state.settings?.whenDone;
  const show = choice === "close" || choice === "sleep" || choice === "shutdown";
  card.hidden = !show;
  if (!show) {
    if (card.dataset.key) { delete card.dataset.key; card.innerHTML = ""; }
    return;
  }
  const key = `${choice}:${currentLanguage}`;
  if (card.dataset.key === key) return;
  card.dataset.key = key;
  card.innerHTML = `<span class="ob-icon">${icon("alert")}</span>
    <span class="ob-text">${esc(t(`whenDone.banner.${choice}` as MessageKey))}</span>
    <span class="ob-actions"><button type="button" class="link-btn" data-off>${esc(t("action.cancel"))}</button></span>`;
}
$("when-done").addEventListener("click", async (e) => {
  if (!target(e).closest<HTMLElement>("[data-off]")) return;
  await saveSettings({ ...settings(), whenDone: "nothing" });
  renderWhenDoneBanner();
});
// One flow for every entry point: the banner, the empty state, the command
// palette and each browser in Settings → Browser.
const EXT_PAGE: Record<string, string> = { edge: "edge://extensions", brave: "brave://extensions", vivaldi: "vivaldi://extensions", firefox: "about:debugging" };
let guidePoll = 0, guideBrowser: string | undefined;
function renderExtensionGuide(browserId?: string) {
  const b = installedBrowsers().find((x) => x.id === browserId);
  const page = EXT_PAGE[browserId || ""] || "chrome://extensions";
  const suffix = b ? t("browser.guideOpenSuffix", { browser: b.name }) : "";
  $("ext-step1").textContent = t("browser.guideType", { page, suffix });
  const choices = b ? [b] : installedBrowsers().filter((x) => x.id !== "firefox");
  $("ext-browsers").innerHTML = choices.map((x) => `<button type="button" class="btn sm" data-open-ext="${x.id}"><img class="blogo sm" src="browsers/${x.id}.svg" alt="">${esc(t("browser.guideOpenIn", { browser: x.name }))}</button>`).join("");
  $("ext-copy").title = t("browser.copyPath");
  $("ext-picker-hint").textContent = t("browser.guidePicker");
}
async function openExtensionGuide(browserId?: string) {
  const i = state.integration;
  // Firefox has its listing on Firefox Add-ons; Chromium browsers wait for the Chrome Web Store.
  if (browserId === "firefox" || (i?.storeAvailable && browserId)) return openStore(browserId);
  guideBrowser = browserId;
  const dir = await invoke("extension_dir").catch(() => null);
  const path = dir || "%LOCALAPPDATA%\\SwiftDL\\extension";
  $("ext-path").textContent = path;
  $("ext-path").title = path;
  renderExtensionGuide(browserId);
  if (!$("dlg-ext").open) $("dlg-ext").showModal();
  const b = installedBrowsers().find((x) => x.id === browserId);
  if (b) openExtPage(b.id);
  // Check often while the guide is open, so it notices the connection at once.
  clearInterval(guidePoll);
  guidePoll = window.setInterval(() => {
    if (!$("dlg-ext").open) return clearInterval(guidePoll);
    loadIntegration();
  }, 1500);
}
async function openExtPage(id: string) {
  copy($("ext-path").textContent || "", "browser.copiedPicker");
  try { await invoke("open_extensions_page", { browser: id }); }
  catch (e) { toast(esc(String(e)), "err"); }
}
$("ext-browsers").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-open-ext]"); if (b) openExtPage(b.dataset.openExt!); });
$("ext-copy").innerHTML = icon("copy");
$("ext-copy").onclick = () => copy($("ext-path").textContent || "", "browser.copied");
$("ext-open").onclick = () => call("open_extension_folder");
$("ext-ff-store").onclick = (e) => { e.preventDefault(); openStore("firefox"); };
$("onboard").addEventListener("click", async (e) => {
  if (target(e).closest<HTMLElement>("[data-guide]")) return openExtensionGuide();
  const s = target(e).closest<HTMLElement>("[data-store]");
  if (s) return openStore(s.dataset.store!);
  if (target(e).closest<HTMLElement>("[data-dismiss]")) {
    await saveSettings({ ...settings(), onboardingDismissed: true });
    renderOnboard();
  }
});
async function openStore(browser: string) {
  await call("open_store", { browser });
  toast(t(browser === "firefox" ? "browser.firefoxToast" : "browser.storeToast"), "ok");
}
function renderBrowserPanel() {
  const i = state.integration;
  if (!i) return;
  const store = i.storeAvailable;
  const hint = t("browser.hint");
  const connected = i.browsers.filter((b) => b.lastSeen).sort((a, b) => (b.lastSeen || 0) - (a.lastSeen || 0));
  const logo = (b: BrowserStatus, cls = "") => `<img class="blogo ${cls}" src="browsers/${b.id}.svg" alt="" width="28" height="28">`;
  $("ext-status").innerHTML = connected.length
    ? `${logo(connected[0])}<div class="sr-text"><b>${esc(t("browser.connected", { browser: connected.map((b) => b.name).join(currentLanguage === "zh-CN" ? "、" : ", ") }))}</b><span>${esc(t("browser.lastActive", { time: localizedWhen(connected[0].lastSeen) }))}</span></div>`
    : `<div class="sr-text"><b>${esc(t("browser.notConnected"))}</b><span>${esc(hint)}</span></div>`;
  const rank = (b: BrowserStatus) => (b.lastSeen ? 2 : b.installed ? 1 : 0);
  $("browser-list").innerHTML = [...i.browsers].sort((a, b) => rank(b) - rank(a)).map((b) => {
    const sub = b.lastSeen ? `${t("browser.connectedNow")} · ${t("browser.lastActive", { time: localizedWhen(b.lastSeen) })}`
      : !b.installed ? t("browser.notInstalled")
      : store && b.autoOffer ? t("browser.autoOffer") : t("browser.installed");
    return `<div class="set-row">
      ${logo(b, b.installed || b.lastSeen ? "" : "off")}
      <div class="sr-text"><b>${b.name}</b><span>${sub}</span></div>
      ${!b.lastSeen && b.installed ? `<button type="button" class="btn sm" data-add="${b.id}">${esc(t("browser.add", { browser: b.name }))}</button>` : ""}</div>`;
  }).join("");
  $("ext-saveas").hidden = !connected.length;
  // The automatic offer only works once the extension is on the store.
  ($("set-offer").closest(".set-group") as HTMLElement).hidden = !store;
}
$("set-log").onclick = () => call("open_log");
$("browser-list").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-add]"); if (b) openExtensionGuide(b.dataset.add); });

function render() {
  if (state.selected != null && !byId(state.selected)) state.selected = null;
  for (const id of [...state.picked]) if (!byId(id)) state.picked.delete(id);
  renderWhenDoneBanner();
  const list = renderList();
  renderNav();
  renderHeader(list);
  renderInspector();
}

// ---------- toasts ----------
type ToastKind = "info" | "ok" | "err" | "dl";
function toast(msg: string, kind: ToastKind = "info") {
  const el = document.createElement("div");
  el.className = "toast";
  el.dataset.language = currentLanguage;
  const ic = kind === "ok" ? "check" : kind === "err" ? "alert" : kind === "dl" ? "download" : "info";
  el.innerHTML = `<span class="t-ic ${kind}">${icon(ic)}</span><span>${msg}</span>`;
  $("toasts").append(el);
  setTimeout(() => { el.classList.add("out"); setTimeout(() => el.remove(), 200); }, 2800);
  while ($("toasts").children.length > 3) $("toasts").firstElementChild?.remove();
}
/** invoke(), with any error shown as a toast. */
async function call<K extends keyof Commands>(cmd: K, ...args: Commands[K][0] extends void ? [] : [Commands[K][0]]): Promise<Commands[K][1]> {
  try { return await invoke(cmd, ...args); } catch (e) { toast(esc(String(e)), "err"); throw e; }
}

// ---------- actions ----------
const resume = (ids: number[]) => { if (ids.length) call("resume", { ids }); };
const pause = (ids: number[]) => { if (ids.length) call("pause", { ids }); };
const copy = (text: string, key: MessageKey) => navigator.clipboard.writeText(text).then(() => toast(t(key), "ok"));
function toggle(it: Item | null | undefined) {
  if (!it || it.status === "completed") return;
  if (isActive(it)) pause([it.id]); else resume([it.id]);
}
const canRename = (it: Item | null | undefined): it is Item => !!it && it.status === "completed";
let renameId: number | null = null;
let renameSeq = 0;
let renameBusy = false;
let renameRawError: string | null = null;
function showRenameError(raw: string | null) {
  renameRawError = raw;
  const el = $("rename-error");
  el.textContent = raw === null ? "" : localizedRenameError(currentLanguage, raw);
  el.hidden = raw === null;
}
function askRename(it: Item) {
  const latest = resolveRenamableItem(state.items, it.id);
  if (!latest || !canRename(latest)) return;
  hideMenu();
  renameId = latest.id;
  renameSeq += 1;
  renameBusy = false;
  const input = $("rename-name") as HTMLInputElement;
  input.value = latest.filename;
  input.readOnly = false;
  showRenameError(null);
  ($("rename-ok") as HTMLButtonElement).disabled = false;
  $("dlg-rename").showModal();
  input.focus();
  input.setSelectionRange(0, renameSelectionEnd(latest.filename));
}
$("rename-cancel").addEventListener("click", () => $("dlg-rename").close());
$("rename-name").addEventListener("input", () => { if (renameRawError !== null) showRenameError(null); });
$("form-rename").addEventListener("submit", async (e) => {
  e.preventDefault();
  if (renameBusy || renameId == null) return;
  const seq = ++renameSeq;
  const id = renameId;
  const input = $("rename-name") as HTMLInputElement;
  const filename = input.value;
  renameBusy = true;
  input.readOnly = true;
  ($("rename-ok") as HTMLButtonElement).disabled = true;
  try {
    const updated = await invoke("rename_download", { id, filename });
    if (seq !== renameSeq || !$("dlg-rename").open) return;
    replaceRenamedItem(state.items, updated);
    $("dlg-rename").close();
    render();
  } catch (error) {
    if (seq !== renameSeq || !$("dlg-rename").open) return;
    input.readOnly = false;
    showRenameError(String(error));
    input.focus();
  } finally {
    if (seq === renameSeq) {
      renameBusy = false;
      ($("rename-ok") as HTMLButtonElement).disabled = false;
    }
  }
});
$("dlg-rename").addEventListener("close", () => {
  if (!shouldResetRenameOnClose($("dlg-rename").open)) return;
  renameSeq += 1;
  renameBusy = false;
  renameId = null;
  renameRawError = null;
  ($("rename-name") as HTMLInputElement).readOnly = false;
  ($("rename-ok") as HTMLButtonElement).disabled = false;
});
function askDelete(it: Item | null | undefined) {
  if (!it) return;
  deleteContext = [it];
  renderDelete();
  $("dlg-delete").showModal();
}
function renderDelete(reset = true) {
  const items = deleteContext;
  const dlg = $("dlg-delete");
  if (!items) return;
  const live = items.filter((i) => i.status !== "completed").length;
  const many = items.length > 1;
  $("del-title").textContent = t(many ? "delete.manyTitle" : live ? "delete.cancelTitle" : "delete.removeTitle", { count: items.length });
  $("del-text").textContent = t(many ? live ? "delete.manyLiveText" : "delete.manyText" : live ? "delete.cancelText" : "delete.removeText", { name: items[0].filename, live, count: items.length });
  $("del-ok").textContent = t(many ? "delete.confirmMany" : live ? "action.cancelDownload" : "action.remove", { count: items.length });
  if (reset) $("del-files").checked = false;
  $("del-files-row").hidden = live === items.length;
  dlg.returnValue = "";
  dlg.onclose = () => {
    if (dlg.returnValue !== "ok") return;
    call("remove", { ids: items.map((i) => i.id), deleteFiles: $("del-files").checked });
    if (many) state.picked.clear(); else state.picked.delete(items[0].id);
    toast(t(many ? "toast.removedMany" : live ? "toast.cancelled" : "toast.removed", { count: items.length }), "ok");
  };
}
let deleteContext: Item[] | null = null;
// The downloads an action applies to. While picking several, exactly the ticked
// ones on screen (what the bar counts); otherwise the selected one.
const chosen = (): Item[] => {
  if (selecting || state.picked.size > 1) return visible().filter((i) => state.picked.has(i.id));
  const ids = new Set(state.picked);
  if (state.selected != null) ids.add(state.selected);
  return state.items.filter((i) => ids.has(i.id));
};
function askDeleteMany(items: Item[]) {
  if (items.length < 2) return askDelete(items[0]);
  deleteContext = items;
  renderDelete();
  $("dlg-delete").showModal();
}
function manyMenu(items: Item[], x: number, y: number, above = false) {
  const ids = items.map((i) => i.id);
  showMenuAt(x, y, { kind: "many", items, above }, [
    { title: t("menu.selected", { count: items.length }) },
    { icon: "pause", label: t("action.pauseCount", { count: items.length }), run: () => pause(ids) },
    { icon: "play", label: t("action.resumeCount", { count: items.length }), run: () => resume(ids) },
    "-",
    { icon: "trash", label: t("action.removeCount", { count: items.length }), danger: true, run: () => askDeleteMany(items) },
  ]);
}
function act(name: string, it: Item | null | undefined, anchor?: HTMLElement) {
  if (!it) return;
  switch (name) {
    case "open": return void call("open_file", { id: it.id });
    case "folder": return void call("open_folder", { id: it.id });
    case "window": return void call("show_download_window", { id: it.id });
    case "pause": return pause([it.id]);
    case "resume": return resume([it.id]);
    case "browser": return void call("open_in_browser", { url: it.url });
    case "copy": return void copy(it.url, "toast.linkCopied");
    case "copy-path": return void copy(it.path, "toast.pathCopied");
    case "delete": return askDelete(it);
    case "more": { const r = anchor!.getBoundingClientRect(); return itemMenu(it, r.right - 220, r.top - 8, true); }
  }
}
function select(id: number | null, scroll = true) {
  state.selected = id;
  render();
  if (scroll && id != null) rowEls.get(id)?.scrollIntoView({ block: "nearest" });
}
function move(d: number) {
  const ids = orderIds();
  if (!ids.length) return;
  const i = state.selected == null ? -1 : ids.indexOf(state.selected);
  select(ids[i < 0 ? (d > 0 ? 0 : ids.length - 1) : Math.max(0, Math.min(ids.length - 1, i + d))]);
}

// ---------- menus ----------
interface MenuEntry { label: string; icon?: string; keys?: string[]; enabled?: boolean; danger?: boolean; checked?: boolean; dot?: string; run: () => void }
type MenuLine = MenuEntry | "-" | { title: string };
function showMenu(x: number, y: number, entries: MenuLine[], above = false) {
  const menu = $("menu");
  menu.innerHTML = entries.map((e, i) => e === "-" ? `<div class="msep"></div>` : "title" in e ? `<div class="mtitle">${e.title}</div>` :
    `<button data-i="${i}" class="${e.danger ? "danger" : ""}" ${e.enabled === false ? "disabled" : ""}>${e.icon ? icon(e.icon) : e.dot ? `<span class="ni-dot" style="background:${e.dot};margin:0 3px"></span>` : ""}<span>${e.label}</span>${e.checked ? `<span class="mcheck">${icon("check")}</span>` : e.keys ? `<span class="mh">${e.keys.map((k) => `<kbd>${k}</kbd>`).join("")}</span>` : ""}</button>`).join("");
  menu.onclick = (ev) => { const b = target(ev).closest<HTMLElement>("button[data-i]"); if (b) { hideMenu(); (entries[Number(b.dataset.i)] as MenuEntry).run(); } };
  menu.hidden = false;
  const r = menu.getBoundingClientRect();
  if (above) y = y - r.height;
  menu.style.left = `${Math.max(8, Math.min(x, innerWidth - r.width - 8))}px`;
  menu.style.top = `${Math.max(8, Math.min(y, innerHeight - r.height - 8))}px`;
}
function hideMenu() { $("menu").hidden = true; menuContext = null; }
function showMenuAt(x: number, y: number, context: MenuSpec, entries: MenuLine[]) {
  showMenu(x, y, entries, context.above);
  menuContext = { ...context, x, y };
}
async function downloadNext(it: Item) {
  const ok = await invoke("download_next", { id: it.id }).catch(() => false);
  toast(t(ok ? "toast.downloadNext" : "toast.notQueued"), ok ? "ok" : undefined);
}
// A link that expired: copy the fresh one, then this carries on where it stopped.
async function replaceLink(it: Item) {
  const url = await readClip();
  if (!url) return toast(t("toast.copyNewLink"));
  try { await invoke("set_url", { id: it.id, url }); toast(t("toast.linkReplaced"), "ok"); }
  catch (e) { toast(esc(String(e)), "err"); }
}
function itemMenu(it: Item, x: number, y: number, above = false) {
  showMenuAt(x, y, { kind: "item", item: it, above }, [
    { icon: "open", label: t("common.open"), keys: ["Enter"], enabled: it.status === "completed", run: () => act("open", it) },
    { icon: "folder", label: t("action.showFolder"), keys: ["O"], run: () => act("folder", it) },
    ...(it.status !== "completed" ? [{ icon: "app", label: t("action.showWindow"), run: () => act("window", it) }] : []),
    ...(canRename(it) ? [{ icon: "pencil", label: t("action.renameEllipsis"), keys: ["F2"], run: () => askRename(it) }] : []),
    "-",
    isActive(it) ? { icon: "pause", label: t("action.pause"), keys: ["Space"], run: () => pause([it.id]) }
      : { icon: it.status === "error" ? "retry" : "play", label: t(it.status === "error" ? "action.retry" : "action.resume"), keys: ["Space"], enabled: it.status !== "completed", run: () => resume([it.id]) },
    { icon: "play", label: t("action.downloadNext"), enabled: it.status === "queued", run: () => downloadNext(it) },
    { icon: "open", label: t("action.downloadBrowser"), enabled: it.status === "error", run: () => act("browser", it) },
    { icon: "link", label: t("action.replaceLink"), enabled: it.status === "error" || it.status === "paused", run: () => replaceLink(it) },
    { icon: "link", label: t("action.copyLink"), keys: ["C"], run: () => act("copy", it) },
    "-",
    { icon: "trash", label: t(it.status === "completed" ? "action.removeEllipsis" : "action.cancelDownloadEllipsis"), keys: ["Del"], danger: true, run: () => askDelete(it) },
  ]);
}
document.addEventListener("mousedown", (e) => { if (!target(e).closest<HTMLElement>("#menu") && !target(e).closest<HTMLElement>("#limit-btn") && !target(e).closest<HTMLElement>("[data-ins=more]")) hideMenu(); });
document.addEventListener("contextmenu", (e) => { if (!target(e).closest<HTMLElement>("input")) e.preventDefault(); });

// ---------- events ----------
// Double-click is read from mousedown's click count: a live row's details
// are replaced every half second, and "dblclick" doesn't fire when the
// element under the first click is gone by the second.
$("rows").addEventListener("click", async (e) => {
  if (!target(e).closest<HTMLElement>("[data-clear]")) return;
  const ids = state.items.filter((i) => i.status === "completed").map((i) => i.id);
  if (!ids.length) return;
  await call("remove", { ids, deleteFiles: false });
  toast(t("toast.cleared", { count: ids.length }), "ok");
});
$("rows").addEventListener("change", (e) => {
  const box = target(e).closest<HTMLInputElement>("input.r-check");
  if (!box || !selecting) return;
  const r = box.closest<HTMLElement>(".row"), id = r ? Number(r.dataset.id) : NaN;
  if (!Number.isFinite(id)) return;
  if (box.checked) state.picked.add(id); else state.picked.delete(id);
  render();
});
$("rows").addEventListener("mousedown", (e) => {
  const r = target(e).closest<HTMLElement>(".row"), it = r ? byId(Number(r.dataset.id)) : undefined;
  if (!it || e.button !== 0) return;
  if (selecting) {
    // Let native checkbox clicks drive the change event so mouse and keyboard match.
    if (target(e).closest("input.r-check")) return;
    e.preventDefault();
    if (state.picked.has(it.id)) state.picked.delete(it.id); else state.picked.add(it.id);
    render();
    return;
  }
  if (e.detail === 2) { if (it.status === "completed") act("open", it); else toggle(it); return; }
  // Ctrl/Cmd+click adds or removes one; Shift+click takes everything in between.
  if (e.ctrlKey || e.metaKey) {
    if (state.selected != null) state.picked.add(state.selected);
    if (state.picked.has(it.id) && state.selected !== it.id) state.picked.delete(it.id); else state.picked.add(it.id);
    state.selected = it.id;
    render();
    return;
  }
  if (e.shiftKey && state.selected != null) {
    const ids = orderIds(), a = ids.indexOf(state.selected), b = ids.indexOf(it.id);
    if (a >= 0 && b >= 0) { state.picked = new Set(ids.slice(Math.min(a, b), Math.max(a, b) + 1)); render(); return; }
  }
  state.picked.clear();
  select(it.id, false);
});
$("rows").addEventListener("contextmenu", (e) => {
  const r = target(e).closest<HTMLElement>(".row"), it = r ? byId(Number(r.dataset.id)) : undefined;
  if (!it) return;
  e.preventDefault();
  const items = chosen();
  if (items.length > 1 && state.picked.has(it.id)) manyMenu(items, e.clientX, e.clientY);
  else itemMenu(it, e.clientX, e.clientY);
});
$("list").addEventListener("mousedown", (e) => { if (!target(e).closest<HTMLElement>(".row") && !target(e).closest<HTMLElement>(".ghead") && !target(e).closest<HTMLElement>(".empty") && !target(e).closest<HTMLElement>("#bulk-bar") && state.selected != null) { state.selected = null; render(); } });
$("inspector").addEventListener("click", (e) => {
  const b = target(e).closest<HTMLElement>("[data-ins]");
  if (!b) return;
  if (b.dataset.ins === "close") { state.selected = null; render(); return; }
  act(b.dataset.ins!, byId(state.selected), b);
});
$("nav").addEventListener("click", (e) => {
  if (target(e).closest<HTMLElement>("[data-toggle]")) { state.typesOpen = !state.typesOpen; render(); return; }
  const b = target(e).closest<HTMLElement>("[data-view]");
  if (b) { state.view = b.dataset.view!; state.search = ""; render(); }
});
$("btn-pause-all").onclick = () => pause(visible().filter(isActive).map((i) => i.id));
$("btn-resume-all").onclick = () => resume(visible().filter((i: Item) => i.status === "paused" || i.status === "error").map((i) => i.id));
const exitSelect = () => { selecting = false; state.picked.clear(); render(); };
$("btn-select").onclick = () => { if (selecting) exitSelect(); else { selecting = true; if (state.selected != null) state.picked.add(state.selected); render(); } };
$("bulk-done").onclick = exitSelect;
$("bulk-all").onclick = () => { const ids = orderIds(); const all = ids.length && ids.every((id) => state.picked.has(id)); state.picked = all ? new Set() : new Set(ids); render(); };
$("bulk-pause").onclick = () => pause(chosen().filter(isActive).map((i) => i.id));
$("bulk-resume").onclick = () => resume(chosen().filter((i) => i.status === "paused" || i.status === "error").map((i) => i.id));
$("bulk-delete").onclick = () => { const items = chosen(); if (items.length) askDeleteMany(items); };
$("btn-add").onclick = $("empty-add").onclick = () => openComposer();
$("btn-palette").onclick = $("btn-search").onclick = () => openPalette();
$("btn-settings").onclick = () => openSettings();
$("empty-ext").onclick = () => openExtensionGuide();
$("w-min").onclick = () => appWindow?.minimize();
$("w-max").onclick = () => appWindow?.toggleMaximize();
$("w-close").onclick = () => appWindow?.close();
if (!appWindow) $("win-ctrls").hidden = true;

async function setLimit(k: number) {
  await saveSettings({ ...settings(), speedLimitKib: k });
  toast(k ? t("toast.speedLimited", { speed: `${bytes(k * 1024)}/s` }) : t("toast.speedLimitRemoved"), "ok");
}
const limitEntries = (): MenuLine[] => [
  { title: t("settings.speedLimit") },
  ...LIMITS.map((k): MenuEntry => ({ label: k ? `${bytes(k * 1024)}/s` : t("nav.noLimit"), checked: k === settings().speedLimitKib, run: () => setLimit(k) })),
  "-",
  { icon: "sliders", label: t("action.custom"), run: () => openSettings("speed") },
];
$("limit-btn").onclick = (e) => { const r = (e.currentTarget as HTMLElement).getBoundingClientRect(); showMenuAt(r.left, r.top - 6, { kind: "limit", above: true }, limitEntries()); };

document.addEventListener("keydown", (e) => {
  const mod = e.ctrlKey || e.metaKey, k = e.key;
  if (mod && k.toLowerCase() === "k") { e.preventDefault(); if (!$("dlg-palette").open) openPalette(); return; }
  if (document.querySelector("dialog[open]") || target(e).matches?.("input:not(.r-check)")) return;
  if (target(e).matches?.("input.r-check") && k === " ") return;
  if ($("menu").contains(target(e)) && (k === "Enter" || k === " ")) return;
  const it = selecting ? undefined : byId(state.selected);
  if (mod && k.toLowerCase() === "n") { e.preventDefault(); openComposer(); }
  else if (mod && k === ",") { e.preventDefault(); openSettings(); }
  else if (mod && k.toLowerCase() === "a") { e.preventDefault(); state.picked = new Set(orderIds()); render(); }
  else if (mod) return;
  else if (k === "F2") { const target = renameShortcutTarget(!$("menu").hidden, menuContext, chosen(), state.items); if (target) { e.preventDefault(); askRename(target); } }
  else if ((k === "ArrowDown" || k === "j") && !selecting) { e.preventDefault(); move(1); }
  else if ((k === "ArrowUp" || k === "k") && !selecting) { e.preventDefault(); move(-1); }
  else if (k === " ") { if (it) { e.preventDefault(); toggle(it); } }
  else if (k === "Enter" && it) { e.preventDefault(); if (it.status === "completed") act("open", it); else toggle(it); }
  else if ((k === "Delete" || k === "Backspace") && (it || state.picked.size)) { e.preventDefault(); const items = chosen(); if (items.length) askDeleteMany(items); }
  else if (k === "o" && it) act("folder", it);
  else if (k === "c" && it) act("copy", it);
  else if (k === "n") openComposer();
  else if (k === "/") { e.preventDefault(); openPalette(); }
  else if (k === "Escape") { selecting = false; state.selected = null; state.picked.clear(); render(); }
});

document.addEventListener("paste", (e) => {
  if (document.querySelector("dialog[open]") || target(e).closest?.("input, textarea, select")) return;
  const text = e.clipboardData?.getData("text") || "";
  const { urls, expanded } = expandPastedLinks(text);
  if (urls.length > 1 || (urls.length === 1 && expanded)) {
    e.preventDefault();
    openLinkReview(urls);
    return;
  }
  const url = firstUrl(text);
  if (url) openComposer({ url });
});
let drag = 0;
document.addEventListener("dragenter", (e) => { if ([...(e.dataTransfer?.types || [])].some((t) => t === "text/uri-list" || t === "text/plain")) { drag++; $("drop").hidden = false; } });
document.addEventListener("dragleave", () => { if (--drag <= 0) { drag = 0; $("drop").hidden = true; } });
document.addEventListener("dragover", (e) => e.preventDefault());
document.addEventListener("drop", (e) => {
  e.preventDefault(); drag = 0; $("drop").hidden = true;
  const url = firstUrl(e.dataTransfer?.getData("text/uri-list") || e.dataTransfer?.getData("text/plain"));
  if (url) openComposer({ url });
});

// ---------- command palette ----------
interface PalItem { id: string; label: string; icon?: string; type?: string; status?: Item; sub?: string; keys?: string[]; run: () => void }
type PalLine = PalItem | { title: string };
type MenuSpec = { above: boolean } & ({ kind: "item"; item: Item } | { kind: "many"; items: Item[] } | { kind: "limit" });
type MenuKind = MenuSpec & { x: number; y: number };
let menuContext: MenuKind | null = null;
const pal: { items: PalLine[]; sel: number } = { items: [], sel: 0 };
const selectable = () => pal.items.filter((i): i is PalItem => !("title" in i));
function paletteItems(q: string): PalLine[] {
  q = q.trim().toLowerCase();
  const match = (s: string) => !q || s.toLowerCase().includes(q);
  const out: PalLine[] = [];
  const actions: PalItem[] = [
    { id: "add", icon: "plus", label: t("download.title"), keys: ["Ctrl", "N"], run: () => openComposer() },
    { id: "pause", icon: "pause", label: t("palette.pauseAll"), run: () => pause(state.items.filter(isActive).map((i) => i.id)) },
    { id: "resume", icon: "play", label: t("palette.resumeAll"), run: () => resume(state.items.filter((i) => i.status === "paused" || i.status === "error").map((i) => i.id)) },
    ...LIMITS.map((k): PalItem => ({ id: `limit-${k}`, icon: "gauge", label: k ? t("palette.limit", { speed: `${bytes(k * 1024)}/s` }) : t("palette.noLimit"), run: () => setLimit(k) })),
    { id: "settings", icon: "settings", label: t("command.openSettings"), keys: ["Ctrl", ","], run: () => openSettings() },
    { id: "browser", icon: "globe", label: t("palette.browser"), run: () => openExtensionGuide() },
  ].filter((a) => match(a.label));
  const views: PalItem[] = [
    ...Object.entries(VIEWS).map(([k, v]): PalItem => ({ id: `view-${k}`, icon: v.icon, label: t("palette.goTo", { view: t(v.name) }), run: () => { state.view = k; render(); } })),
    ...Object.keys(CATS).map((c): PalItem => ({ id: `category-${c}`, type: c, label: t("palette.goTo", { view: categoryName(c) }), run: () => { state.view = c; render(); } })),
  ].filter((a) => match(a.label));
  const dls = state.items.filter((i) => q && (i.filename.toLowerCase().includes(q) || i.url.toLowerCase().includes(q))).slice(0, 8)
    .map((i): PalItem => ({ id: `download-${i.id}`, status: i, label: i.filename, sub: t(STATUS[i.status]), run: () => { state.view = "all"; select(i.id); } }));
  if (dls.length) out.push({ title: t("palette.downloads") }, ...dls);
  if (actions.length) out.push({ title: t("palette.actions") }, ...actions);
  if (views.length && q) out.push({ title: t("palette.navigation") }, ...views);
  else if (!q) out.push({ title: t("palette.navigation") }, ...views.slice(0, 4));
  return out;
}
function renderPalette() {
  const focused = document.activeElement instanceof HTMLElement ? document.activeElement.dataset.command : undefined;
  const q = $("pal-q").value;
  pal.items = paletteItems(q);
  const sel = selectable();
  pal.sel = Math.max(-1, Math.min(pal.sel, sel.length - 1));
  let n = -1;
  $("pal-list").innerHTML = sel.length ? pal.items.map((i) => {
    if ("title" in i) return `<div class="pal-sec">${i.title}</div>`;
    n++;
    const ic = i.status ? statusIcon(i.status) : i.type ? typeIcon(i.type) : icon(i.icon || "file");
    return `<button class="pal-item ${n === pal.sel ? "on" : ""}" data-n="${n}" data-command="${i.id}"><span class="pi-ic">${ic}</span><span class="pi-label">${esc(i.label)}${i.sub ? `<span class="pi-sub">${i.sub}</span>` : ""}</span>${i.keys ? `<span class="pi-right">${i.keys.map((k) => `<kbd>${k}</kbd>`).join("")}</span>` : ""}</button>`;
  }).join("") : `<div class="pal-empty">${esc(t("palette.noResults", { query: q }))}</div>`;
  $("pal-list").querySelector(".pal-item.on")?.scrollIntoView({ block: "nearest" });
  if (focused !== undefined) {
    const command = selectable().find((item) => item.id === focused);
    if (command) {
      pal.sel = selectable().indexOf(command);
      $("pal-list").querySelectorAll(".pal-item").forEach((item) => item.classList.toggle("on", (item as HTMLElement).dataset.command === command.id));
      $("pal-list").querySelector<HTMLButtonElement>(`[data-command="${command.id}"]`)?.focus();
    } else {
      pal.sel = -1;
      $("pal-list").querySelectorAll(".pal-item").forEach((item) => item.classList.remove("on"));
      $("pal-q").focus();
    }
  }
}
function openPalette() {
  pal.sel = 0;
  $("pal-q").value = "";
  renderPalette();
  $("dlg-palette").showModal();
  $("pal-q").focus();
}
function runPalette(n: number) {
  const item = selectable()[n];
  if (!item) return;
  $("dlg-palette").close();
  item.run();
}
$("pal-q").addEventListener("input", () => { pal.sel = 0; renderPalette(); });
$("pal-q").addEventListener("keydown", (e) => {
  const count = selectable().length;
  if (e.key === "ArrowDown") { e.preventDefault(); pal.sel = (pal.sel + 1) % Math.max(1, count); renderPalette(); }
  else if (e.key === "ArrowUp") { e.preventDefault(); pal.sel = pal.sel < 0 ? count - 1 : (pal.sel - 1 + count) % Math.max(1, count); renderPalette(); }
  else if (e.key === "Enter") { e.preventDefault(); runPalette(pal.sel); }
});
$("pal-list").addEventListener("mousemove", (e) => {
  const b = target(e).closest<HTMLElement>(".pal-item");
  if (b && Number(b.dataset.n) !== pal.sel) { pal.sel = Number(b.dataset.n); $("pal-list").querySelectorAll(".pal-item").forEach((x) => x.classList.toggle("on", x === b)); }
});
$("pal-list").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>(".pal-item"); if (b) runPalette(Number(b.dataset.n)); });
$("dlg-palette").addEventListener("click", (e) => { if (e.target === $("dlg-palette")) $("dlg-palette").close(); });

// ---------- composer (new download) ----------
const add: { headers: Header[]; seq: number; timer: number; dirTouched: boolean; dir: string; info: ProbeInfo | null; suggest: string; kind: "idle" | "loading" | "error" | "done"; errorKey: "composer.invalidUrl" | "composer.reachLink" | "composer.metalinkError"; error: string } =
  { headers: [], seq: 0, timer: 0, dirTouched: false, dir: "", info: null, suggest: "", kind: "idle", errorKey: "composer.invalidUrl", error: "" };
interface ComposerInput { url: string; headers?: Header[]; filename?: string | null }
function openComposer(incoming?: ComposerInput) {
  const dlg = $("dlg-add");
  if (dlg.open) return;
  add.headers = incoming?.headers || [];
  add.suggest = incoming?.filename || "";
  add.dirTouched = false;
  add.info = null;
  add.dir = state.settings?.downloadDir || "";
  $("add-url").value = incoming?.url || "";
  $("add-file").hidden = true;
  renderChips();
  setState("idle");
  dlg.showModal();
  $("add-url").focus();
  if (incoming?.url) probe();
}
// Opt-in: switching back to SwiftDL after copying a download link offers to download it.
let lastClip = "";
window.addEventListener("focus", async () => {
  if (!state.settings?.watchClipboard || $("dlg-add").open || $("dlg-settings").open || $("dlg-power").open || powerState.active !== null) return;
  const u = await readClip();
  if (!u || u === lastClip) return;
  const file = /\.(zip|rar|7z|iso|exe|msi|dmg|pkg|deb|rpm|apk|mp4|mkv|mp3|flac|pdf|torrent)(\?|#|$)/i.test(u) || /^magnet:/i.test(u);
  if (!file && !(await invoke("is_media_url", { url: u }).catch(() => false))) return;
  if ($("dlg-add").open || $("dlg-settings").open || $("dlg-power").open || powerState.active !== null) return;
  lastClip = u;
  openComposer({ url: u });
});
const readClip = (): Promise<string | undefined> => (navigator.clipboard?.readText?.() || Promise.resolve("")).then(firstUrl).catch(() => undefined);
function setState(kind: "idle" | "loading" | "error" | "done", msg = "") {
  add.kind = kind;
  const el = $("add-state");
  el.className = `comp-state ${kind === "error" ? "err" : ""}`;
  el.innerHTML = kind === "loading" ? `<span class="spinner"></span>${t("composer.loading")}` : kind === "error" ? `${icon("alert")}${esc(msg)}` : kind === "idle" ? t("composer.idle") : "";
  el.hidden = kind === "done";
  $("add-start").disabled = $("add-later").disabled = kind !== "done";
}
function renderChips() {
  const i = add.info;
  const folder = add.dir.split(/[\\/]/).filter(Boolean).slice(-2).join(" / ") || add.dir;
  $("add-chips").innerHTML = i ? [
    `<span class="chip">${icon("hash")}<span>${i.size != null ? bytes(i.size) : t("composer.unknownSize")}</span></span>`,
    `<span class="chip"><i class="dot" style="background:${(CATS[i.category] || CATS.Other).color}"></i><span>${esc(categoryName(i.category))}</span></span>`,
    i.resumable ? `<span class="chip ok">${icon("bolt")}<span>${t("composer.connections", { count: state.settings?.connections || 8 })}</span></span>` : `<span class="chip warn">${icon("info")}<span>${t("composer.noResume")}</span></span>`,
    `<button type="button" class="chip" id="add-folder" title="${esc(add.dir)}">${icon("folder")}<span>${esc(folder)}</span>${icon("chevDown")}</button>`,
  ].join("") : "";
}
async function probe() {
  const url = $("add-url").value.trim();
  if (!/^(https?:\/\/|ftp:\/\/|magnet:\?)\S+/i.test(url)) {
    add.info = null; $("add-file").hidden = true; renderChips();
    if (url) { add.errorKey = "composer.invalidUrl"; add.error = ""; setState("error", t(add.errorKey)); } else setState("idle");
    return;
  }
  // A playlist page: choose which videos, and video or audio.
  if (await invoke("is_playlist_url", { url }).catch(() => false)) {
    $("dlg-add").close();
    openPlaylist(url);
    return;
  }
  // A Metalink lists several mirrors of one file: download from all of them.
  if (/\.(meta4|metalink)(\?|#|$)/i.test(url)) {
    try {
      const [name, n] = await invoke("add_metalink", { url });
      $("dlg-add").close();
      if (state.view !== "all" && state.view !== "active") state.view = "all";
      toast(esc(t(pluralKey("composer.metalinkAdded", n), { name, count: n })), "dl");
    } catch (e) { add.errorKey = "composer.metalinkError"; add.error = String(e); setState("error", t(add.errorKey, { error: add.error })); }
    return;
  }
  const seq = ++add.seq;
  // Video sites need a quality and torrents a file choice: their own window.
  const special = await invoke("is_media_url", { url }).catch(() => false) || await invoke("is_torrent_url", { url, filename: null }).catch(() => false);
  if (special) {
    $("dlg-add").close();
    invoke("open_new_download", { url });
    return;
  }
  setState("loading");
  try {
    const info = await invoke("probe_url", { url, headers: add.headers });
    if (seq !== add.seq) return;
    add.info = info;
    if (!add.dirTouched) add.dir = info.dir;
    // A name from the extension (e.g. the video page's title) beats a
    // generic server name like "videoplayback".
    $("add-filename").value = /\.[a-z0-9]{2,5}$/i.test(add.suggest) ? add.suggest : info.filename;
    $("add-tile").innerHTML = ftile(info);
    $("add-sub").textContent = host(url);
    $("add-file").hidden = false;
    renderChips();
    setState("done");
  } catch (e) {
    if (seq !== add.seq) return;
    add.info = null; $("add-file").hidden = true; renderChips();
    add.errorKey = "composer.reachLink"; add.error = String(e);
    setState("error", t(add.errorKey, { error: add.error }));
  }
}
// ---------- playlists ----------
type PlEntry = { url: string; title: string; duration: number | null };
const pl = { items: [] as PlEntry[], picked: new Set<string>(), mode: "high", loading: false, error: "", seq: 0 };
const length = (s: number | null) => (s ? (s >= 3600 ? `${Math.floor(s / 3600)}:${String(Math.floor((s % 3600) / 60)).padStart(2, "0")}:${String(Math.floor(s % 60)).padStart(2, "0")}` : `${Math.floor(s / 60)}:${String(Math.floor(s % 60)).padStart(2, "0")}`) : "");
function renderPlaylistRows() {
  $("pl-list").innerHTML = pl.items.map((f) => `<label class="grab-row"><input type="checkbox" data-u="${esc(f.url)}"${pl.picked.has(f.url) ? " checked" : ""}><span class="gn" title="${esc(f.title)}">${esc(f.title)}</span><span class="gh">${length(f.duration)}</span></label>`).join("");
  $("pl-list").querySelectorAll<HTMLInputElement>("input[data-u]").forEach((input) => { input.onchange = () => {
    input.checked ? pl.picked.add(input.dataset.u!) : pl.picked.delete(input.dataset.u!);
    // Keep duplicate URL entries in sync without rebuilding the focused row.
    $("pl-list").querySelectorAll<HTMLInputElement>("input[data-u]").forEach((other) => {
      if (other.dataset.u === input.dataset.u) other.checked = input.checked;
    });
    renderPlaylistControls();
  }; });
}
function renderPlaylistControls() {
  $("pl-chips").querySelectorAll<HTMLElement>("[data-m]").forEach((c) => c.classList.toggle("on", c.dataset.m === pl.mode));
  const n = pl.items.filter((e) => pl.picked.has(e.url)).length;
  $("pl-go").disabled = !n;
  $("pl-go").textContent = n ? countText("playlist.downloadCount", n) : t("common.download");
  $("pl-all").textContent = t(pl.items.length && n === pl.items.length ? "common.selectNone" : "common.selectAll");
}
function renderPlaylist() { renderPlaylistRows(); renderPlaylistControls(); }
function renderPlaylistState() {
  $("pl-state").textContent = pl.loading ? t("playlist.loading") : pl.error ? t("playlist.error", { error: pl.error }) : t("playlist.count", { count: pl.items.length });
}
async function openPlaylist(url: string) {
  const seq = beginPlaylistRequest(pl);
  pl.items = []; pl.picked.clear(); pl.mode = "high";
  $("pl-title").textContent = "";
  renderPlaylistState(); renderPlaylist();
  $("dlg-playlist").showModal();
  try {
    const info = await invoke("probe_playlist", { url }).then(
      (value) => finishPlaylistRequest(pl, seq, { status: "fulfilled", value }),
      (reason) => finishPlaylistRequest(pl, seq, { status: "rejected", reason }),
    );
    if (!info) { renderPlaylistState(); return; }
    pl.items = info.entries; pl.picked = new Set(info.entries.map((e) => e.url));
    $("pl-title").textContent = info.title;
    renderPlaylistState(); renderPlaylist();
  } catch (e) {
    finishPlaylistRequest(pl, seq, { status: "rejected", reason: e });
    renderPlaylistState();
  }
}
$("pl-x").onclick = () => $("dlg-playlist").close();
$("dlg-playlist").addEventListener("close", () => cancelPlaylistRequest(pl, $("dlg-playlist").open));
$("pl-chips").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-m]"); if (b) { pl.mode = b.dataset.m!; renderPlaylistControls(); } });
$("pl-all").onclick = () => { const all = pl.items.every((e) => pl.picked.has(e.url)); pl.picked = all ? new Set() : new Set(pl.items.map((e) => e.url)); renderPlaylistRows(); renderPlaylistControls(); };
$("pl-go").onclick = async () => {
  const seq = pl.seq;
  const entries = pl.items.filter((e) => pl.picked.has(e.url)).map((e) => ({ url: e.url, title: e.title }));
  const n = await invoke("add_playlist", { entries, mode: pl.mode }).catch(() => 0);
  // A delayed submit must not close a playlist dialog reopened for another URL.
  if (seq === pl.seq) $("dlg-playlist").close();
  if (state.view !== "all" && state.view !== "active") state.view = "all";
  toast(countText("toast.adding", n), "dl");
};

// ---------- find files on a page ----------
type Found = { url: string; name: string };
const grab: { all: Found[]; picked: Set<string>; cat: string; q: string; state: "idle" | "loading" | "files" | "none" | "error" | "review"; error: string } = { all: [], picked: new Set(), cat: "File", q: "", state: "idle", error: "" };
let grabRequest = 0;
let grabSubmitting = false;
function renderGrabHeader() {
  const review = grab.state === "review";
  $("grab-title").textContent = t(review ? "grab.reviewTitle" : "composer.findFiles");
  $("grab-url").hidden = review;
}
function renderGrabState() {
  if (grab.state === "review") {
    $("grab-state").textContent = countText("grab.review", grab.all.length);
    return;
  }
  const key = grab.state === "loading" ? "grab.loading" : grab.state === "files" ? "grab.files" : grab.state === "none" ? "grab.none" : grab.state === "error" ? "grab.error" : null;
  $("grab-state").textContent = key ? t(key, { count: grab.all.filter((f) => looksLikeFile(f.name)).length, error: grab.error }) : "";
}
const looksLikeFile = (n: string) => /\.[a-z0-9]{2,5}$/i.test(n) && !/\.(html?|php|aspx?|jsp|js|css|json|xml|map)$/i.test(n);
function grabVisible(): Found[] {
  return grab.all.filter((f) => (grab.cat === "File" ? looksLikeFile(f.name) : grab.cat === "All" ? true : looksLikeFile(f.name) && catOf(f.name, state.settings?.categories) === grab.cat));
}
function renderGrabRows() {
  const list = grabVisible();
  $("grab-list").innerHTML = list.map((f) => `<label class="grab-row"><input type="checkbox" data-u="${esc(f.url)}"${grab.picked.has(f.url) ? " checked" : ""}><span class="gn" title="${esc(f.url)}">${esc(f.name || f.url)}</span><span class="gh">${esc(host(f.url))}</span></label>`).join("") || `<p class="muted" style="padding:10px 12px" data-i18n="grab.empty">${t("grab.empty")}</p>`;
  $("grab-list").querySelectorAll<HTMLInputElement>("input[data-u]").forEach((input) => { input.onchange = () => {
    const url = input.dataset.u!;
    input.checked ? grab.picked.add(url) : grab.picked.delete(url);
    $("grab-list").querySelectorAll<HTMLInputElement>("input[data-u]").forEach((other) => { if (other !== input && other.dataset.u === url) other.checked = input.checked; });
    renderGrabControls();
  }; });
}
function renderGrabChips() {
  const cats = ["File", ...Object.keys(CATS).filter((c) => c !== "Other" && grab.all.some((f) => looksLikeFile(f.name) && catOf(f.name, state.settings?.categories) === c)), "All"];
  $("grab-chips").innerHTML = cats.map((c) => `<button type="button" class="chip${c === grab.cat ? " on" : ""}" data-c="${c}"><span>${c === "File" ? t("grab.allFiles") : c === "All" ? t("grab.everyLink") : esc(categoryName(c))}</span></button>`).join("");
}
function renderGrabControls() {
  const list = grabVisible();
  $("grab-chips").querySelectorAll<HTMLElement>("[data-c]").forEach((chip) => {
    const c = chip.dataset.c!;
    chip.classList.toggle("on", c === grab.cat);
    chip.textContent = c === "File" ? t("grab.allFiles") : c === "All" ? t("grab.everyLink") : categoryName(c);
  });
  const n = grab.picked.size;
  $("grab-go").disabled = !n || grabSubmitting;
  $("grab-go").textContent = n ? countText("grab.downloadCount", n) : t("common.download");
  $("grab-all").textContent = t(list.length && list.every((f) => grab.picked.has(f.url)) ? "common.selectNone" : "common.selectAll");
}
function renderGrab() { renderGrabRows(); renderGrabChips(); renderGrabControls(); }
async function loadGrab() {
  const url = $("grab-url").value.trim();
  if (!/^https?:\/\//i.test(url)) return;
  const req = ++grabRequest;
  grab.state = "loading"; grab.error = ""; renderGrabState();
  try {
    const found = await invoke("grab_page", { url });
    if (req !== grabRequest) return;
    grab.all = found;
    grab.picked.clear();
    grab.state = grab.all.length ? "files" : "none";
    renderGrabState(); renderGrab();
  } catch (e) { if (req !== grabRequest) return; grab.state = "error"; grab.error = String(e); renderGrabState(); }
}
$("add-grab").onclick = () => {
  const url = $("add-url").value.trim();
  $("dlg-add").close();
  grabRequest++;
  $("grab-url").value = /^https?:\/\//i.test(url) ? url : "";
  grab.all = []; grab.picked.clear(); grab.cat = "File"; grab.state = "idle"; grab.error = ""; renderGrabHeader(); renderGrabState(); renderGrab();
  $("dlg-grab").showModal();
  $("grab-url").focus();
  if ($("grab-url").value) loadGrab();
};
$("grab-x").onclick = () => $("dlg-grab").close();
$("dlg-grab").addEventListener("close", () => { grabRequest++; });
$("grab-url").addEventListener("keydown", (e) => { if (e.key === "Enter") { e.preventDefault(); loadGrab(); } });
$("grab-url").addEventListener("paste", () => setTimeout(loadGrab, 50));
$("grab-chips").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-c]"); if (b) { grab.cat = b.dataset.c!; renderGrabRows(); renderGrabControls(); } });
$("grab-all").onclick = () => { const list = grabVisible(); const all = list.every((f) => grab.picked.has(f.url)); list.forEach((f) => (all ? grab.picked.delete(f.url) : grab.picked.add(f.url))); renderGrabRows(); renderGrabControls(); };
$("grab-go").onclick = async () => {
  if (grabSubmitting || !grab.picked.size) return;
  grabSubmitting = true;
  $("grab-go").disabled = true;
  try {
    const n = await invoke("add_links", { text: [...grab.picked].join("\n") }).catch(() => 0);
    $("dlg-grab").close();
    if (state.view !== "all" && state.view !== "active") state.view = "all";
    toast(countText("toast.adding", n), "dl");
  } finally {
    grabSubmitting = false;
    renderGrabControls();
  }
};

function openLinkReview(urls: string[]) {
  if ($("dlg-add").open) $("dlg-add").close();
  grabRequest++;
  $("grab-url").value = "";
  grab.all = urls.map((url) => ({ url, name: urlDisplayName(url) }));
  grab.picked = new Set(urls);
  grab.cat = "All";
  grab.q = "";
  grab.state = "review";
  grab.error = "";
  renderGrabHeader();
  renderGrabState();
  renderGrab();
  if (!$("dlg-grab").open) $("dlg-grab").showModal();
  $("grab-go").focus();
}

// Several links, or a [01-50] pattern: review them first before downloading.
$("add-url").addEventListener("paste", (e) => {
  const text = e.clipboardData?.getData("text") || "";
  const { urls, expanded } = expandPastedLinks(text);
  if (urls.length > 1 || (urls.length === 1 && expanded)) {
    e.preventDefault();
    openLinkReview(urls);
    return;
  }
  if (urls.length === 1 && /\s/.test(text.trim())) {
    e.preventDefault();
    $("add-url").value = urls[0];
    probe();
    return;
  }
  if (!urls.length && (/\s/.test(text.trim()) || /\[\d+-\d+\]/.test(text))) {
    e.preventDefault();
    toast(t("toast.pasteNoLinks"), "err");
  }
});
$("add-url").addEventListener("input", () => { clearTimeout(add.timer); add.timer = window.setTimeout(probe, 400); });
$("add-chips").addEventListener("click", async (e) => {
  if (!target(e).closest<HTMLElement>("#add-folder")) return;
  const dir = await call("pick_folder", { start: add.dir || null });
  if (dir) { add.dir = dir; add.dirTouched = true; renderChips(); }
});
$("add-paste").onclick = async () => { const u = await readClip(); if (u) { $("add-url").value = u; probe(); } else toast(t("toast.noClipboardLink")); };
$("add-x").onclick = () => $("dlg-add").close();
$("add-later").onclick = () => submitAdd(false);
$("form-add").addEventListener("submit", (e) => { e.preventDefault(); if (!$("add-start").disabled) submitAdd(true); });
$("dlg-add").addEventListener("keydown", (e) => { if ((e.ctrlKey || e.metaKey) && e.key === "Enter" && !$("add-start").disabled) { e.preventDefault(); submitAdd(true); } });
$("dlg-add").addEventListener("close", () => { add.seq++; setTimeout(nextPending, 150); });
async function submitAdd(start: boolean) {
  const filename = $("add-filename").value.trim();
  if (!filename) return;
  const id = await call("add_download", { req: { url: $("add-url").value.trim(), filename, dir: add.dir || settings().downloadDir, headers: add.headers, start } });
  $("dlg-add").close();
  if (state.view !== "all" && state.view !== "active") state.view = "all";
  select(id);
  toast(t(start ? "toast.downloading" : "toast.addedLater", { name: esc(filename) }), start ? "dl" : "ok");
}
function nextPending() {
  if ($("dlg-add").open) return;
  const inc = state.pending.shift();
  if (!inc) return;
  const headers: Header[] = [];
  if (inc.cookies) headers.push(["Cookie", inc.cookies]);
  if (inc.referrer) headers.push(["Referer", inc.referrer]);
  if (inc.userAgent) headers.push(["User-Agent", inc.userAgent]);
  openComposer({ url: inc.url, headers, filename: inc.filename });
}

// ---------- settings ----------
// Interface size: the whole window scales (the download windows keep their size).
// The whole page is zoomed by the app: CSS zoom made the layout taller than the
// window, cutting off its bottom when maximized (#29).
const applyScale = (pct?: number) => { invoke("set_zoom", { percent: pct && pct >= 80 && pct <= 160 ? pct : 100 }).catch(() => {}); };
const applyBorder = () => { invoke("set_window_border", { light: document.documentElement.dataset.theme === "light" }).catch(() => {}); };
new MutationObserver(() => applyBorder()).observe(document.documentElement, { attributes: true, attributeFilter: ["data-theme"] });
applyBorder();
let setScale = 100, setDebridProvider = "realdebrid", setVideoDef = "ask", setSponsor = "off";
function renderSponsor() { $("set-sponsor").querySelectorAll<HTMLElement>("[data-v]").forEach((b) => b.classList.toggle("on", b.dataset.v === setSponsor)); }
$("set-sponsor").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-v]"); if (b) { setSponsor = b.dataset.v!; renderSponsor(); } });
function renderVideoDef() { $("set-videodef").querySelectorAll<HTMLElement>("[data-v]").forEach((b) => b.classList.toggle("on", b.dataset.v === setVideoDef)); }
$("set-videodef").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-v]"); if (b) { setVideoDef = b.dataset.v!; renderVideoDef(); } });
// The local API needs a secret: make one when it is turned on without one.
const apiHint = () => { $("set-api-hint").textContent = t("settings.apiEndpoints", { port: $("set-api-port").value || 6800 }); };
$("set-api").addEventListener("change", () => {
  if ($("set-api").checked && !$("set-api-secret").value.trim()) {
    $("set-api-secret").value = [...crypto.getRandomValues(new Uint8Array(12))].map((b) => b.toString(16).padStart(2, "0")).join("");
  }
});
$("set-api-port").addEventListener("input", apiHint);
function renderScale() { $("set-scale").querySelectorAll<HTMLElement>("[data-v]").forEach((b) => b.classList.toggle("on", Number(b.dataset.v) === setScale)); }
$("set-scale").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-v]"); if (b) { setScale = Number(b.dataset.v); renderScale(); applyScale(setScale); } });
function renderDebridProvider() { $("set-debrid-provider").querySelectorAll<HTMLElement>("[data-v]").forEach((b) => b.classList.toggle("on", b.dataset.v === setDebridProvider)); }
$("set-debrid-provider").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-v]"); if (b) { setDebridProvider = b.dataset.v!; renderDebridProvider(); } });
let setDir = "", setLimitKib = 0, setThemeChoice = "system", setLanguage = "en", setSeed = "stop", setWhenDone = "nothing", setStartAt = 0;
let setUpdateInterval: UpdateInterval = 12, setAutoCheckUpdates = true;
function renderUpdateInterval() {
  $("set-update-interval").querySelectorAll<HTMLElement>("[data-v]").forEach((b) => b.classList.toggle("on", Number(b.dataset.v) === setUpdateInterval));
}
$("set-update-interval").addEventListener("click", (e) => {
  const b = target(e).closest<HTMLElement>("[data-v]");
  if (!b) return;
  setUpdateInterval = normalizeUpdateInterval(Number(b.dataset.v));
  renderUpdateInterval();
});
$("set-auto-check-updates").addEventListener("change", () => { setAutoCheckUpdates = $("set-auto-check-updates").checked; });
function renderLanguage() { $("set-language").querySelectorAll<HTMLElement>("[data-v]").forEach((b) => b.classList.toggle("on", b.dataset.v === setLanguage)); }
$("set-language").addEventListener("click", (e) => {
  const b = target(e).closest<HTMLElement>("[data-v]");
  if (!b) return;
  setLanguage = normalizeLanguage(b.dataset.v);
  renderLanguage();
  applyLanguage(setLanguage);
});
function renderWhenDoneChoice() {
  $("set-whendone").querySelectorAll<HTMLElement>("[data-v]").forEach((b) => b.classList.toggle("on", b.dataset.v === setWhenDone));
}
$("set-whendone").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-v]"); if (b) { setWhenDone = b.dataset.v!; renderWhenDoneChoice(); } });
// "Start at 02:00" means the next 02:00: tonight, or tomorrow if it has passed.
function nextTime(hhmm: string): number {
  const [h, m] = hhmm.split(":").map(Number);
  const d = new Date(); d.setHours(h, m, 0, 0);
  if (d.getTime() <= Date.now()) d.setDate(d.getDate() + 1);
  return d.getTime();
}
function renderStartAt() {
  const on = setStartAt > Date.now();
  $("set-startat").value = on ? new Date(setStartAt).toTimeString().slice(0, 5) : "";
  $("set-startat-hint").textContent = on ? t("settings.startAtWait", { time: new Date(setStartAt).toLocaleString(currentLanguage, { weekday: "short", hour: "2-digit", minute: "2-digit" }) }) : t("settings.startAtHint");
}
$("set-startat").addEventListener("change", () => { setStartAt = $("set-startat").value ? nextTime($("set-startat").value) : 0; renderStartAt(); });
$("set-startat-clear").addEventListener("click", () => { setStartAt = 0; renderStartAt(); });
function renderSeed() {
  $("set-seed").querySelectorAll<HTMLElement>("[data-v]").forEach((b) => b.classList.toggle("on", b.dataset.v === setSeed));
}
$("set-seed").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-v]"); if (b) { setSeed = b.dataset.v!; renderSeed(); } });
function renderThemeChoice() {
  $("set-theme").querySelectorAll<HTMLElement>("[data-v]").forEach((b) => b.classList.toggle("on", b.dataset.v === setThemeChoice));
}
// Picking a theme previews it at once; Cancel puts the saved one back.
$("set-theme").addEventListener("click", (e) => {
  const b = target(e).closest<HTMLElement>("[data-v]");
  if (!b) return;
  setThemeChoice = b.dataset.v!;
  renderThemeChoice();
  window.setTheme(setThemeChoice);
});
const restoreTheme = () => { window.setTheme(settings().theme); applyScale(settings().uiScale); applyLanguage(settings().language); };
$("dlg-settings").addEventListener("cancel", restoreTheme); // Escape
$("dlg-settings").addEventListener("close", () => { restoreTheme(); applyScale(state.settings?.uiScale); });
function openSettings(tab = "general") {
  settingsRequest += 1;
  phoneRequest += 1;
  aiRequest += 1;
  const s = settings();
  setLanguage = normalizeLanguage(s.language);
  renderLanguage();
  applyLanguage(setLanguage);
  setThemeChoice = s.theme || "system";
  renderThemeChoice();
  setSeed = s.seedUntil || "stop";
  renderSeed();
  setWhenDone = s.whenDone || "nothing";
  renderWhenDoneChoice();
  setStartAt = s.startAt || 0;
  renderStartAt();
  setDir = s.downloadDir; $("set-dir").textContent = setDir;
  $("set-sort").checked = s.sortIntoCategories;
  setCats = structuredClone(s.categories?.length ? s.categories : defaultCategories());
  $("set-cats-panel").hidden = true;
  renderCats();
  $("set-ask").checked = s.askBeforeDownload;
  $("set-notify").checked = s.notifyOnComplete;
  $("set-clip").checked = s.watchClipboard;
  $("set-startup").checked = s.runAtStartup;
  $("set-extract").checked = s.extractArchives;
  $("set-proxy").value = s.proxy || "";
  $("set-bind").value = s.bindAddress || "";
  $("set-debrid").value = s.debridToken || "";
  setDebridProvider = s.debridProvider || "realdebrid";
  renderDebridProvider();
  setScale = s.uiScale || 100;
  renderScale();
  setVideoDef = s.videoDefault || "ask";
  $("set-subs").value = s.videoSubtitles || "";
  setSponsor = s.videoSponsorblock || "off";
  renderSponsor();
  $("set-vinfo").checked = s.videoEmbedInfo ?? true;
  renderVideoDef();
  renderSpeedSettings();
  $("set-offer").checked = s.offerExtension;
  $("set-progress-win").checked = s.showProgressWindow;
  $("set-tray").checked = s.closeToTray;
  setAutoCheckUpdates = s.autoCheckUpdates !== false;
  $("set-auto-check-updates").checked = setAutoCheckUpdates;
  setUpdateInterval = normalizeUpdateInterval(s.updateIntervalHours);
  renderUpdateInterval();
  syncSettingsUpdate();
  $("set-conns").value = String(s.connections);
  $("set-concurrent").value = String(s.maxConcurrent);
  setLimitKib = s.speedLimitKib;
  renderLimits();
  showTab(tab);
  $("dlg-settings").showModal();
}
function renderSpeedSettings() {
  const s = settings();
  $("set-api").checked = s.apiEnabled;
  ($("set-api-port") as HTMLInputElement).value = String(s.apiPort || 6800);
  ($("set-api-secret") as HTMLInputElement).value = s.apiSecret || "";
  ($("set-api-lan") as HTMLInputElement).checked = s.apiLan;
  apiHint();
  loadIntegration();
}
function renderLimits() {
  $("set-limits").innerHTML = LIMITS.map((k) => `<button type="button" data-k="${k}" class="${k === setLimitKib ? "on" : ""}">${k ? bytes(k * 1024) + "/s" : t("action.off")}</button>`).join("");
  const c = $("set-limit-custom");
  if (document.activeElement !== c) c.value = LIMITS.includes(setLimitKib) ? "" : String(setLimitKib);
}
$("set-limits").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-k]"); if (b) { setLimitKib = Number(b.dataset.k); renderLimits(); } });
$("set-limit-custom").addEventListener("input", (e) => { setLimitKib = Math.max(0, Number.parseInt($("set-limit-custom").value, 10) || 0); renderLimits(); });
function showTab(tab: string) {
  $("set-nav").querySelectorAll<HTMLElement>("[data-tab]").forEach((b) => b.classList.toggle("on", b.dataset.tab === tab));
  document.querySelectorAll<HTMLElement>("[data-panel]").forEach((p) => (p.hidden = p.dataset.panel !== tab));
  // Nothing to save on these tabs (Browser has a setting only once the store listing exists).
  ($("dlg-settings").querySelector(".set-foot") as HTMLElement).hidden = tab === "about" || (tab === "browser" && !state.integration?.storeAvailable);
}
$("set-nav").addEventListener("click", (e) => { const b = target(e).closest<HTMLElement>("[data-tab]"); if (b) showTab(b.dataset.tab!); });
document.querySelectorAll<HTMLElement>(".stepper").forEach((st) => st.addEventListener("click", (e) => {
  const b = target(e).closest<HTMLElement>("[data-d]");
  if (!b) return;
  const input = $(st.dataset.for!);
  input.value = String(Math.min(+input.max, Math.max(+input.min, (+input.value || 0) + Number(b.dataset.d))));
}));
// ---------- Settings → Categories (#30) ----------
// Each category's folder (a name inside the download folder, or a full path)
// and file types. An extension belongs to one category, so typing it into one
// takes it out of the others.
let setCats: Category[] = [];
const parseExts = (v: string) => [...new Set(v.split(/[\s,;]+/).map((e) => e.trim().replace(/^\*?\./, "").toLowerCase()).filter(Boolean))];
function catsSummary() {
  $("set-cats-sum").textContent = t("settings.categoriesCount", { count: setCats.length });
}
function renderCats() {
  $("set-cats").innerHTML = setCats.map((c, i) => `<div class="cat-row">
    <span class="cat-name"><i style="background:${(CATS[c.name] || CATS.Other).color}"></i>${esc(categoryName(c.name))}</span>
    <span class="cat-folder"><input class="txt" data-i="${i}" data-f="folder" value="${esc(c.folder)}" placeholder="${esc(t("categories.folderPlaceholder"))}" spellcheck="false" autocomplete="off" title="${esc(c.folder || t("categories.folderTitle"))}"><button type="button" class="sq-btn" data-pick="${i}" title="${esc(t("categories.folderTitle"))}">${icon("folder")}</button></span>
    <input class="txt" data-i="${i}" data-f="ext" value="${esc(c.extensions.join(", "))}" placeholder="${esc(t("categories.extensionsPlaceholder"))}" title="${esc(t("categories.extensionsTitle"))}" spellcheck="false" autocomplete="off">
  </div>`).join("");
  catsSummary();
}
$("set-cats-edit").onclick = () => { const p = $("set-cats-panel"); p.hidden = !p.hidden; $("set-cats-edit").textContent = t(p.hidden ? "settings.edit" : "browser.done"); };
$("set-cats-reset").onclick = () => { setCats = defaultCategories(); renderCats(); };
$("set-cats").addEventListener("input", (e) => {
  const t = target(e) as HTMLInputElement;
  const c = setCats[Number(t.dataset.i)];
  if (!c) return;
  if (t.dataset.f === "folder") { c.folder = t.value; t.title = t.value; }
  else c.extensions = parseExts(t.value);
  catsSummary();
});
// Leaving a file-types box: take its extensions out of the other categories.
$("set-cats").addEventListener("change", (e) => {
  const input = target(e) as HTMLInputElement;
  if (input.dataset.f !== "ext") return;
  const c = setCats[Number(input.dataset.i)];
  const moved: string[] = [];
  for (const o of setCats) {
    if (o === c) continue;
    const keep = o.extensions.filter((x) => !c.extensions.includes(x));
    if (keep.length !== o.extensions.length) {
      moved.push(t("categories.movedFrom", { types: `.${o.extensions.filter((x) => !keep.includes(x)).join(", .")}`, source: categoryName(o.name) }));
      o.extensions = keep;
    }
  }
  renderCats();
  if (moved.length) toast(t("categories.moved", { types: moved.join(t("categories.separator")), name: categoryName(c.name) }), "ok");
});
$("set-cats").addEventListener("click", async (e) => {
  const b = target(e).closest<HTMLElement>("[data-pick]");
  if (!b) return;
  const c = setCats[Number(b.dataset.pick)];
  const d = await call("pick_folder", { start: isAbsolute(c.folder) ? c.folder : setDir || null });
  if (d) { c.folder = d; renderCats(); }
});
// ---------- Connect your phone ----------
// A QR code for the web remote, on this PC's network address, with the
// secret in the link so the phone is signed in at once.
let phoneDialog: PhoneLink | null = null;
let phoneRequest = 0;
let aiRequest = 0;
// Invalidates read-back from a completed child flow when Settings closes.
// A completed child never reassigns a newer session's canonical settings.
let settingsRequest = 0;
function renderPhoneDialog() {
  const p = phoneDialog;
  if (!p) return;
  const body = $("phone-body");
  if (p.state === "ready" && p.qr) {
    body.innerHTML = `<div class="phone-qr">${p.qr}</div>
        <ol><li>${t("phone.stepWifi")}</li><li>${t("phone.stepScan")}</li><li>${t("phone.stepHome")}</li></ol>
        <div class="phone-url">${esc(p.url || "")}</div>
        <p class="phone-warn">${t("phone.secretWarning")}</p>`;
  } else if (p.state === "restart") {
    body.innerHTML = `<p>${t("phone.restart")}</p><button type="button" class="btn primary" id="phone-restart">${t("phone.restartButton")}</button>`;
    $("phone-restart").onclick = () => invoke("restart_app");
  } else if (p.state === "offline") {
    body.innerHTML = `<p>${t("phone.offline")}</p>`;
  } else {
    body.innerHTML = `<p>${t("phone.intro")}</p>
      <p class="phone-warn">${t("phone.apiWarning")}</p>
      <button type="button" class="btn primary" id="phone-on">${t("phone.turnOn")}</button>`;
    $("phone-on").onclick = async () => {
      const session = settingsRequest;
      const request = ++phoneRequest;
      const link: PhoneLink = await invoke("connect_phone");
      // The enable action already changed the backend. A closed child only
      // suppresses child rendering; the still-open parent must not undo it.
      if (session !== settingsRequest || !$("dlg-settings").open) return;
      if (request === phoneRequest) phoneDialog = link;
      const s = (await invoke("get_state")).settings;
      // A completed pairing syncs only the same Settings session. Closing
      // the child keeps the parent draft in step; closing Settings retires
      // the read-back so it cannot undo a later language/save.
      if (session !== settingsRequest || !$("dlg-settings").open) return;
      state.settings = s;
      renderSpeedSettings();
      if (request === phoneRequest) renderPhoneDialog();
    };
  }
}
async function showPhone() {
  const request = ++phoneRequest;
  const link: PhoneLink = await invoke("phone_link");
  if (request !== phoneRequest || !$("dlg-settings").open) return;
  phoneDialog = link;
  renderPhoneDialog();
  const dlg = $("dlg-phone");
  if (!dlg.open) dlg.showModal();
}
$("set-phone").onclick = () => showPhone();
$("dlg-phone").addEventListener("close", () => { phoneRequest += 1; });

// ---------- Connect an AI assistant (MCP) ----------
// Assistants start SwiftDL's own program with --mcp; it talks to this app
// through the local API. Shows the line to paste for Claude Code, and the
// config for Claude Desktop and other MCP apps.
let aiDialog: AiSetup | null = null;
function renderAiDialog() {
  const a = aiDialog;
  if (!a) return;
  const body = $("ai-body");
  if (a.state === "off") {
    body.innerHTML = `<p>${t("ai.intro")}</p>
      <p class="phone-warn">${t("ai.apiWarning")}</p>
      <button type="button" class="btn primary" id="ai-on">${t("ai.turnOn")}</button>`;
    $("ai-on").onclick = () => showAi(true);
  } else if (a.state === "restart") {
    body.innerHTML = `<p>${t("ai.restart")}</p><button type="button" class="btn primary" id="ai-restart">${t("phone.restartButton")}</button>`;
    $("ai-restart").onclick = () => invoke("restart_app");
  } else {
    const exe = a.exe;
    const cli = `claude mcp add swiftdl -- "${exe}" --mcp`;
    const json = JSON.stringify({ mcpServers: { swiftdl: { command: exe, args: ["--mcp"] } } }, null, 2);
    body.innerHTML = `<h4>${t("ai.claudeCode")}</h4><div class="code"><pre>${esc(cli)}</pre><button type="button" class="btn sm" data-copy="cli">${t("ai.copy")}</button></div>
      <h4>${t("ai.claudeDesktopAndOther")}</h4><div class="code"><pre>${esc(json)}</pre><button type="button" class="btn sm" data-copy="json">${t("ai.copy")}</button></div>
      <p class="try">${t("ai.desktopHint")}</p>${a.lan ? `<p class="phone-warn">${t("ai.phoneSharing")}</p>` : ""}`;
    body.querySelectorAll<HTMLElement>("[data-copy]").forEach((b) => (b.onclick = async () => {
      try { await navigator.clipboard.writeText(b.dataset.copy === "cli" ? cli : json); b.textContent = t("ai.copied"); } catch { toast(t("ai.copyFailed")); }
    }));
  }
}
async function showAi(enable = false) {
  const session = settingsRequest;
  const request = ++aiRequest;
  const setup: AiSetup = await invoke("ai_setup", { enable });
  if (session !== settingsRequest || !$("dlg-settings").open) return;
  if (request === aiRequest) aiDialog = setup;
  if (enable) {
    const s = (await invoke("get_state")).settings;
    // Only a real enable action changes the parent draft. Reading the guide
    // must not erase a port/secret the user is still editing.
    if (session !== settingsRequest || !$("dlg-settings").open) return;
    state.settings = s;
    renderSpeedSettings();
  }
  if (request !== aiRequest) return;
  renderAiDialog();
  const dlg = $("dlg-ai");
  if (!dlg.open) dlg.showModal();
}
$("set-ai").onclick = () => showAi();
$("dlg-ai").addEventListener("close", () => { aiRequest += 1; });
$("dlg-settings").addEventListener("close", () => { settingsRequest += 1; phoneRequest += 1; aiRequest += 1; });
$("set-browse").onclick = async () => { const d = await call("pick_folder", { start: setDir || null }); if (d) { setDir = d; $("set-dir").textContent = d; } };
$("set-cancel").onclick = $("set-x").onclick = () => { restoreTheme(); $("dlg-settings").close(); };
async function saveSettings(s: Settings) {
  await call("set_settings", { settings: s });
  // The backend tidies some values (categories), so keep its copy.
  try { state.settings = (await invoke("get_state")).settings; } catch { state.settings = s; }
  render();
}
$("form-settings").addEventListener("submit", async (e) => {
  e.preventDefault();
  const clamp = (v: string, lo: number, hi: number, d: number) => Math.min(hi, Math.max(lo, Number.parseInt(v, 10) || d));
  await saveSettings({
    downloadDir: setDir || settings().downloadDir,
    sortIntoCategories: $("set-sort").checked,
    categories: setCats,
    connections: clamp($("set-conns").value, 1, 32, 8),
    maxConcurrent: clamp($("set-concurrent").value, 1, 10, 3),
    speedLimitKib: setLimitKib,
    askBeforeDownload: $("set-ask").checked,
    notifyOnComplete: $("set-notify").checked,
    watchClipboard: $("set-clip").checked,
    runAtStartup: $("set-startup").checked,
    extractArchives: $("set-extract").checked,
    proxy: $("set-proxy").value.trim(),
    bindAddress: $("set-bind").value.trim(),
    debridProvider: setDebridProvider,
    debridToken: $("set-debrid").value.trim(),
    uiScale: setScale,
    videoDefault: setVideoDef,
    videoSubtitles: $("set-subs").value.trim(),
    videoSponsorblock: setSponsor,
    videoEmbedInfo: $("set-vinfo").checked,
    apiEnabled: $("set-api").checked && !!$("set-api-secret").value.trim(),
    apiPort: clamp($("set-api-port").value, 1024, 65535, 6800),
    apiSecret: $("set-api-secret").value.trim(),
    apiLan: $("set-api-lan").checked && $("set-api-secret").value.trim().length >= 12,
    offerExtension: $("set-offer").checked,
    showProgressWindow: $("set-progress-win").checked,
    closeToTray: $("set-tray").checked,
    onboardingDismissed: settings().onboardingDismissed,
    theme: setThemeChoice,
    language: setLanguage,
    seedUntil: setSeed,
    whenDone: setWhenDone,
    startAt: setStartAt,
    autoCheckUpdates: $("set-auto-check-updates").checked,
    updateIntervalHours: setUpdateInterval,
    skippedUpdateVersion: settings().skippedUpdateVersion || "",
  });
  $("dlg-settings").close();
  toast(t("settings.saved"), "ok");
});

// ---------- power countdown ----------
const powerState = createPowerState();
function renderPowerDialog() {
  const active = powerState.active;
  if (!active) return;
  const base = active.action === "sleep" ? "power.sleepCountdown" : "power.shutdownCountdown";
  $("power-title").textContent = t(pluralKey(base, active.left), { count: active.left });
}
function applyPowerUpdate(update: PowerUpdate) {
  const dlg = $("dlg-power");
  if (update.render) renderPowerDialog();
  if (update.cancelDisabled !== null) {
    const button = dlg.querySelector<HTMLButtonElement>('button[value="cancel"]');
    if (button) button.disabled = update.cancelDisabled;
  }
  if (update.close && dlg.open) dlg.close("over");
  if (update.open && !dlg.open) {
    dlg.returnValue = "";
    dlg.showModal();
  }
  if (update.toast === "cancelled") toast(t("power.cancelled"), "ok");
  if (update.toast === "failed") toast(t("power.cancelFailed"), "err");
}
function showPower(ev: PowerEvent) {
  applyPowerUpdate(applyPowerEvent(powerState, ev));
}
function requestCancelPower() {
  return requestPowerCancel(
    powerState,
    (id) => invoke("cancel_power", { id }),
    applyPowerUpdate,
  );
}
$("dlg-power").querySelector("form")?.addEventListener("submit", (e) => {
  e.preventDefault();
  void requestCancelPower();
});
$("dlg-power").addEventListener("cancel", (e) => {
  e.preventDefault();
  void requestCancelPower();
});

// ---------- data ----------
function ingest(items: Item[]) {
  state.items = items;
  let total = 0;
  for (const it of items) {
    if (it.status !== "downloading") continue;
    const h = state.speedHist.get(it.id) || [];
    h.push(it.speed || 0);
    if (h.length > HISTORY) h.shift();
    state.speedHist.set(it.id, h);
    total += it.speed || 0;
  }
  state.totalHist.push(total);
  if (state.totalHist.length > HISTORY) state.totalHist.shift();
  render();
}
// Updates: the backend checks from the tray; the banner and Settings share one
// update state and one install flow.
let update: UpdateInfo | null = null;
let updateSeq = 0;
let pendingUpdate: UpdateSnapshot | null = null;
const SKIP_KEY = "swiftdl.skipUpdate";
// The install's phase lives here, not in renderUpdate's arguments, so a
// periodic re-check or a re-render can never wipe an in-progress banner.
let phase: UpdatePhase = { kind: "idle" };
let updateCheck: UpdateCheck = { kind: "idle" };
let updateAttempt = 0;
let checking = false;
let checkOp = 0;
let skipping = false;
let skipOp = 0;
const skippedVersion = () => state.settings?.skippedUpdateVersion || "";
const notSkipped = () => update?.version !== skippedVersion();
function adoptUpdateSnapshot(snapshot: UpdateSnapshot): { accepted: boolean; duplicate: boolean } {
  const result = acceptUpdateSnapshot(updateSeq, update, snapshot);
  if (!result.accepted) return { accepted: false, duplicate: false };
  updateSeq = result.seq;
  update = result.update;
  return { accepted: true, duplicate: result.duplicate };
}
function drainPendingUpdateState() {
  if (!pendingUpdate) return;
  const result = drainPendingUpdate(updateSeq, update, pendingUpdate);
  pendingUpdate = null;
  if (!result.accepted) return;
  updateSeq = result.seq;
  update = result.update;
  phase = phaseAfterPendingUpdate(phase, result);
  if (update && updateCheck.kind !== "checking") updateCheck = { kind: "idle" };
}
async function persistSkippedVersion(version: string) {
  await invoke("set_skipped_update_version", { version });
  if (state.settings) state.settings.skippedUpdateVersion = version;
  try { localStorage.removeItem(SKIP_KEY); } catch {}
}
async function migrateSkippedUpdate() {
  let legacy = "";
  try { legacy = localStorage.getItem(SKIP_KEY) || ""; } catch { return; }
  if (!legacy) return;
  try {
    await invoke("set_skipped_update_version", { version: legacy, onlyIfEmpty: true });
    try { localStorage.removeItem(SKIP_KEY); } catch {}
    try {
      const latest = await invoke("get_state");
      state.settings = latest.settings;
      renderUpdate();
      syncSettingsUpdate();
    } catch { /* A later settings event or the next start refreshes the skipped version. */ }
  } catch { /* Keep the old key so the next start can retry. */ }
}
function renderUpdate() {
  const card = $("update");
  card.hidden = !update || !notSkipped();
  if (card.hidden || !update) return;
  if (phase.kind !== "idle" && phase.kind !== "error") {
    const label = phase.kind === "downloading" ? t("update.downloading")
      : phase.kind === "verifying" ? t("update.verifying")
      : t("update.starting");
    // The live region only ever carries the phase; the ticking percent goes
    // to its own plain span, so screen readers hear the phase, not the noise.
    card.innerHTML = `<span class="ob-icon">${icon("download")}</span>
      <span class="ob-text"><b>${esc(t("update.available", { version: update.version }))}</b><span class="up-status" aria-live="polite">${esc(label)}</span><span class="up-percent"></span></span>
      <span class="up-progress" role="progressbar" aria-label="${esc(t("update.progress"))}" aria-valuemin="0" aria-valuemax="100" aria-valuenow="0" hidden></span>`;
    if (phase.kind === "downloading") {
      renderProgress({ downloaded: phase.downloaded, total: phase.total });
    }
    return;
  }
  if (phase.kind === "error") {
    const message = localizedUpdateError(currentLanguage, phase.message);
    card.innerHTML = `<span class="ob-icon">${icon("download")}</span>
      <span class="ob-text"><b>${esc(t("update.failedTitle"))}</b><span class="up-status" aria-live="polite" title="${esc(message)}">${esc(message)}</span></span>
      <span class="ob-actions"><button class="link-btn" data-notes${skipping ? " disabled" : ""}>${t("update.notes")}</button><button class="link-btn" data-install${skipping ? " disabled" : ""}>${t("update.retry")}</button><button class="sq-btn" data-skip${skipping ? " disabled" : ""} title="${esc(t("update.skip"))}">${icon("x")}</button></span>
      <span class="up-progress" hidden></span>`;
    return;
  }
  const install = t(update.canInstall ? "update.install" : "update.get");
  card.innerHTML = `<span class="ob-icon">${icon("download")}</span>
    <span class="ob-text"><b>${esc(t("update.available", { version: update.version }))}</b><span class="up-status">${esc(t("update.current", { version: state.version }))}</span></span>
    <span class="ob-actions"><button class="link-btn" data-notes${skipping ? " disabled" : ""}>${t("update.notes")}</button><button class="link-btn" data-install${skipping ? " disabled" : ""}>${install}</button><button class="sq-btn" data-skip${skipping ? " disabled" : ""} title="${esc(t("update.skip"))}">${icon("x")}</button></span>
    <span class="up-progress" role="progressbar" aria-label="${esc(t("update.progress"))}" aria-valuemin="0" aria-valuemax="100" aria-valuenow="0" hidden></span>`;
}
function fmtMb(bytes: number) {
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}
function setUpdatePercent(downloaded: number, total: number | null) {
  const bannerPercent = $("update").querySelector(".up-percent");
  const settingsPercent = $("set-update-percent");
  if (total != null && total > 0) {
    const percent = Math.round(Math.min(100, Math.max(0, (downloaded / total) * 100)));
    const of = t("update.downloadedOf", { downloaded: fmtMb(downloaded), total: fmtMb(total) });
    if (bannerPercent) bannerPercent.textContent = ` ${percent}%, ${of}`;
    settingsPercent.textContent = `${percent}% · ${of}`;
  } else {
    if (bannerPercent) bannerPercent.textContent = ` ${fmtMb(downloaded)}`;
    settingsPercent.textContent = fmtMb(downloaded);
  }
}
/** The bar inside the update banner; only its value and the percent change here. */
function renderProgress(p: { downloaded: number; total: number | null }) {
  if (phase.kind !== "downloading") return;
  phase.downloaded = p.downloaded;
  if (p.total != null) phase.total = p.total;
  const card = $("update"), bar = card.querySelector(".up-progress") as HTMLElement | null;
  const total = phase.total;
  setUpdatePercent(p.downloaded, total);
  const statusEl = $("set-update-status");
  if (statusEl.dataset.phase !== "downloading") {
    statusEl.dataset.phase = "downloading";
    const label = t("update.downloading");
    if (statusEl.textContent !== label) statusEl.textContent = label;
  }
  if (!bar) return;
  bar.hidden = total == null || total === 0;
  if (total != null && total > 0) {
    const percent = Math.min(100, Math.max(0, (p.downloaded / total) * 100));
    bar.style.width = `${percent}%`;
    bar.setAttribute("aria-valuenow", String(Math.round(percent)));
    bar.setAttribute("aria-valuetext", t("update.downloadedOf", { downloaded: fmtMb(p.downloaded), total: fmtMb(total) }));
  }
}
const phaseLabel = (kind: "downloading" | "verifying" | "starting") =>
  t(kind === "downloading" ? "update.downloading" : kind === "verifying" ? "update.verifying" : "update.starting");
function updateStatusText(status: SettingsUpdateStatus): string {
  switch (status.kind) {
    case "current": return status.version ? t("update.current", { version: status.version }) : "";
    case "checking": return t("update.checking");
    case "upToDate": return t("update.upToDate");
    case "skipped": return t("update.skippedStatus", { version: status.version });
    case "available": return t("update.available", { version: status.version });
    case "checkFailed": return t("update.checkFailed", { error: status.error });
    case "phase": return phaseLabel(status.phase);
    case "error": return t("update.failed", { error: localizedUpdateError(currentLanguage, status.error) });
  }
}
function actionText(action: SettingsUpdateAction): string {
  return action === "install" ? t("update.install")
    : action === "get" ? t("update.get")
    : action === "retry" ? t("update.retry")
    : t("update.check");
}
function setSettingsUpdateStatus(text: string, phaseKey?: string) {
  const el = $("set-update-status");
  if (phaseKey !== undefined && el.dataset.phase === phaseKey && el.textContent === text) return;
  if (phaseKey !== undefined) el.dataset.phase = phaseKey; else delete el.dataset.phase;
  if (el.textContent !== text) el.textContent = text;
}
function syncSettingsUpdate() {
  const view = deriveSettingsUpdate({
    update,
    skippedVersion: skippedVersion(),
    phase,
    check: updateCheck,
    currentVersion: state.version,
    skipping,
  });
  setSettingsUpdateStatus(updateStatusText(view.status), view.status.kind === "phase" ? view.status.phase : undefined);
  if (!installBusy(phase)) $("set-update-percent").textContent = "";
  else if (phase.kind === "downloading") setUpdatePercent(phase.downloaded, phase.total);
  const btn = $("set-check-update");
  const label = view.status.kind === "checking" ? t("update.checking") : actionText(view.action);
  if (btn.textContent !== label) btn.textContent = label;
  btn.disabled = view.disabled;
}
function showSettingsUpdate(): boolean {
  return deriveSettingsUpdate({
    update,
    skippedVersion: skippedVersion(),
    phase,
    check: updateCheck,
    currentVersion: state.version,
    skipping,
  }).showUpdate;
}
async function startInstallUpdate() {
  if (!update || installBusy(phase) || skipping) return;
  const current = update;
  const attempt = ++updateAttempt;
  const attemptedVersion = current.version;
  // Without an in-place install the backend only opens the release page;
  // open it here so the banner never claims to be downloading.
  if (!current.canInstall) {
    const page = current.page;
    await openUpdatePage(
      () => invoke("open_url", { url: page }),
      () => attempt === updateAttempt && update?.version === attemptedVersion,
      () => {
        if (phase.kind === "error") phase = { kind: "idle" };
        renderUpdate();
        syncSettingsUpdate();
      },
      (message) => {
        phase = { kind: "error", message };
        renderUpdate();
        syncSettingsUpdate();
        void checkUpdate("recovery");
      },
    );
    syncSettingsUpdate();
    return;
  }
  phase = { kind: "downloading", downloaded: 0, total: current.size || null };
  renderUpdate();
  syncSettingsUpdate();
  setUpdatePercent(0, phase.total);
  try {
    await invoke("install_update", { version: current.version, attempt });
    if (attempt !== updateAttempt) return;
    phase = { kind: "idle" };
    drainPendingUpdateState();
    renderUpdate();
    syncSettingsUpdate();
  } catch (err) {
    if (attempt !== updateAttempt) return;
    phase = { kind: "error", message: String(err) };
    drainPendingUpdateState();
    renderUpdate();
    syncSettingsUpdate();
    // The release may have moved since the banner was shown; the error text
    // stays up, but Retry and the banner must reflect the new release.
    void checkUpdate("recovery");
  }
}
async function checkUpdate(source: "manual" | "recovery" = "manual") {
  if (skipping) return;
  const manual = source === "manual";
  if (manual && checking) return;
  if (!manual && installBusy(phase)) return;
  const op = ++checkOp;
  if (manual) {
    checking = true;
    updateCheck = { kind: "checking" };
    syncSettingsUpdate();
  }
  try {
    if (manual && skippedVersion()) {
      try { await persistSkippedVersion(""); }
      catch (err) {
        if (op !== checkOp) return;
        if (!skipping && !installBusy(phase)) {
          updateCheck = { kind: "error", error: String(err) };
          renderUpdate();
          syncSettingsUpdate();
        }
        return;
      }
      if (op !== checkOp) return;
    }
    let snapshot: UpdateSnapshot;
    try { snapshot = await invoke("check_update"); }
    catch (err) {
      if (op !== checkOp) return;
      if (manual) {
        if (installBusy(phase) || skipping) {
          updateCheck = { kind: "idle" };
          if (!skipping) syncSettingsUpdate();
        } else {
          updateCheck = { kind: "error", error: String(err) };
          renderUpdate();
          syncSettingsUpdate();
        }
        return;
      }
      if (installBusy(phase) || skipping) return;
      try {
        const cached = await invoke("get_update");
        if (op !== checkOp || installBusy(phase) || skipping) return;
        const priorVersion = update?.version;
        const adopted = adoptUpdateSnapshot(cached);
        if (adopted.accepted) {
          if (!adopted.duplicate && phase.kind === "error" && update?.version !== priorVersion) phase = { kind: "idle" };
          renderUpdate();
          syncSettingsUpdate();
        }
      } catch { /* Keep the error state for the next retry. */ }
      return;
    }
    if (op !== checkOp) return;
    // The install or a skip may have started while this check was in flight;
    // its result is stale then, and must not touch the busy state.
    if (installBusy(phase)) {
      if (manual) {
        updateCheck = { kind: "idle" };
        if (!skipping) syncSettingsUpdate();
      }
      return;
    }
    if (skipping) {
      if (manual) updateCheck = { kind: "idle" };
      return;
    }
    const previousVersion = update?.version;
    const adopted = adoptUpdateSnapshot(snapshot);
    if (!adopted.accepted) {
      // A newer update event already landed while this check was in flight.
      if (manual) { updateCheck = { kind: "idle" }; syncSettingsUpdate(); }
      return;
    }
    if (!adopted.duplicate && phase.kind === "error" && update?.version !== previousVersion) phase = { kind: "idle" };
    if (manual) updateCheck = update ? { kind: "idle" } : { kind: "upToDate" };
    renderUpdate();
    syncSettingsUpdate();
  } finally {
    if (op === checkOp) {
      checking = false;
      if (updateCheck.kind === "checking") {
        updateCheck = { kind: "idle" };
        syncSettingsUpdate();
      }
    }
  }
}
$("update").addEventListener("click", async (e) => {
  const b = (e.target as HTMLElement).closest("button");
  if (!b || !update || skipping) return;
  if (b.hasAttribute("data-notes")) invoke("open_url", { url: update.page });
  else if (b.hasAttribute("data-skip")) {
    if (installBusy(phase) || skipping) return;
    const version = update.version;
    // Invalidate any in-flight release-page callbacks before skipping.
    updateAttempt += 1;
    skipping = true;
    renderUpdate();
    syncSettingsUpdate();
    const op = ++skipOp;
    try {
      await persistSkippedVersion(version);
      if (!installBusy(phase) && op === skipOp) {
        phase = { kind: "idle" };
        updateCheck = { kind: "idle" };
      }
    } catch (err) {
      if (op === skipOp) toast(esc(String(err)), "err");
    } finally {
      skipping = false;
      renderUpdate();
      syncSettingsUpdate();
    }
  } else if (b.hasAttribute("data-install")) {
    void startInstallUpdate();
  }
});
$("set-check-update").addEventListener("click", () => {
  if (showSettingsUpdate()) void startInstallUpdate();
  else void checkUpdate("manual");
});
// Progress for an in-place update, streamed by the installer download. Tauri
// does not promise the event lands before the invoke reply, so a late event
// must never light the banner up on its own: only an install in flight listens.
listen("update-progress", (e) => {
  const { attempt, phase: kind, downloaded, total } = e.payload;
  if (attempt !== updateAttempt) return;
  if (phase.kind !== "downloading" && phase.kind !== "verifying") return;
  if (kind === "downloading") {
    renderProgress({ downloaded, total });
  } else if (kind === "verifying" || kind === "starting") {
    if (phase.kind !== kind) {
      phase = { kind };
      renderUpdate();
      syncSettingsUpdate();
    }
  }
}).catch(() => {});
async function boot() {
  hydrate();
  const s = await invoke("get_state");
  state.settings = s.settings;
  applyLanguage(s.settings.language);
  window.setTheme(s.settings.theme);
  applyScale(s.settings.uiScale);
  state.pending = s.pending;
  state.version = s.version;
  $("version").textContent = t("about.version", { version: s.version });
  syncSettingsUpdate();
  ingest(s.items);
  nextPending();
  loadIntegration();
  // Every 2 s until a browser connects, so adding the extension shows up at
  // once; after that a slow check is enough. Also on coming back to the window.
  let tick = 0;
  setInterval(() => { if (!state.integration?.lastSeen || ++tick % 8 === 0) loadIntegration(); }, 2000);
  window.addEventListener("focus", () => loadIntegration());
  await migrateSkippedUpdate();
  await listen("update", (e) => {
    if (installBusy(phase)) {
      pendingUpdate = stashUpdateSnapshot(pendingUpdate, e.payload);
      return;
    }
    const previousVersion = update?.version;
    const adopted = adoptUpdateSnapshot(e.payload);
    if (!adopted.accepted) return;
    if (!adopted.duplicate && phase.kind === "error" && update?.version !== previousVersion) phase = { kind: "idle" };
    if (!adopted.duplicate && update && updateCheck.kind !== "checking") updateCheck = { kind: "idle" };
    renderUpdate();
    syncSettingsUpdate();
  });
  try {
    const adopted = adoptUpdateSnapshot(await invoke("get_update"));
    if (adopted.accepted) {
      renderUpdate();
      syncSettingsUpdate();
    }
  } catch { /* The tray still pushes updates when it finds one. */ }
  await listen("downloads", (e) => ingest(e.payload));
  // A one-time setting finished (when-done fired, or the queue's start time came).
  await listen("settings", (e) => {
    const previous = state.settings;
    const open = $("dlg-settings").open;
    const language = draftLanguage(e.payload, setLanguage, open);
    if (previous) {
      setWhenDone = unchangedDraft(previous.whenDone, setWhenDone, e.payload.whenDone, open);
      setStartAt = unchangedDraft(previous.startAt, setStartAt, e.payload.startAt, open);
      const drafts = updateSettingsDraft(
        { autoCheckUpdates: previous.autoCheckUpdates !== false, updateIntervalHours: previous.updateIntervalHours },
        { autoCheckUpdates: setAutoCheckUpdates, updateIntervalHours: setUpdateInterval },
        { autoCheckUpdates: e.payload.autoCheckUpdates !== false, updateIntervalHours: e.payload.updateIntervalHours },
        open,
      );
      setAutoCheckUpdates = drafts.autoCheckUpdates;
      setUpdateInterval = drafts.updateIntervalHours;
      $("set-auto-check-updates").checked = setAutoCheckUpdates;
      renderUpdateInterval();
      if (open) { renderWhenDoneChoice(); renderStartAt(); }
    }
    state.settings = e.payload;
    renderWhenDoneBanner();
    // Never rebuild an open form here: queue events must not discard any draft.
    applyLanguage(language);
    setLanguage = language;
    renderLanguage();
    renderUpdate();
    syncSettingsUpdate();
  });
  await listen("incoming", () => invoke("get_state").then((s) => { state.pending.push(...s.pending); nextPending(); }));
  await listen("power", (e) => showPower(e.payload));
  setInterval(() => {
    if (!state.items.some((i) => i.status === "downloading")) {
      state.totalHist.push(0);
      if (state.totalHist.length > HISTORY) state.totalHist.shift();
      areaChart($("net-graph"), state.totalHist);
    }
  }, 500);
  addEventListener("resize", () => render());
}
boot();
