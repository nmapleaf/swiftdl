import assert from "node:assert/strict";
import test from "node:test";
import { DEFAULT_LANGUAGE, LANGUAGES, normalizeLanguage, translate, localizedUpdateError, localizedRenameError, renameSelectionEnd, messages, draftLanguage, unchangedDraft, pluralKey, type MessageKey } from "./i18n.js";
import { createPowerState, applyPowerEvent, requestPowerCancel, type PowerUpdate } from "./power-dialog.js";
import { catOf, defaultCategories } from "./util.js";
import { renameShortcutTarget, shouldResetRenameOnClose, replaceRenamedItem, renameNameError, resolveRenamableItem } from "./rename.js";

test("English is the default and unknown or legacy values fall back safely", () => {
  assert.equal(DEFAULT_LANGUAGE, "en");
  for (const value of [undefined, null, "", "zh", "fr", "EN", "zh_CN"]) {
    assert.equal(normalizeLanguage(value), "en");
    assert.equal(translate(value, "settings.language"), "Languages");
  }
});

test("supported languages retain their stable persisted identifiers", () => {
  assert.deepEqual(LANGUAGES.map(({ id }) => id), ["en", "zh-CN"]);
  assert.equal(normalizeLanguage("en"), "en");
  assert.equal(normalizeLanguage("zh-CN"), "zh-CN");
});

test("main navigation and General settings switch between English and Chinese", () => {
  assert.equal(translate("zh-CN", "nav.all"), "全部下载");
  assert.equal(translate("zh-CN", "settings.general"), "通用");
  assert.equal(translate("zh-CN", "action.save"), "保存");
  assert.equal(translate("en", "settings.general"), "General");
  assert.ok(translate("zh-CN", "command.openSettings").includes("设置"));
  assert.ok(translate("en", "command.openSettings").toLowerCase().includes("settings"));
  assert.notEqual(translate("zh-CN", "settings.themeHint"), translate("en", "settings.themeHint"));
});

test("interpolation escapes neither catalog content nor values", () => {
  assert.equal(translate("en", "nav.activeQueued", { active: 2, queued: ", 1 queued" }), "2 active, 1 queued");
  assert.equal(translate("zh-CN", "nav.remaining", { summary: "1 个排队中", size: "2 MB" }), "1 个排队中 · 剩余 2 MB");
  assert.equal(translate("zh-CN", "settings.seed.ratio", { ratio: 2 }), "分享率达 2 后停止");
});

test("background settings events preserve an open dialog's language draft", () => {
  assert.equal(draftLanguage({ language: "en" }, "zh-CN", true), "zh-CN");
  assert.equal(draftLanguage({ language: "en" }, "zh-CN", false), "en");
  assert.equal(draftLanguage({}, "zh-CN", false), "en");
});

test("settings events update only untouched scheduled actions", () => {
  assert.equal(unchangedDraft("shutdown", "shutdown", "nothing", true), "nothing");
  assert.equal(unchangedDraft("shutdown", "sleep", "nothing", true), "sleep");
  assert.equal(unchangedDraft("shutdown", "shutdown", "nothing", false), "shutdown");
  assert.equal(unchangedDraft(0, 1234, 0, true), 1234);
  assert.equal(unchangedDraft(1234, 1234, 0, true), 0);
});

