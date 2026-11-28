import assert from "node:assert/strict";
import test from "node:test";
import { DEFAULT_LANGUAGE, LANGUAGES, normalizeLanguage, translate, messages, draftLanguage, unchangedDraft, type MessageKey } from "./i18n.js";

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

test("the English source is nonempty and complete for every supported language", () => {
  for (const { id } of LANGUAGES) for (const key of Object.keys(messages.en) as MessageKey[]) {
    assert.ok(messages[id][key].length > 0, `${id}: ${key}`);
    assert.ok(translate(id, key).length > 0, `${id}: ${key}`);
  }
});
