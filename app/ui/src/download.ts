// The per-download window, like IDM's:
//   download.html?confirm=<token>  "New download": a file caught from the
//                                  browser, waiting for Start / Later / Cancel
//   download.html?id=<id>          live progress, then "Download complete"

import "./focus";
import "./styles.css";
import "./download.css";
import { invoke, listen, currentWindow, $ } from "./api";
import type { Item, Incoming, Header, MediaInfo, TorrentInfo, AddRequest, ProbeInfo, Settings, Quality } from "./api";
import { icon, CATS, catOf, catDir, bytes, speed, dur, esc, host, catInfo, segBar } from "./util";
import { normalizeLanguage, translate, messages, type MessageKey } from "./i18n";
import { safeName, safeFileName } from "./links";
import { MAX_FIT_RETRIES, beginFitAttempt, computeDownloadWindowBounds, createRoomRefitBudget, enterRoomRefitRound, failFitAttempt, fitCacheMatches, fitResponseIsCurrent, planRoomRefit, resetRoomRefitBudget, screenHeightChanged, shouldRefreshRoomAfterMove, succeedFitAttempt, type FitCacheKey, type FitRetryState } from "./update-state";

let language = normalizeLanguage(null);
const t = (key: MessageKey, values: Record<string, string | number> = {}) => translate(language, key, values);
const categoryName = (name: string) => `category.${name}` in messages.en ? t(`category.${name}` as MessageKey) : name;

const glyph = (cat: string, _name = "") => `<span class="glyph">${icon(catInfo(cat).icon)}</span>`;
// Download windows show the full date for anything older than an hour.
const whenFull = (ms: number | null) => {
  if (!ms) return "";
  const minutes = Math.round((Date.now() - ms) / 60000);
  if (minutes < 1) return t("time.justNow");
  return Date.now() - ms < 3600_000 ? t("time.minutesAgo", { count: minutes }) : new Date(ms).toLocaleString(language, { dateStyle: "medium", timeStyle: "short" });
};

const view = $("view");
type DownloadWindow = "confirm" | "media" | "torrent" | "progress";
let activeWindow: DownloadWindow = "confirm";
let confirmation: ProbeInfo | MediaInfo | TorrentInfo | null = null;
let confirmationError = "";
let torrentSelected: number[] = [];

// The window grows and shrinks to fit what it shows. The backend fits the
// native window and reports the screen room left in page pixels, so display
// scaling (Windows text size above 100%) cannot clip the bottom (#95).
let room = Infinity;
let lastScreenHeight: number | null = null;
let roomBudget = createRoomRefitBudget();
let lastFit: FitCacheKey | null = null;
let fitSeq = 0;
let retryTimer: ReturnType<typeof setTimeout> | null = null;
let fitRetry: FitRetryState = { failedKey: null, retries: 0, pending: false };
const resetRoomState = () => {
  room = Infinity;
  lastFit = null;
  roomBudget = resetRoomRefitBudget();
  fitRetry = { failedKey: null, retries: 0, pending: false };
  if (retryTimer !== null) { clearTimeout(retryTimer); retryTimer = null; }
};
const currentScreenHeight = () => (typeof screen?.availHeight === "number" && screen.availHeight > 0 ? screen.availHeight : 812);
const fit = (force = false, retrying = false, fromObserver = false) => {
  if (!currentWindow()) return;
  const bar = document.querySelector<HTMLElement>(".w-bar");
  const ratio = window.devicePixelRatio || 1;
  const screenHeight = currentScreenHeight();
  // Moving between monitors can keep window focus; drop the old monitor's room.
  if (screenHeightChanged(lastScreenHeight, screenHeight)) resetRoomState();
  lastScreenHeight = screenHeight;
  const barHeight = bar?.offsetHeight || 36;
  const bounds = computeDownloadWindowBounds(screenHeight, room, barHeight);
  view.style.maxHeight = `${bounds.maxView}px`;
  const measured = Math.ceil(view.scrollHeight + (bar?.offsetHeight || 0) + 32);
  roomBudget = enterRoomRefitRound(roomBudget, measured, { retrying, fromObserver });
  const height = Math.min(bounds.maxWindow, Math.max(Math.min(240, bounds.maxWindow), measured));
  const key: FitCacheKey = { height, ratio };
  const attempt = beginFitAttempt(fitRetry, key, retrying);
  fitRetry = attempt.state;
  if (attempt.skip) return;
  if (!fitRetry.pending && retryTimer !== null) { clearTimeout(retryTimer); retryTimer = null; }
  if (!force && fitCacheMatches(lastFit, key)) return;
  lastFit = key;
  const seq = ++fitSeq;
  invoke("fit_window", { height, ratio }).then((nextRoom) => {
    if (!fitResponseIsCurrent(seq, fitSeq)) return;
    fitRetry = succeedFitAttempt();
    if (retryTimer !== null) { clearTimeout(retryTimer); retryTimer = null; }
    if (typeof nextRoom === "number" && Number.isFinite(nextRoom) && nextRoom > 0) {
      room = nextRoom;
      const nextBounds = computeDownloadWindowBounds(screenHeight, room, barHeight);
      // One persistent compensation budget per external round: retries and
      // ResizeObserver echoes of our own maxHeight write never refill it.
      const plan = planRoomRefit(roomBudget, bounds.maxWindow, nextBounds.maxWindow, height, measured, nextBounds.maxView !== bounds.maxView);
      roomBudget = plan.budget;
      if (plan.schedule) setTimeout(() => fit(true), 0);
    }
  }).catch(() => {
    if (!fitResponseIsCurrent(seq, fitSeq)) return;
    lastFit = null;
    const plan = failFitAttempt(fitRetry, key, MAX_FIT_RETRIES);
    fitRetry = plan.state;
    if (retryTimer !== null) { clearTimeout(retryTimer); retryTimer = null; }
    if (plan.schedule) {
      retryTimer = setTimeout(() => {
        retryTimer = null;
        fitRetry = { ...fitRetry, pending: false };
        fit(true, true);
      }, 400);
    }
  });
};
const resizeObserver = new ResizeObserver(() => fit(false, false, true));
resizeObserver.observe($("root"));
resizeObserver.observe(view);
// Again once the page and fonts have settled; some screens report their size late.
window.addEventListener("load", () => [100, 400, 1200].forEach((t) => setTimeout(() => fit(true), t)));
// A minimized window may ignore fit_window, so a card that changes size while
// minimized keeps its old window until focus returns. Drop the sent-height
// cache and retry state (and any queued retry timer) to force a fresh fit.
window.addEventListener("focus", () => {
  resetRoomState();
  fit(true);
});
// A focused window can be dragged across monitors without firing focus again;
// debounce native move events and re-query room when the screen changed or the
// card was constrained by a finite room.
let moveTimer: ReturnType<typeof setTimeout> | null = null;
const mainWin = currentWindow();
if (mainWin?.onMoved) {
  void mainWin.onMoved(() => {
    if (moveTimer !== null) clearTimeout(moveTimer);
    moveTimer = setTimeout(() => {
      moveTimer = null;
      const screenHeight = currentScreenHeight();
      if (!shouldRefreshRoomAfterMove(lastScreenHeight, screenHeight, room)) return;
      lastScreenHeight = screenHeight;
      resetRoomState();
      fit(true);
    }, 150);
  }).catch(() => {});
}
const setTitle = (t: string) => { $("w-title").textContent = t; document.title = t; currentWindow()?.setTitle(t); };