test("secondary settings and Browser installation have matching English and Chinese messages", () => {
  const keys = ["settings.connections", "settings.speedLimit", "settings.startAt", "browser.guideTitle", "browser.firefoxGuide", "browser.debugLog"] satisfies readonly MessageKey[];
  for (const key of keys) {
    assert.ok(messages.en[key]);
    assert.ok(messages["zh-CN"][key]);
    assert.notEqual(messages.en[key], messages["zh-CN"][key], key);
  }
  assert.equal(translate("zh-CN", "browser.connected", { browser: "Brave" }), "已连接到 Brave");
  assert.equal(translate("zh-CN", "about.version", { version: "0.5.2" }), "版本 0.5.2");
  assert.equal(translate("en", "about.version", { version: "0.5.2" }), "Version 0.5.2");
  assert.equal(translate("en", "settings.startAtWait", { time: "Mon 02:00" }), "Downloads wait until Mon 02:00");
  assert.equal(translate("zh-CN", "settings.apiEndpoints", { port: 6800 }), "网页远程控制：http://127.0.0.1:6800 · 工具接口：/jsonrpc");
  assert.equal(translate("en", "settings.apiEndpoints", { port: 6800 }), "Web remote: http://127.0.0.1:6800 · For tools: /jsonrpc");
  assert.equal(translate("zh-CN", "download.mirrorsPlaceholder"), "可选：同一文件的其他链接");
  assert.equal(translate("zh-CN", "download.sumPlaceholder"), "可选：粘贴以校验文件");
  assert.ok(translate("zh-CN", "download.mirrorsTitle").includes("同一文件"));
});

test("download confirmation, media, torrent and progress messages retain dynamic data", () => {
  assert.equal(translate("zh-CN", "download.resumable", { count: 8 }), "支持续传 · 最多 8 个连接");
  assert.equal(translate("zh-CN", "download.filesSelected", { selected: 2, total: 5, size: "3 MB" }), "已选 2 / 5 个文件 · 3 MB");
  assert.equal(translate("zh-CN", "download.reachFile", { error: "HTTP 503" }), "无法访问该文件：HTTP 503");
  assert.equal(translate("en", "progress.cancelConfirm"), "Cancel download?");
  assert.equal(translate("zh-CN", "progress.cancelConfirm"), "取消此下载？");
  const keys = ["download.title", "download.gettingVideo", "download.findingPeers", "progress.complete", "progress.showDetails"] satisfies readonly MessageKey[];
  for (const key of keys) {
    assert.notEqual(messages.en[key], messages["zh-CN"][key], key);
  }
});

test("main-window dialogs, menus and toasts have matching bilingual messages", () => {
  const keys = [
    "drop.title", "composer.idle", "composer.invalidUrl", "composer.metalinkAdded",
    "playlist.title", "playlist.high", "composer.findFiles", "grab.files",
    "inspector.progress", "inspector.receivedOf", "delete.cancelText", "delete.manyLiveText",
    "menu.selected", "palette.noResults", "onboard.title", "update.available",
    "toast.downloading", "toast.removedMany", "action.downloadBrowser",
    "common.open", "common.yes", "common.noResume", "action.clearFinishedHint",
    "action.copyPath", "action.copyLink", "action.showFolder", "action.retry", "action.more",
    "action.dismiss", "action.custom", "action.pause", "action.resume", "action.removeCount",
    "composer.unknownSize", "composer.reachLink", "playlist.loading", "playlist.count",
    "grab.allFiles", "grab.loading", "grab.none", "inspector.sha256", "inspector.from",
    "delete.confirmMany", "palette.pauseAll", "palette.resumeAll", "palette.limit",
    "palette.noLimit", "palette.browser", "onboard.addTo", "onboard.description",
    "update.notes", "update.download", "toast.copyNewLink", "toast.pasteNoLinks", "toast.noClipboardLink",
  ] satisfies readonly MessageKey[];
  for (const key of keys) {
    assert.ok(messages.en[key]);
    assert.ok(messages["zh-CN"][key]);
    assert.notEqual(messages.en[key], messages["zh-CN"][key], key);
  }
  assert.equal(translate("en", "playlist.downloadCountPlural", { count: 2 }), "Download 2 videos");
  assert.equal(translate("zh-CN", "playlist.downloadCount", { count: 2 }), "下载 2 个视频");
  assert.equal(translate("en", "delete.manyTitle", { count: 2 }), "Remove 2 downloads?");
  assert.equal(translate("zh-CN", "delete.manyTitle", { count: 2 }), "移除 2 个下载？");
  assert.equal(translate("en", "toast.downloading", { name: "file <1>.zip" }), "Downloading file <1>.zip");
  assert.equal(translate("zh-CN", "toast.downloading", { name: "文件.zip" }), "正在下载 文件.zip");
  assert.equal(translate("zh-CN", "palette.goTo", { view: "音乐" }), "前往音乐");
});

test("upstream settings, phone, AI and video extras have bilingual messages", () => {
  const keys = [
    "settings.categories", "settings.subtitles", "settings.sponsorSegments", "settings.videoInfo",
    "settings.ai", "settings.phone", "dialog.aiAssistants", "dialog.yourPhone",
    "phone.stepWifi", "phone.secretWarning", "phone.offline", "ai.desktopHint",
    "download.addingSubtitles", "download.removingSponsors", "download.addingMetadata",
  ] satisfies readonly MessageKey[];
  for (const key of keys) {
    assert.ok(messages.en[key]);
    assert.ok(messages["zh-CN"][key]);
    assert.notEqual(messages.en[key], messages["zh-CN"][key], key);
  }
  assert.equal(translate("zh-CN", "settings.categoriesCount", { count: 6 }), "6 个分类");
  assert.equal(translate("en", "settings.categoriesCount", { count: 6 }), "6 categories");
  assert.equal(translate("zh-CN", "categories.invalidFolder", { name: "Video" }), "“Video”的文件夹无效。");
  const moved = translate("zh-CN", "categories.movedFrom", { types: ".mp4", source: "音乐" });
  assert.equal(moved, ".mp4（来自音乐）");
  assert.equal(translate("zh-CN", "categories.moved", { types: moved, name: "视频" }), "已将.mp4（来自音乐）移至视频");
  assert.equal(translate("en", "categories.moved", { types: "mp4; mkv", name: "Video" }), "Moved mp4; mkv to Video");
});

test("English count messages retain singular and plural forms", () => {
  assert.equal(translate("en", pluralKey("composer.metalinkAdded", 1), { name: "file", count: 1 }), "Downloading file from 1 address");
  assert.equal(translate("en", pluralKey("composer.metalinkAdded", 2), { name: "file", count: 2 }), "Downloading file from 2 addresses");
  assert.equal(translate("en", pluralKey("toast.adding", 1), { count: 1 }), "Adding 1 download");
  assert.equal(translate("en", pluralKey("toast.adding", 2), { count: 2 }), "Adding 2 downloads");
  assert.equal(translate("en", pluralKey("playlist.downloadCount", 1), { count: 1 }), "Download 1 video");
  assert.equal(translate("en", pluralKey("playlist.downloadCount", 2), { count: 2 }), "Download 2 videos");
  assert.equal(translate("en", pluralKey("grab.downloadCount", 1), { count: 1 }), "Download 1 file");
  assert.equal(translate("en", pluralKey("grab.downloadCount", 2), { count: 2 }), "Download 2 files");
  assert.equal(translate("en", pluralKey("grab.review", 1), { count: 1 }), "1 link ready to review");
  assert.equal(translate("en", pluralKey("grab.review", 2), { count: 2 }), "2 links ready to review");
  assert.equal(translate("zh-CN", pluralKey("grab.review", 2), { count: 2 }), "有 2 个链接待确认");
  assert.equal(translate("en", "bulk.selected", { count: 3 }), "3 selected");
  assert.equal(translate("zh-CN", "bulk.selected", { count: 3 }), "已选 3 项");
  assert.equal(translate("zh-CN", "bulk.selectItem", { name: "file.zip" }), "选择 file.zip");
  assert.equal(translate("zh-CN", "settings.close"), "关闭设置");
  assert.equal(translate("zh-CN", "action.select"), "选择");
  assert.equal(translate("zh-CN", "action.selectDoneHint"), "退出多选模式");
  assert.equal(translate("zh-CN", "grab.reviewTitle"), "确认下载链接");
  assert.equal(translate("en", "grab.reviewTitle"), "Review links");
  assert.equal(translate("zh-CN", "action.done"), "完成");
  assert.equal(translate("zh-CN", "action.delete"), "删除");
  assert.equal(translate("en", "delete.manyLiveText", { live: 1, count: 3 }), "1 still running or waiting will stop and their partial data will be deleted. The rest will be removed from SwiftDL.");
  assert.equal(translate("zh-CN", "delete.manyLiveText", { live: 1, count: 3 }), "1 个仍在运行或等待的下载将停止，其已下载的未完成数据将被删除。其余下载将从 SwiftDL 中移除。");
});