$("w-min").onclick = () => currentWindow()?.minimize();
$("w-close").onclick = () => (currentWindow() ? currentWindow()!.close() : window.close());
document.addEventListener("keydown", (e) => { if (e.key === "Escape") $("w-close").click(); });
document.addEventListener("contextmenu", (e) => { if (!(e.target as HTMLElement & HTMLInputElement).closest<HTMLElement>("input")) e.preventDefault(); });

const params = new URLSearchParams(location.search);

function setLanguage(next?: string | null) {
  language = normalizeLanguage(next);
  document.documentElement.lang = language;
  document.querySelectorAll<HTMLElement>("[data-i18n-title]").forEach((el) => {
    el.title = t(el.dataset.i18nTitle as MessageKey);
    el.setAttribute("aria-label", el.title);
  });
  // Keep user-entered values and torrent selections: translate the existing
  // confirmation controls instead of rebuilding its form on a language event.
  const text = (id: string, key: MessageKey) => { const el = document.getElementById(id); if (el) el.textContent = t(key); };
  text("c-later", "action.later"); text("c-cancel", "action.cancel"); text("c-start", "action.start"); text("c-browse", "action.change");
  document.querySelectorAll<HTMLElement>("[data-i18n]").forEach((el) => { el.textContent = t(el.dataset.i18n as MessageKey); });
  document.querySelectorAll<HTMLInputElement>("[data-i18n-placeholder]").forEach((el) => { el.placeholder = t(el.dataset.i18nPlaceholder as MessageKey); });
  view.querySelectorAll<HTMLElement>("[data-i18n]").forEach((el) => { el.textContent = t(el.dataset.i18n as MessageKey); });
  const mirrors = document.getElementById("c-mirrors") as HTMLInputElement | null;
  if (mirrors) { mirrors.title = t("download.mirrorsTitle"); mirrors.placeholder = t("download.mirrorsPlaceholder"); }
  const sum = document.getElementById("c-sum") as HTMLInputElement | null;
  if (sum) sum.placeholder = t("download.sumPlaceholder");
  document.querySelectorAll<HTMLOptionElement>("#c-cat option").forEach((option) => { option.text = categoryName(option.value); });
  document.querySelectorAll<HTMLOptionElement>("#c-qs option").forEach((option) => {
    const q = mediaQualities[Number(option.value)];
    if (q) option.text = `${qualityName(q)}${q.size ? ` · ${bytes(q.size)}` : ""}`;
  });
  document.querySelectorAll<HTMLSelectElement>("select[data-styled]").forEach((select) => {
    const button = document.getElementById(`${select.id}-btn`);
    if (button) button.innerHTML = `<span>${esc(select.selectedOptions[0]?.text || "")}</span>${icon("chevron")}`;
  });
  const sub = document.querySelector<HTMLElement>(".d-name .st[data-torrent-kind]");
  if (sub) sub.textContent = t(sub.dataset.torrentKind === "magnet" ? "download.magnet" : "download.torrent");
  const waiting = document.querySelector<HTMLElement>("#t-files .t-wait [data-torrent-wait]");
  if (waiting) waiting.textContent = t(waiting.dataset.torrentWait as MessageKey);
  const all = document.querySelector<HTMLElement>("#t-files .t-allrow span");
  if (all) all.textContent = t("download.allFiles");
  const status = document.getElementById("c-status");
  if (status) status.textContent = t("download.gettingVideo");
  refreshConfirmation();
  if (current) { layout = ""; render(); }
  else if (params.has("confirm") && $("w-title").textContent) setTitle(t("download.title"));
  fit();
}

function refreshConfirmation() {
  if (activeWindow === "confirm" && confirmationError) {
    $("c-size").innerHTML = `<span>${t("download.unknownSize")}</span><span class="err">${esc(t("download.reachFile", { error: confirmationError }))}</span>`;
  } else if (activeWindow === "confirm" && confirmation) {
    const info = confirmation as ProbeInfo;
    $("c-size").innerHTML = `<span>${info.size != null ? bytes(info.size) : t("download.unknownSize")}</span><span class="muted">${info.resumable ? t("download.resumable", { count: settingsConnections }) : t("download.noResume")}</span>`;
  }
  if (activeWindow === "torrent" && confirmation) $("t-sel").textContent = t("download.filesSelected", { selected: torrentSelected.length, total: (confirmation as TorrentInfo).files.length, size: bytes(torrentSelected.reduce((n, i) => n + (confirmation as TorrentInfo).files[i].size, 0)) });
}

let settingsConnections = 8;
let mediaQualities: Quality[] = [];
function qualityName(q: Quality) {
  return q.label === "Audio only" ? t("download.audioOnly") : q.label === "Best quality" ? t("download.bestQuality") : q.label;
}
function localizedNote(note: string) {
  // The backend has stable progress notes, while tool and network errors stay
  // verbatim. Preserve a numeric tool-download percentage across locales.
  if (note === "Getting video details") return t("download.gettingVideoDetails");
  const downloading = /^(?:Downloading|Getting) (.+?)(?: · (\d+)%)?$/.exec(note);
  if (downloading) return t(downloading[2] ? "download.downloadingTools" : "download.downloadingToolsShort", { label: downloading[1], progress: downloading[2] ? `${downloading[2]}%` : "" });
  const unpacking = /^Unpacking (.+)$/.exec(note);
  if (unpacking) return t("download.unpacking", { label: unpacking[1] });
  if (note === "Merging video and audio") return t("download.merging");
  if (note === "Finishing") return t("download.finishing");
  if (note === "Checking the file") return t("download.checkingFile");
  if (note === "Adding subtitles") return t("download.addingSubtitles");
  if (note === "Removing sponsor segments") return t("download.removingSponsors");
  if (note === "Adding title and cover") return t("download.addingMetadata");
  if (note === "Updating yt-dlp") return t("download.updatingYtdlp");
  if (note === "Clearing yt-dlp cache") return t("download.clearingYtdlpCache");
  if (note === "Retrying") return t("download.retrying");
  return note;
}


// Adds the download, or shows why it couldn't be added above the buttons
// (a failed click must never just do nothing). Returns its id, or null.

async function addDownload(req: AddRequest): Promise<number | null> {
  view.querySelector<HTMLElement>(".add-err")?.remove();
  try {
    return await invoke("add_download", { req });
  } catch (e) {
    view.querySelector<HTMLElement>(".d-foot")?.insertAdjacentHTML("beforebegin", `<p class="err add-err">${esc(t("download.addError", { error: String(e) }))}</p>`);
    fit(true);
    return null;
  }
}