test("rename messages and localizedRenameError cover every backend error in both languages", () => {
  const keys = [
    "action.rename", "action.renameEllipsis", "rename.title", "rename.fileName",
    "rename.errNotFound", "rename.errNotFinished", "rename.errEmpty", "rename.errInvalid",
    "rename.errMissing", "rename.errExists", "rename.errFolderInUse", "rename.errFailed",
  ] satisfies readonly MessageKey[];
  for (const key of keys) {
    assert.ok(messages.en[key]);
    assert.ok(messages["zh-CN"][key]);
  }
  const cases: Array<[unknown, string, string]> = [
    ["Download not found", "Download not found", "未找到该下载"],
    ["Only finished downloads can be renamed", "Only finished downloads can be renamed", "只能重命名已完成的下载"],
    ["File name is empty", "File name is empty", "文件名不能为空"],
    ["That name can't be used", "That name can't be used", "无法使用该文件名"],
    ["The file is no longer at its saved location", "The file is no longer at its saved location", "文件已不在原来的保存位置"],
    ["A file with that name already exists", "A file with that name already exists", "同名文件已存在"],
    ["Another download uses a file inside this folder", "Another download uses a file inside this folder", "其他下载任务正在使用此文件夹中的文件"],
    ["Couldn't rename the file: Access is denied", "Couldn't rename the file: Access is denied", "无法重命名文件：Access is denied"],
  ];
  for (const [raw, en, zh] of cases) {
    assert.equal(localizedRenameError("en", raw), en);
    assert.equal(localizedRenameError("zh-CN", raw), zh);
    assert.equal(localizedRenameError("fr", raw), en, "unknown language falls back to English");
  }
  assert.equal(localizedRenameError("zh-CN", "network offline"), "network offline");
  assert.equal(localizedRenameError("en", new Error("disk full")), "Error: disk full");
  assert.equal(translate("zh-CN", "action.rename"), "重命名");
  assert.equal(translate("zh-CN", "action.renameEllipsis"), "重命名…");
});

test("renameSelectionEnd selects the stem without extensions or dotfile prefixes", () => {
  assert.equal(renameSelectionEnd("photo.jpg"), 5);
  assert.equal(renameSelectionEnd("archive.tar.gz"), "archive.tar".length);
  assert.equal(renameSelectionEnd(".gitignore"), ".gitignore".length);
  assert.equal(renameSelectionEnd("no-extension"), "no-extension".length);
  assert.equal(renameSelectionEnd(""), 0);
});

test("catOf treats leading-dot-only hidden names as extensionless like Rust", () => {
  assert.equal(catOf(".mp3"), "Other");
  assert.equal(catOf(".gitignore"), "Other");
  assert.equal(catOf("song.mp3", defaultCategories()), "Music");
  assert.equal(catOf(".config.mp3", defaultCategories()), "Music");
});

test("rename shortcut target prefers a single-item menu and respects selection and latest list", () => {
  const done = { id: 1, status: "completed" };
  const otherDone = { id: 2, status: "completed" };
  const paused = { id: 3, status: "paused" };
  const all = [done, otherDone, paused];
  assert.equal(renameShortcutTarget(true, { kind: "item", item: done }, [otherDone], all), done);
  assert.equal(renameShortcutTarget(true, { kind: "item", item: paused }, [done], all), null);
  assert.equal(renameShortcutTarget(true, { kind: "many" }, [done, otherDone], all), null);
  assert.equal(renameShortcutTarget(true, { kind: "many", item: undefined }, [done], all), null);
  assert.equal(renameShortcutTarget(true, { kind: "limit" }, [done], all), null);
  assert.equal(renameShortcutTarget(true, null, [done], all), null);
  assert.equal(renameShortcutTarget(false, null, [done], all), done);
  assert.equal(renameShortcutTarget(false, null, [], all), null);
  assert.equal(renameShortcutTarget(false, null, [done, otherDone], all), null);
  assert.equal(renameShortcutTarget(false, null, [paused], all), null);
  // Item removed from the list after the menu opened: never open for the stale object.
  assert.equal(renameShortcutTarget(true, { kind: "item", item: done }, [], all.filter((i) => i.id !== done.id)), null);
  // Item changed status after the menu opened: use latest state and refuse.
  const latestPaused = { id: 1, status: "paused" };
  assert.equal(renameShortcutTarget(true, { kind: "item", item: done }, [done], [latestPaused]), null);
  // Fresh object from the list is returned instead of a stale menuContext reference.
  const renamed = { id: 1, status: "completed" };
  assert.equal(renameShortcutTarget(true, { kind: "item", item: done }, [], [renamed]), renamed);
});