// ---------- New download (caught from the browser) ----------
async function confirmView(token: number) {
  await ready;
  setTitle(t("download.title"));
  const inc = await invoke("confirm_info", { token });
  if (!inc) { view.innerHTML = `<p class="muted">${esc(t("download.unavailable"))}</p>`; fit(); return; }
  const { settings } = await invoke("get_state");
  const headers: Header[] = [];
  if (inc.cookies) headers.push(["Cookie", inc.cookies]);
  if (inc.referrer) headers.push(["Referer", inc.referrer]);
  if (inc.userAgent) headers.push(["User-Agent", inc.userAgent]);
  activeWindow = "confirm";
  confirmation = null;
  confirmationError = "";
  settingsConnections = settings.connections;
  let dir = settings.downloadDir, dirTouched = false, info: ProbeInfo | null = null;
  if (await invoke("is_media_url", { url: inc.url })) return mediaView(token, inc, settings, headers);
  if (await invoke("is_torrent_url", { url: inc.url, filename: inc.filename || null })) return torrentView(token, inc, settings, headers);

  const dirFor = (cat: string) => catDir(settings, cat);
  view.innerHTML = `
    <div class="d-head"><span id="c-tile">${glyph("Other")}</span><div class="d-name"><input id="c-name" spellcheck="false" placeholder="${esc(t("download.gettingFile"))}" data-i18n-placeholder="download.gettingFile"><div class="d-sub"><span class="st">${esc(host(inc.url))}</span></div></div></div>
    <div class="kv">
      <span class="k" data-i18n="download.address">${esc(t("download.address"))}</span><span class="v"><span title="${esc(inc.url)}">${esc(inc.url)}</span></span>
      <span class="k" data-i18n="download.size">${esc(t("download.size"))}</span><span class="v" id="c-size"><span class="spinner"></span><span class="muted" data-i18n="download.checking">${esc(t("download.checking"))}</span></span>
      <span class="k" data-i18n="download.category">${esc(t("download.category"))}</span><span class="v"><select id="c-cat">${Object.keys(CATS).map((c) => `<option value="${c}">${esc(categoryName(c))}</option>`).join("")}</select></span>
      <span class="k" data-i18n="download.saveTo">${esc(t("download.saveTo"))}</span><span class="v"><span class="path" id="c-dir" title=""></span><button class="btn sm" id="c-browse" data-i18n="action.change">${esc(t("action.change"))}</button></span>
      <span class="k" data-i18n="download.mirrors">${esc(t("download.mirrors"))}</span><span class="v"><input id="c-mirrors" spellcheck="false" title="${esc(t("download.mirrorsTitle"))}" placeholder="${esc(t("download.mirrorsPlaceholder"))}"></span>
      <span class="k">SHA-256</span><span class="v"><input id="c-sum" spellcheck="false" placeholder="${esc(t("download.sumPlaceholder"))}"></span>
    </div>
    <div class="d-foot">
      <button class="btn" id="c-later" data-i18n="action.later">${esc(t("action.later"))}</button>
      <span class="grow"></span>
      <button class="btn" id="c-cancel" data-i18n="action.cancel">${esc(t("action.cancel"))}</button>
      <button class="btn primary" id="c-start" disabled data-i18n="action.start">${esc(t("action.start"))}</button>
    </div>`;
  fit();
  const setDir = (d: string) => { dir = d; $("c-dir").textContent = d; $("c-dir").title = d; };
  setDir(dir);
  $("c-start").focus({ preventScroll: true });

  try {
    info = await invoke("probe_url", { url: inc.url, headers });
    confirmation = info;
    const suggested = /\.[a-z0-9]{2,5}$/i.test(inc.filename || "") ? inc.filename!.split(/[\\/]/).pop() : "";
    $("c-name").value = suggested || info.filename;
    $("c-cat").value = info.category;
    $("c-tile").innerHTML = glyph(info.category, $("c-name").value);
    setDir(info.dir);
    $("c-size").innerHTML = `<span>${info.size != null ? bytes(info.size) : t("download.unknownSize")}</span><span class="muted">${info.resumable ? t("download.resumable", { count: settings.connections }) : t("download.noResume")}</span>`;
    fit();
    $("c-start").disabled = false;
  } catch (e) {
    confirmationError = String(e);
    let fallback = (inc.filename || "").split(/[\\/]/).pop() || "";
    if (!fallback) {
      try { fallback = decodeURIComponent(new URL(inc.url).pathname).split("/").filter(Boolean).pop() || ""; } catch {}
    }
    fallback = safeName(fallback, "download");
    $("c-name").value = fallback;
    const category = catOf(fallback, settings.categories);
    $("c-cat").value = category;
    $("c-tile").innerHTML = glyph(category, fallback);
    setDir(dirFor(category));
    $("c-size").innerHTML = `<span>${t("download.unknownSize")}</span><span class="err">${esc(t("download.reachFile", { error: String(e) }))}</span>`;
    fit();
    $("c-start").disabled = false;
  }
  styledSelect($("c-cat") as HTMLSelectElement);
  $("c-cat").onchange = () => { $("c-tile").innerHTML = glyph($("c-cat").value, $("c-name").value); if (!dirTouched) setDir(dirFor($("c-cat").value)); };
  $("c-browse").onclick = async () => { const d = await invoke("pick_folder", { start: dir }); if (d) { setDir(d); dirTouched = true; } };
  $("c-sum").addEventListener("input", () => $("c-sum").classList.remove("bad"));
  $("c-mirrors").addEventListener("input", () => $("c-mirrors").classList.remove("bad"));
  $("c-cancel").onclick = () => { invoke("forget_confirm", { token }); $("w-close").click(); };
  const add = async (start: boolean) => {
    const filename = $("c-name").value.trim();
    if (!filename) return;
    const sum = $("c-sum").value.trim().toLowerCase();
    if (sum && !/^[a-f0-9]{64}$/.test(sum)) { $("c-sum").classList.add("bad"); $("c-sum").title = t("download.invalidChecksum"); $("c-sum").focus({ preventScroll: true }); return; }
    const mirrors = $("c-mirrors").value.split(/[\s,]+/).filter(Boolean);
    if (mirrors.some((m) => !/^https?:\/\/\S+$/i.test(m))) { $("c-mirrors").classList.add("bad"); $("c-mirrors").title = t("download.invalidMirrors"); $("c-mirrors").focus({ preventScroll: true }); return; }
    const id = await addDownload({ url: inc.url, filename, dir, headers, start, window: currentWindow()?.label, checksum: sum || null, mirrors });
    if (id == null) return;
    invoke("forget_confirm", { token });
    if (!start) { $("w-close").click(); return; }
    history.replaceState(null, "", `?id=${id}`);
    progressView(id);
  };
  $("c-later").onclick = () => add(false);
  $("c-start").onclick = () => add(true);
  document.addEventListener("keydown", (e) => { if (e.key === "Enter" && !$("c-start").disabled && !(e.target as HTMLElement & HTMLInputElement).matches("select")) { e.preventDefault(); $("c-start").click(); } });
}

// ---------- New download from a video site (YouTube and others) ----------
// These go through yt-dlp: the page is probed for its qualities, and the
// chosen one becomes the download's format.
async function mediaView(token: number, inc: Incoming, settings: Settings, headers: Header[]) {
  activeWindow = "media";
  confirmationError = "";
  settingsConnections = settings.connections;
  confirmation = null;
  mediaQualities = [];
  let dir = settings.downloadDir, dirTouched = false, info: MediaInfo | null = null;
  const dirFor = (cat: string) => catDir(settings, cat);
  view.innerHTML = `
    <div class="d-head"><span id="c-tile">${glyph("Video")}</span><div class="d-name"><input id="c-name" spellcheck="false" placeholder="${esc(t("download.gettingVideo"))}" data-i18n-placeholder="download.gettingVideo"><div class="d-sub"><span class="st">${esc(host(inc.url))}</span></div></div></div>
    <div class="kv">
      <span class="k" data-i18n="download.address">${esc(t("download.address"))}</span><span class="v"><span title="${esc(inc.url)}">${esc(inc.url)}</span></span>
      <span class="k" data-i18n="download.quality">${esc(t("download.quality"))}</span><span class="v" id="c-q"><span class="spinner"></span><span class="muted" id="c-status" data-i18n="download.gettingVideo">${esc(t("download.gettingVideo"))}</span></span>
      <span class="k" data-i18n="download.saveTo">${esc(t("download.saveTo"))}</span><span class="v"><span class="path" id="c-dir" title=""></span><button class="btn sm" id="c-browse" data-i18n="action.change">${esc(t("action.change"))}</button></span>
    </div>
    <div class="d-foot">
      <button class="btn" id="c-later" disabled data-i18n="action.later">${esc(t("action.later"))}</button>
      <span class="grow"></span>
      <button class="btn" id="c-cancel" data-i18n="action.cancel">${esc(t("action.cancel"))}</button>
      <button class="btn primary" id="c-start" disabled data-i18n="action.start">${esc(t("action.start"))}</button>
    </div>`;
  fit();
  const setDir = (d: string) => { dir = d; $("c-dir").textContent = d; $("c-dir").title = d; };
  setDir(dirFor("Video"));
  // Say what is actually happening, with the seconds so far: fetching the
  // video tools the first time, otherwise waiting on the site.
  const site = host(inc.url).replace(/^www\./, "");
  const started = Date.now();
  const status = setInterval(async () => {
    const el = document.getElementById("c-status");
    if (!el) return;
    const note = await invoke("probe_note").catch(() => null);
    const s = Math.round((Date.now() - started) / 1000);
    const message = note ? localizedNote(note) : s < 3 ? t("download.gettingVideo") : t("download.askingSite", { site, seconds: s });
    el.textContent = note && note.includes("%") ? message : t("download.videoStatus", { note: message, ellipsis: "…" });
  }, 500);
  const quality = (): Quality => info!.qualities[Number($("c-qs").value) || 0];
  const applyQuality = () => {
    const q = quality(), cat = q.ext === "mp4" || q.ext === "webm" ? "Video" : "Music";
    $("c-name").value = $("c-name").value.replace(/\.[a-z0-9]{2,4}$/i, "") + `.${q.ext}`;
    $("c-tile").innerHTML = glyph(cat, $("c-name").value);
    if (!dirTouched) setDir(dirFor(cat));
  };
  try {
    // The extension may have read the qualities from the page already: then
    // there is nothing to wait for.
    const known = inc.qualities?.length ? inc.qualities : null;
    info = known
      ? { title: (inc.filename || "video").replace(/\.[a-z0-9]{2,4}$/i, ""), site: "", duration: null, qualities: known }
      : await invoke("probe_media", { url: inc.url, headers });
    // A stream's own title is just its playlist's name ("index", "master"),
    // so use the page's title that came with it from the browser.
    const stream = /\.(m3u8|mpd)(?:$|[?#])/i.test(inc.url);
    const title = stream && inc.filename ? inc.filename.replace(/\.[a-z0-9]{2,4}$/i, "") : info.title;
    $("c-name").value = `${safeName(title)}.${info.qualities[0].ext}`;
    $("c-q").innerHTML = `<select id="c-qs">${info.qualities.map((q, i) => `<option value="${i}">${esc(qualityName(q))}${q.size ? ` · ${bytes(q.size)}` : ""}</option>`).join("")}</select>`;
    // Default to the best quality up to 1080p: 4K files are huge, and
    // they're one click away.
    const preferred = known && inc.pick != null ? inc.pick : info.qualities.findIndex((q) => /^\d+p/.test(q.label) && parseInt(q.label) <= 1080 && !/HDR/.test(q.label));
    $("c-qs").value = String(Math.max(0, preferred));
    $("c-qs").onchange = applyQuality;
    mediaQualities = info.qualities;
    confirmation = info;
    styledSelect($("c-qs") as HTMLSelectElement);
    applyQuality();
    $("c-start").disabled = $("c-later").disabled = false;
    fit();
    $("c-start").focus({ preventScroll: true });
  } catch (e) {
    $("c-name").value = "";
    $("c-q").innerHTML = `<span class="err">${esc(String(e))}</span>`;
    fit();
  } finally {
    clearInterval(status);
  }
  $("c-browse").onclick = async () => { const d = await invoke("pick_folder", { start: dir }); if (d) { setDir(d); dirTouched = true; } };
  $("c-cancel").onclick = () => { invoke("forget_confirm", { token }); $("w-close").click(); };
  const add = async (start: boolean) => {
    if (!info) return;
    const q = quality();
    const filename = safeFileName($("c-name").value, q.ext);
    const id = await addDownload({ url: inc.url, filename, dir, headers, start, window: currentWindow()?.label, format: q.format, size: q.size ?? null });
    if (id == null) return;
    invoke("forget_confirm", { token });
    if (!start) { $("w-close").click(); return; }
    history.replaceState(null, "", `?id=${id}`);
    progressView(id);
  };
  $("c-later").onclick = () => add(false);
  $("c-start").onclick = () => add(true);
  document.addEventListener("keydown", (e) => { if (e.key === "Enter" && !$("c-start").disabled && !(e.target as HTMLElement & HTMLInputElement).matches("select")) { e.preventDefault(); $("c-start").click(); } });
}

// ---------- New download from a torrent or magnet link ----------
// The torrent is read for its files; the user picks which to download.
async function torrentView(token: number, inc: Incoming, settings: Settings, headers: Header[]) {
  activeWindow = "torrent";
  confirmationError = "";
  confirmation = null;
  torrentSelected = [];
  let dir = settings.downloadDir, info: TorrentInfo | null = null;
  const magnet = inc.url.startsWith("magnet:");
  view.innerHTML = `
    <div class="d-head">${glyph("Compressed")}<div class="d-name"><input id="c-name" spellcheck="false" placeholder="${magnet ? t("download.askingPeers") : t("download.readingTorrent")}" data-i18n-placeholder="${magnet ? "download.askingPeers" : "download.readingTorrent"}" readonly><div class="d-sub"><span class="st" data-torrent-kind="${magnet ? "magnet" : "torrent"}">${magnet ? t("download.magnet") : t("download.torrent")}</span></div></div></div>
    <div class="t-files" id="t-files"><div class="t-wait"><span class="spinner"></span><span class="muted" data-torrent-wait="${magnet ? "download.findingPeers" : "download.readingFiles"}">${magnet ? t("download.findingPeers") : t("download.readingFiles")}</span></div></div>
    <div class="kv">
      <span class="k" data-i18n="download.selected">${esc(t("download.selected"))}</span><span class="v" id="t-sel">—</span>
      <span class="k" data-i18n="download.saveTo">${esc(t("download.saveTo"))}</span><span class="v"><span class="path" id="c-dir" title=""></span><button class="btn sm" id="c-browse" data-i18n="action.change">${esc(t("action.change"))}</button></span>
    </div>
    <div class="d-foot">
      <button class="btn" id="c-later" disabled data-i18n="action.later">${esc(t("action.later"))}</button>
      <span class="grow"></span>
      <button class="btn" id="c-cancel" data-i18n="action.cancel">${esc(t("action.cancel"))}</button>
      <button class="btn primary" id="c-start" disabled data-i18n="action.start">${esc(t("action.start"))}</button>
    </div>`;
  fit();
  const setDir = (d: string) => { dir = d; $("c-dir").textContent = d; $("c-dir").title = d; };
  setDir(dir);
  const chosen = (): number[] => [...view.querySelectorAll<HTMLInputElement>(".t-file input[data-i]:checked")].map((c) => Number(c.dataset.i));
  const update = () => {
    const sel = chosen(), size = sel.reduce((a, i) => a + info!.files[i].size, 0);
    torrentSelected = sel;
    $("t-sel").textContent = t("download.filesSelected", { selected: sel.length, total: info!.files.length, size: bytes(size) });
    $("c-start").disabled = $("c-later").disabled = sel.length === 0;
    const all = $("t-all"); if (all) all.checked = sel.length === info!.files.length;
  };
  try {
    info = await invoke("probe_torrent", { url: inc.url, headers });
    confirmation = info;
    $("c-name").value = info.name;
    const many = info.files.length > 1;
    $("t-files").innerHTML = (many ? `<label class="t-file t-allrow"><input type="checkbox" id="t-all" checked><span data-i18n="download.allFiles">${esc(t("download.allFiles"))}</span><span class="muted">${bytes(info.size)}</span></label>` : "") +
      info.files.map((f, i) => `<label class="t-file"><input type="checkbox" data-i="${i}" checked><span title="${esc(f.path)}">${esc(f.path)}</span><span class="muted">${bytes(f.size)}</span></label>`).join("");
    $("t-files").addEventListener("change", (e) => {
      if ((e.target as HTMLElement & HTMLInputElement).id === "t-all") view.querySelectorAll<HTMLInputElement>(".t-file input[data-i]").forEach((c) => (c.checked = (e.target as HTMLElement & HTMLInputElement).checked));
      update();
    });
    update();
    fit();
    $("c-start").focus({ preventScroll: true });
  } catch (e) {
    $("t-files").innerHTML = `<div class="t-wait"><span class="err">${esc(String(e))}</span></div>`;
    fit();
  }
  $("c-browse").onclick = async () => { const d = await invoke("pick_folder", { start: dir }); if (d) setDir(d); };
  $("c-cancel").onclick = () => { invoke("forget_confirm", { token }); $("w-close").click(); };
  const add = async (start: boolean) => {
    if (!info) return;
    const sel = chosen();
    if (!sel.length) return;
    const files = sel.length === info.files.length ? [] : sel;
    const size = sel.reduce((a, i) => a + info!.files[i].size, 0);
    const id = await addDownload({ url: inc.url, filename: info.name, dir, headers, start, window: currentWindow()?.label, size, torrentFiles: files });
    if (id == null) return;
    invoke("forget_confirm", { token });
    if (!start) { $("w-close").click(); return; }
    history.replaceState(null, "", `?id=${id}`);
    progressView(id);
  };
  $("c-later").onclick = () => add(false);
  $("c-start").onclick = () => add(true);
}

// ---------- progress / complete ----------
let current: Item | null = null, details = false, armedTimer = 0, unlisten: (() => void) | null = null, progressSeq = 0;
async function progressView(id: number) {
  const seq = ++progressSeq;
  unlisten?.();
  unlisten = null;
  await ready;
  if (seq !== progressSeq) return;
  confirmationError = "";
  activeWindow = "progress";
  let fromEvent = false;
  const stop = await listen("downloads", (e) => {
    if (seq !== progressSeq) return;
    fromEvent = true;
    const it = e.payload.find((i) => i.id === id);
    if (!it) { $("w-close").click(); return; }
    current = it;
    render();
  });
  if (seq !== progressSeq) { stop(); return; }
  unlisten = stop;
  const initial = await invoke("get_item", { id });
  if (seq !== progressSeq || fromEvent) return;
  if (!initial) { $("w-close").click(); return; }
  current = initial;
  render();
}

let layout = "";
function render() {
  const it = current;
  if (!it) return;
  const cat = it.category || catOf(it.filename);
  const pct = it.size ? Math.min(100, (it.downloaded / it.size) * 100) : it.status === "completed" ? 100 : 0;
  const eta = it.speed > 0 && it.size ? (it.size - it.downloaded) / it.speed : Infinity;

  // One card for every state; only the status line, bar colour, stats and
  // buttons change, so finishing a download feels like the same window.
  const state = it.status === "completed" ? "done" : it.status === "error" ? "error" : it.status === "downloading" ? "run" : "paused";
  const paused = state === "paused";
  const torrent = Array.isArray(it.torrentFiles);
  const media = !!it.format || torrent;
  const showDetails = details && !media && (state === "run" || state === "paused");
  // Queued items keep the paused (waiting, amber bar) layout except for the
  // footer buttons: like the main window, they can be paused, not resumed.
  const buttonLayout = it.status === "queued" ? "queued" : state;
  const key = `${language}:${buttonLayout}:${showDetails}`;
  if (layout !== key) {
    layout = key;
    const buttons = {
      run: `<button class="btn" data-a="cancel">${esc(t("action.cancel"))}</button><button class="btn" data-a="pause">${esc(t("action.pause"))}</button>`,
      queued: `<button class="btn" data-a="cancel">${esc(t("action.cancel"))}</button><button class="btn" data-a="pause">${esc(t("action.pause"))}</button>`,
      paused: `<button class="btn" data-a="cancel">${esc(t("action.cancel"))}</button><button class="btn primary" data-a="resume">${esc(t("action.resume"))}</button>`,
      done: `<button class="btn" data-a="folder">${esc(t("action.showFolder"))}</button><button class="btn" data-a="close">${esc(t("action.close"))}</button><button class="btn primary" data-a="open">${esc(t("action.open"))}</button>`,
      error: `<button class="btn" data-a="close">${esc(t("action.close"))}</button><button class="btn primary" data-a="resume">${esc(t("action.retry"))}</button>`,
    }[buttonLayout];
    view.innerHTML = `
      <div class="d-head"><span id="p-glyph" data-cat="${esc(cat)}">${glyph(cat, it.filename)}</span><div class="d-name"><b id="p-name" title="${esc(it.filename)}">${esc(it.filename)}</b><div class="d-sub" id="p-sub"></div></div></div>
      <div class="p-top"><span id="p-left"></span><span class="p-pct" id="p-pct"></span></div>
      <div class="segbar" id="p-bar"></div>
      <div class="p-meta" id="p-right"></div>
      <div class="kv" id="p-kv"></div>
      ${showDetails ? `<div class="conn"><div class="cscroll"><table class="ctable"><thead><tr><th>${esc(t("progress.part"))}</th><th>${esc(t("download.size"))}</th><th>${esc(t("progress.received"))}</th><th>${esc(t("progress.status"))}</th></tr></thead><tbody id="p-rows"></tbody></table></div></div>` : ""}
      <div class="d-foot">
        ${!media && (state === "run" || state === "paused") ? `<button class="ghost-btn" data-a="details">${icon(showDetails ? "chevUp" : "chevDown")}${esc(t(showDetails ? "progress.hideDetails" : "progress.showDetails"))}</button>` : ""}
        <span class="grow"></span>${buttons}
      </div>`;
    fit();
  }

  // The server can rename the file (or category) once it answers; update the
  // header in place so the progress view and its controls stay put.
  const glyphEl = $("p-glyph");
  if (glyphEl.dataset.cat !== cat) {
    glyphEl.dataset.cat = cat;
    glyphEl.innerHTML = glyph(cat, it.filename);
  }
  const nameEl = $("p-name");
  if (nameEl.textContent !== it.filename) {
    nameEl.textContent = it.filename;
    nameEl.title = it.filename;
  }

  const dir = it.path.replace(/[\\/][^\\/]*$/, "");
  // Every byte is in but the file is still being put together or checked.
  const finishing = state === "run" && !!it.size && it.downloaded >= it.size;
  const status = {
    run: [it.note ? localizedNote(it.note) : finishing ? t("status.finishing") : media ? (it.downloaded ? t("status.downloading") : t("progress.starting")) : it.connections ? t("status.downloading") : t("status.connecting"), "var(--accent)"],
    paused: [it.status === "queued" ? t("progress.waiting") : t("status.paused"), "var(--amber)"],
    done: [t("status.completed"), "var(--green)"],
    error: [it.error || t("status.error"), "var(--red)"],
  }[state];
  setTitle(state === "done" ? t("progress.complete") : state === "error" ? t("progress.failed") : `${Math.floor(pct)}% · ${it.filename}`);
  $("p-sub").innerHTML = `<span class="st ${state === "error" ? "err" : ""}" title="${esc(status[0])}">${esc(status[0])}</span><span class="from">${esc(t("progress.from", { host: host(it.url) }))}</span>`;
  $("p-pct").textContent = it.size || state === "done" ? `${Math.floor(pct)}%` : "";
  // Still preparing (fetching the video tools): no numbers to show yet.
  const preparing = state === "run" && !!it.note && !it.downloaded;
  $("p-left").textContent = preparing ? "" : state === "done" ? bytes(it.size) : it.size ? t("progress.receivedOf", { received: bytes(it.downloaded), total: bytes(it.size) }) : bytes(it.downloaded);
  const conns = it.connections ? t("progress.connections", { count: it.connections }) : "";
  $("p-right").textContent = state === "run" && !finishing && !preparing ? [speed(it.speed), t("progress.left", { time: dur(eta) }), conns].filter(Boolean).join("   ·   ")
    : state === "done" ? t("progress.finishedAt", { time: whenFull(it.completedAt) }) : "";
  const bar = $("p-bar");
  bar.className = `segbar ${state} ${!it.size && state === "run" ? "indet" : ""}`;
  segBar(bar, null, undefined, pct);
  const row = (k: string, v: string, cls = "") => `<span class="k">${k}</span><span class="v"><span class="${cls}" title="${esc(v)}">${esc(v)}</span></span>`;
  const kv = row(t("progress.location"), dir, "path") +
    (state === "done" ? "" : torrent ? row(t("progress.files"), it.torrentFiles!.length ? t("progress.filesCount", { count: it.torrentFiles!.length }) : t("progress.all")) : media ? row(t("download.quality"), qualityLabel(it.format)) : row(t("progress.resume"), it.resumable ? t("progress.supported") : t("progress.notSupported"))) +
    row(t("download.address"), it.url);
  if ($("p-kv").innerHTML !== kv) $("p-kv").innerHTML = kv;

  if (showDetails) {
    const segs = (it.segments || []).filter(([s, , e]) => e > s);
    $("p-rows").innerHTML = segs.map(([s, p, e], n) => {
      const done = p >= e;
      return `<tr class="${done ? "done" : ""}"><td>${n + 1}</td><td>${bytes(e - s)}</td><td>${Math.floor(((p - s) / Math.max(1, e - s)) * 100)}%</td><td>${esc(t(done ? "progress.done" : paused ? "status.paused" : "progress.receiving"))}</td></tr>`;
    }).join("") || `<tr><td colspan="4" class="muted">${esc(t("progress.noParts"))}</td></tr>`;
  }
}

function qualityLabel(format: string | null) {
  const h = /height=(\d+)/.exec(format || "");
  return h ? `${h[1]}p` : /^ba/.test(format || "") ? t("progress.audioOnly") : /^hls/.test(format || "") ? t("progress.browserChoice") : t("progress.best");
}

view.addEventListener("click", async (e) => {
  const b = (e.target as HTMLElement & HTMLInputElement).closest<HTMLElement>("[data-a]");
  if (!b || !current) return;
  const id = current.id;
  switch (b.dataset.a) {
    case "details": details = !details; render(); break;
    case "pause": invoke("pause", { ids: [id] }); break;
    case "resume": layout = ""; invoke("resume", { ids: [id] }); break;
    case "open": invoke("open_file", { id }); $("w-close").click(); break;
    case "folder": invoke("open_folder", { id }); break;
    case "close": $("w-close").click(); break;
    case "cancel":
      // Ask twice instead of a second dialog: the button arms for 3 s.
      if (!b.classList.contains("armed")) {
        b.classList.add("armed"); b.textContent = t("progress.cancelConfirm");
        clearTimeout(armedTimer);
        armedTimer = window.setTimeout(() => { b.classList.remove("armed"); b.textContent = t("action.cancel"); }, 3000);
      } else {
        await invoke("remove", { ids: [id], deleteFiles: false });
        $("w-close").click();
      }
      break;
  }
});

// Theme and language: the saved choices and changes made in Settings while open.
const ready = invoke("get_state").then((s) => { window.setTheme(s.settings.theme); setLanguage(s.settings.language); }).catch(() => {});
listen("settings", (e) => { window.setTheme(e.payload.theme); setLanguage(e.payload.language); });

if (params.has("confirm")) confirmView(Number(params.get("confirm")));
else if (params.has("id")) progressView(Number(params.get("id")));

// The system dropdown is a plain white list on Windows. This keeps the
// <select> as the value holder but shows the choices in the app's own menu.
const nativeValue = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, "value")!;
function styledSelect(sel: HTMLSelectElement) {
  if (sel.dataset.styled) return;
  sel.dataset.styled = "1";
  sel.hidden = true;
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "dd";
  btn.id = `${sel.id}-btn`;
  sel.after(btn);
  const label = () => { btn.innerHTML = `<span>${esc(sel.selectedOptions[0]?.text || "")}</span>${icon("chevron")}`; };
  // Keep the button in step when code sets the value.
  Object.defineProperty(sel, "value", {
    get: () => nativeValue.get!.call(sel),
    set: (v) => { nativeValue.set!.call(sel, v); label(); },
  });
  label();
  btn.onclick = (e) => {
    e.stopPropagation();
    document.querySelector(".dd-menu")?.remove();
    const menu = document.createElement("div");
    menu.className = "menu dd-menu";
    menu.innerHTML = [...sel.options].map((o, i) =>
      `<button type="button" data-i="${i}" class="${i === sel.selectedIndex ? "on" : ""}">${esc(o.text)}</button>`).join("");
    document.body.append(menu);
    const r = btn.getBoundingClientRect();
    menu.style.minWidth = `${r.width}px`;
    menu.style.left = `${Math.min(r.left, innerWidth - menu.offsetWidth - 8)}px`;
    // Open downward if it fits, else upward; scroll if neither does.
    const below = innerHeight - r.bottom - 8, above = r.top - 8;
    const down = menu.offsetHeight <= below || below >= above;
    menu.style.maxHeight = `${down ? below : above}px`;
    menu.style.top = down ? `${r.bottom + 4}px` : `${r.top - 4 - Math.min(menu.offsetHeight, above)}px`;
    (menu.querySelector(".on") as HTMLElement | null)?.scrollIntoView({ block: "nearest" });
    const close = () => { menu.remove(); document.removeEventListener("click", close); };
    menu.onclick = (ev) => {
      const b = (ev.target as HTMLElement).closest<HTMLElement>("[data-i]");
      if (!b) return;
      sel.selectedIndex = Number(b.dataset.i);
      label();
      sel.dispatchEvent(new Event("change"));
      close();
    };
    setTimeout(() => document.addEventListener("click", close));
  };
}