test("mock rename name validator rejects FEFF device names and invisible format characters", () => {
  // mock.ts delegates its rename name validation to renameNameError.
  assert.equal(renameNameError("\u{FEFF}CON.txt"), "That name can't be used");
  assert.equal(renameNameError("\u{feff}con.txt"), "That name can't be used");
  assert.equal(renameNameError("\u{FEFF}plain.txt"), "That name can't be used");
  assert.equal(renameNameError("\u{202E}CON.txt"), "That name can't be used");
  assert.equal(renameNameError("\u{2066}plain.txt"), "That name can't be used");
  assert.equal(renameNameError("\u{00AD}plain.txt"), "That name can't be used");
  assert.equal(renameNameError("ok.txt"), null);
  assert.equal(renameNameError("   "), "File name is empty");
});

test("resolveRenamableItem re-reads the latest item by id", () => {
  const latest = { id: 7, status: "completed", filename: "new-name.mp4" };
  assert.equal(resolveRenamableItem([latest], 7), latest);
  assert.equal(resolveRenamableItem([latest], 7)?.filename, "new-name.mp4");
  assert.equal(resolveRenamableItem([], 7), null, "removed item resolves to null");
  assert.equal(resolveRenamableItem([{ id: 7, status: "paused", filename: "new-name.mp4" }], 7), null);
});

test("rename close guard and replacement never reset a reopened dialog or resurrect removed items", () => {
  assert.equal(shouldResetRenameOnClose(true), false);
  assert.equal(shouldResetRenameOnClose(false), true);
  const a = { id: 1, filename: "a.bin" };
  const b = { id: 2, filename: "b.bin" };
  const items = [a, b];
  const updated = { ...a, filename: "renamed.bin" };
  assert.equal(replaceRenamedItem(items, updated), true);
  assert.deepEqual(items.map((i) => i.filename), ["renamed.bin", "b.bin"]);
  const gone = { id: 99, filename: "gone.bin" };
  assert.equal(replaceRenamedItem(items, gone), false);
  assert.deepEqual(items.map((i) => i.id), [1, 2], "a late reply must not re-insert a removed download");
});

test("when-done banners and the power countdown have bilingual messages", () => {
  const keys = [
    "whenDone.banner.close", "whenDone.banner.sleep", "whenDone.banner.shutdown",
    "power.countdownBody", "power.cancelled", "power.cancelFailed",
  ] satisfies readonly MessageKey[];
  for (const key of keys) {
    assert.ok(messages.en[key]);
    assert.ok(messages["zh-CN"][key]);
    assert.notEqual(messages.en[key], messages["zh-CN"][key], key);
  }
  assert.ok(messages.en["settings.whenDoneHint"].includes("60"));
  assert.ok(messages["zh-CN"]["settings.whenDoneHint"].includes("60"));
  assert.equal(translate("en", pluralKey("power.sleepCountdown", 1), { count: 1 }), "Going to sleep in 1 second");
  assert.equal(translate("en", pluralKey("power.sleepCountdown", 2), { count: 2 }), "Going to sleep in 2 seconds");
  assert.equal(translate("en", pluralKey("power.shutdownCountdown", 1), { count: 1 }), "Shutting down in 1 second");
  assert.equal(translate("en", pluralKey("power.shutdownCountdown", 45), { count: 45 }), "Shutting down in 45 seconds");
  assert.equal(translate("zh-CN", pluralKey("power.sleepCountdown", 45), { count: 45 }), "将在 45 秒后进入睡眠");
  assert.equal(translate("zh-CN", pluralKey("power.shutdownCountdown", 45), { count: 45 }), "将在 45 秒后关机");
});

test("power dialog: interleaved generations never cancel a newer countdown", () => {
  const state = createPowerState();
  const updates: PowerUpdate[] = [];
  const apply = (update: PowerUpdate) => { updates.push(update); };
  const events = [
    { id: 1, countdown: { action: "shutdown" as const, left: 60 } },
    { id: 1, countdown: null },
    { id: 2, countdown: { action: "sleep" as const, left: 60 } },
    { id: 2, countdown: null },
    { id: 3, countdown: { action: "shutdown" as const, left: 60 } },
    // Late packets from older generations must be ignored.
    { id: 1, countdown: null },
    { id: 2, countdown: { action: "sleep" as const, left: 30 } },
    { id: 3, countdown: { action: "shutdown" as const, left: 60 } },
  ];
  for (const event of events) apply(applyPowerEvent(state, event));
  assert.equal(state.active?.id, 3);
  assert.equal(state.active?.left, 60);
  assert.equal(state.maxEndedId, 2);
  assert.equal(state.cancellingId, null);
  assert.equal(updates.filter((u) => u.close).length, 2, "only generations 1 and 2 closed");
  const opens = updates.filter((u) => u.open);
  assert.equal(opens.length, 3);
  for (const open of opens) {
    assert.equal(open.cancelDisabled, false, "each new generation re-enables the button");
  }
  assert.equal(updates.at(-1)?.render, false, "a stale duplicate tick is ignored");
});

test("power dialog: a countdown tick during a pending cancel does not duplicate it", async () => {
  const state = createPowerState();
  const updates: PowerUpdate[] = [];
  const apply = (update: PowerUpdate) => { updates.push(update); };
  apply(applyPowerEvent(state, { id: 4, countdown: { action: "shutdown", left: 10 } }));
  const calls: number[] = [];
  let resolveCancel!: (cancelled: boolean) => void;
  const pending = requestPowerCancel(
    state,
    (id) => {
      calls.push(id);
      return new Promise<boolean>((resolve) => { resolveCancel = resolve; });
    },
    apply,
  );
  assert.equal(state.cancellingId, 4);
  assert.equal(updates.at(-1)?.cancelDisabled, true);
  apply(applyPowerEvent(state, { id: 4, countdown: { action: "shutdown", left: 9 } }));
  assert.equal(state.active?.left, 9);
  assert.equal(updates.at(-1)?.render, true);
  assert.equal(updates.at(-1)?.cancelDisabled, true, "button stays disabled while cancelling");
  await requestPowerCancel(state, async () => true, apply);
  assert.deepEqual(calls, [4], "a second click does not send another cancel");
  resolveCancel(true);
  await pending;
  assert.equal(state.active, null);
  assert.equal(state.cancellingId, null);
  assert.equal(state.maxEndedId, 4);
  assert.equal(updates.at(-1)?.close, true);
  assert.equal(updates.at(-1)?.toast, "cancelled");
  assert.equal(updates.at(-1)?.cancelDisabled, false);
});

test("power dialog: an IPC failure keeps the countdown and allows a retry", async () => {
  const state = createPowerState();
  const updates: PowerUpdate[] = [];
  const apply = (update: PowerUpdate) => { updates.push(update); };
  apply(applyPowerEvent(state, { id: 7, countdown: { action: "sleep", left: 12 } }));
  let calls = 0;
  await requestPowerCancel(
    state,
    async (id) => {
      calls++;
      assert.equal(id, 7);
      throw new Error("ipc failed");
    },
    apply,
  );
  assert.equal(calls, 1);
  assert.equal(state.maxEndedId, 0, "failed cancel does not end the generation");
  assert.equal(state.active?.id, 7);
  assert.equal(state.active?.left, 12);
  assert.equal(state.cancellingId, null);
  const failed = updates.at(-1)!;
  assert.equal(failed.close, false);
  assert.equal(failed.toast, "failed");
  assert.equal(failed.cancelDisabled, false);

  apply(applyPowerEvent(state, { id: 7, countdown: { action: "sleep", left: 11 } }));
  assert.equal(state.active?.left, 11);
  assert.equal(updates.at(-1)?.render, true);

  await requestPowerCancel(state, async () => true, apply);
  assert.equal(state.active, null);
  assert.equal(state.maxEndedId, 7);
  assert.equal(state.cancellingId, null);
  assert.equal(updates.at(-1)?.close, true);
  assert.equal(updates.at(-1)?.toast, "cancelled");
});

test("power dialog: a Go result closes without a toast and a confirmed cancel toasts", async () => {
  const state = createPowerState();
  const updates: PowerUpdate[] = [];
  const apply = (update: PowerUpdate) => { updates.push(update); };
  apply(applyPowerEvent(state, { id: 9, countdown: { action: "shutdown", left: 1 } }));
  await requestPowerCancel(state, async () => false, apply);
  assert.equal(updates.at(-1)?.close, true);
  assert.equal(updates.at(-1)?.toast, null);
  assert.equal(state.active, null);
  assert.equal(state.maxEndedId, 9);
  assert.equal(state.cancellingId, null);

  apply(applyPowerEvent(state, { id: 10, countdown: { action: "shutdown", left: 5 } }));
  await requestPowerCancel(state, async () => true, apply);
  assert.equal(updates.at(-1)?.close, true);
  assert.equal(updates.at(-1)?.toast, "cancelled");
  assert.equal(state.active, null);
  assert.equal(state.maxEndedId, 10);
  assert.equal(state.cancellingId, null);
});

test("power dialog: a stale cancelled result does not toast or close a newer generation", async () => {
  const state = createPowerState();
  const updates: PowerUpdate[] = [];
  const apply = (update: PowerUpdate) => { updates.push(update); };
  apply(applyPowerEvent(state, { id: 11, countdown: { action: "shutdown", left: 30 } }));
  let resolveCancel!: (cancelled: boolean) => void;
  const pending = requestPowerCancel(
    state,
    () => new Promise<boolean>((resolve) => { resolveCancel = resolve; }),
    apply,
  );
  assert.equal(state.cancellingId, 11);
  apply(applyPowerEvent(state, { id: 11, countdown: null }));
  const afterEnd = state.active;
  assert.equal(afterEnd, null);
  apply(applyPowerEvent(state, { id: 12, countdown: { action: "sleep", left: 60 } }));
  assert.equal(state.active?.id, 12);
  resolveCancel(true);
  await pending;
  const last = updates.at(-1)!;
  assert.equal(last.toast, null);
  assert.equal(last.close, false);
  assert.equal(state.active?.id, 12);
  assert.equal(state.active?.left, 60);
  assert.equal(state.cancellingId, null);
});

test("power dialog: a stale cancel error does not toast over a newer generation", async () => {
  const state = createPowerState();
  const updates: PowerUpdate[] = [];
  const apply = (update: PowerUpdate) => { updates.push(update); };
  apply(applyPowerEvent(state, { id: 21, countdown: { action: "shutdown", left: 30 } }));
  let rejectCancel!: (error: Error) => void;
  const pending = requestPowerCancel(
    state,
    () => new Promise<boolean>((_, reject) => { rejectCancel = reject; }),
    apply,
  );
  apply(applyPowerEvent(state, { id: 21, countdown: null }));
  apply(applyPowerEvent(state, { id: 22, countdown: { action: "sleep", left: 60 } }));
  rejectCancel(new Error("late ipc failure"));
  await pending;
  const last = updates.at(-1)!;
  assert.equal(last.toast, null);
  assert.equal(last.close, false);
  assert.equal(state.active?.id, 22);
  assert.equal(state.active?.left, 60);
  assert.equal(state.cancellingId, null);
});

test("update progress and yt-dlp recovery notes have matching bilingual messages", () => {
  const keys = [
    "update.verifying", "update.starting", "update.failedTitle", "update.retry",
    "update.progress", "update.downloadedOf", "download.updatingYtdlp",
    "download.clearingYtdlpCache", "download.retrying", "update.sizeMismatch",
    "update.digestMismatch", "update.versionChanged",
  ] satisfies readonly MessageKey[];
  for (const key of keys) {
    assert.ok(messages.en[key]);
    assert.ok(messages["zh-CN"][key]);
    assert.notEqual(messages.en[key], messages["zh-CN"][key], key);
  }
  assert.equal(
    translate("zh-CN", "update.downloadedOf", { downloaded: "12.0 MB", total: "31.0 MB" }),
    "已下载 12.0 MB，共 31.0 MB",
  );
  assert.equal(
    localizedUpdateError("zh-CN", "update-size-mismatch:8:7"),
    "下载的更新大小为 8 字节，但发布信息标明为 7 字节。该文件已删除。",
  );
  assert.equal(
    localizedUpdateError("en", "update-version-changed:99.0.0"),
    "SwiftDL 99.0.0 is now available. Check the new release and try again.",
  );
  assert.equal(localizedUpdateError("zh-CN", "network failed"), "network failed");
});

test("update settings and status messages have matching bilingual text", () => {
  const keys = [
    "settings.updates", "settings.autoCheckUpdates", "settings.autoCheckUpdatesHint",
    "settings.updateInterval", "settings.updateIntervalHint",
    "settings.updateInterval.1", "settings.updateInterval.6",
    "settings.updateInterval.12", "settings.updateInterval.24",
    "settings.updateStatus", "update.check", "update.checking", "update.upToDate",
    "update.skippedStatus", "update.checkFailed",
  ] satisfies readonly MessageKey[];
  for (const key of keys) {
    assert.ok(messages.en[key]);
    assert.ok(messages["zh-CN"][key]);
    assert.notEqual(messages.en[key], messages["zh-CN"][key], key);
  }
  assert.equal(translate("en", "update.skippedStatus", { version: "99.0.0" }), "Version 99.0.0 is skipped. Check for updates to look again.");
  assert.equal(translate("zh-CN", "update.skippedStatus", { version: "99.0.0" }), "已跳过版本 99.0.0，点击检查更新可重新查找。");
  assert.equal(translate("en", "update.checkFailed", { error: "offline" }), "Couldn't check for updates: offline");
  assert.equal(translate("zh-CN", "update.checkFailed", { error: "offline" }), "无法检查更新：offline");
  assert.equal(translate("en", "settings.updateInterval.24"), "Every 24 hours");
  assert.equal(translate("zh-CN", "settings.updateInterval.24"), "每 24 小时");
});

test("catalog placeholders are identical in English and Chinese", () => {
  const placeholders = (text: string) => [...text.matchAll(/\{(\w+)\}/g)].map((m) => m[1]).sort();
  for (const key of Object.keys(messages.en) as MessageKey[]) {
    assert.deepEqual(placeholders(messages["zh-CN"][key]), placeholders(messages.en[key]), key);
  }
});

test("relative time and language-scoped dates differ between English and Chinese", () => {
  assert.equal(translate("en", "time.minutesAgo", { count: 5 }), "5m ago");
  assert.equal(translate("zh-CN", "time.minutesAgo", { count: 5 }), "5 分钟前");
  assert.equal(translate("zh-CN", "time.justNow"), "刚刚");
  assert.equal(translate("zh-CN", "time.yesterday"), "昨天");
});

test("the English source is nonempty and complete for every supported language", () => {
  for (const { id } of LANGUAGES) for (const key of Object.keys(messages.en) as MessageKey[]) {
    assert.ok(messages[id][key].length > 0, `${id}: ${key}`);
    assert.ok(translate(id, key).length > 0, `${id}: ${key}`);
  }
});
