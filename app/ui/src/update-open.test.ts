import assert from "node:assert/strict";
import test from "node:test";
import { openUpdatePage } from "./update-open.js";
import { MAX_FIT_RETRIES, UPDATE_INTERVALS, acceptUpdateSnapshot, beginFitAttempt, computeDownloadWindowBounds, deriveSettingsUpdate, drainPendingUpdate, failFitAttempt, fitCacheMatches, fitResponseIsCurrent, installBusy, normalizeUpdateInterval, phaseAfterPendingUpdate, createRoomRefitBudget, enterRoomRefitRound, planRoomRefit, resetRoomRefitBudget, screenHeightChanged, shouldRefreshRoomAfterMove, shouldRefitAfterRoom, stashUpdateSnapshot, succeedFitAttempt, updateSettingsDraft, type FitRetryState, type UpdatePhase } from "./update-state.js";

test("a failed release-page open clears its error after a successful retry", async () => {
  let error = "";
  let clears = 0;
  const clearError = () => { error = ""; clears++; };
  const showError = (message: string) => { error = message; };

  await openUpdatePage(() => Promise.reject("no browser"), () => true, clearError, showError);
  assert.equal(error, "no browser");
  assert.equal(clears, 0);

  await openUpdatePage(() => Promise.resolve(), () => true, clearError, showError);
  assert.equal(error, "");
  assert.equal(clears, 1);
});

test("a stale release-page reply cannot alter a newer operation", async () => {
  let error = "new operation";
  let clears = 0;
  const clearError = () => { error = ""; clears++; };
  const showError = (message: string) => { error = message; };

  await openUpdatePage(() => Promise.reject("old failure"), () => false, clearError, showError);
  await openUpdatePage(() => Promise.resolve(), () => false, clearError, showError);
  assert.equal(error, "new operation");
  assert.equal(clears, 0);
});

test("update check interval normalizes to the supported hours", () => {
  assert.deepEqual([...UPDATE_INTERVALS], [1, 6, 12, 24]);
  assert.equal(normalizeUpdateInterval(1), 1);
  assert.equal(normalizeUpdateInterval(6), 6);
  assert.equal(normalizeUpdateInterval(24), 24);
  assert.equal(normalizeUpdateInterval(12), 12);
  assert.equal(normalizeUpdateInterval(undefined), 12);
  assert.equal(normalizeUpdateInterval(3), 12);
});

test("update settings row derives its status, action and busy state", () => {
  const base = { update: null, skippedVersion: "", phase: { kind: "idle" } as UpdatePhase, check: { kind: "idle" } as const, currentVersion: "0.6.8" };
  assert.deepEqual(deriveSettingsUpdate(base), {
    status: { kind: "current", version: "0.6.8" }, action: "check", showUpdate: false, disabled: false,
  });
  assert.equal(installBusy({ kind: "downloading", downloaded: 0, total: 1 }), true);
  assert.equal(installBusy({ kind: "error", message: "failed" }), false);

  const available = { ...base, update: { version: "99.0.0", canInstall: true } };
  assert.deepEqual(deriveSettingsUpdate(available), {
    status: { kind: "available", version: "99.0.0" }, action: "install", showUpdate: true, disabled: false,
  });
  assert.equal(deriveSettingsUpdate({ ...available, update: { version: "99.0.0", canInstall: false } }).action, "get");

  const skipped = deriveSettingsUpdate({ ...available, skippedVersion: "99.0.0" });
  assert.equal(skipped.status.kind, "skipped");
  assert.equal(skipped.action, "check");
  assert.equal(skipped.showUpdate, false);

  const downloading = deriveSettingsUpdate({ ...available, phase: { kind: "downloading", downloaded: 1, total: 10 } });
  assert.equal(downloading.status.kind, "phase");
  assert.equal(downloading.disabled, true);
  assert.equal(downloading.showUpdate, false);

  const failed = deriveSettingsUpdate({ ...available, phase: { kind: "error", message: "bad digest" } });
  assert.equal(failed.status.kind, "error");
  assert.equal(failed.action, "retry");
  assert.equal(failed.showUpdate, true);

  const upToDate = deriveSettingsUpdate({ ...base, check: { kind: "upToDate" } });
  assert.equal(upToDate.status.kind, "upToDate");
  const checkFailed = deriveSettingsUpdate({ ...base, check: { kind: "error", error: "offline" } });
  assert.equal(checkFailed.status.kind, "checkFailed");
  assert.equal(checkFailed.action, "check");
  const checking = deriveSettingsUpdate({ ...available, check: { kind: "checking" } });
  assert.equal(checking.status.kind, "checking");
  assert.equal(checking.disabled, true);
});

test("background settings events keep untouched update drafts and discard edits", () => {
  const previous = { autoCheckUpdates: true, updateIntervalHours: 12 };
  const incoming = { autoCheckUpdates: false, updateIntervalHours: 24 };
  assert.deepEqual(updateSettingsDraft(previous, previous, incoming, true), { autoCheckUpdates: false, updateIntervalHours: 24 });
  assert.deepEqual(updateSettingsDraft(previous, incoming, previous, true), { autoCheckUpdates: false, updateIntervalHours: 24 });
  assert.deepEqual(updateSettingsDraft(previous, previous, incoming, false), { autoCheckUpdates: true, updateIntervalHours: 12 });
  assert.deepEqual(updateSettingsDraft(previous, { autoCheckUpdates: false, updateIntervalHours: 12 }, { autoCheckUpdates: true, updateIntervalHours: 24 }, true), { autoCheckUpdates: false, updateIntervalHours: 24 });
  assert.deepEqual(updateSettingsDraft({ autoCheckUpdates: false, updateIntervalHours: 3 }, { autoCheckUpdates: false, updateIntervalHours: 3 }, incoming, true), { autoCheckUpdates: false, updateIntervalHours: 24 });
});

test("update snapshots ignore stale seq values and flag exact repeats", () => {
  const currentUpdate = { version: "99.0.0", canInstall: true };
  const stale = acceptUpdateSnapshot(5, currentUpdate, { seq: 4, update: { version: "98.0.0", canInstall: true } });
  assert.equal(stale.accepted, false);
  assert.equal(stale.seq, 5);
  assert.equal(stale.update, currentUpdate);

  const newer = acceptUpdateSnapshot(5, currentUpdate, { seq: 6, update: { version: "100.0.0", canInstall: true } });
  assert.equal(newer.accepted, true);
  assert.equal(newer.seq, 6);
  assert.equal(newer.update?.version, "100.0.0");
  assert.equal(newer.duplicate, false);

  const repeated = acceptUpdateSnapshot(6, newer.update, { seq: 6, update: { version: "100.0.0", canInstall: true } });
  assert.equal(repeated.accepted, true);
  assert.equal(repeated.duplicate, true);

  const initial = acceptUpdateSnapshot(0, null, { seq: 0, update: null });
  assert.equal(initial.accepted, true);
  assert.equal(initial.duplicate, false);

  const sameSeqNewVersion = acceptUpdateSnapshot(6, newer.update, { seq: 6, update: { version: "101.0.0", canInstall: true } });
  assert.equal(sameSeqNewVersion.accepted, true);
  assert.equal(sameSeqNewVersion.duplicate, false);
});

test("skipping disables the settings button and invalidates in-flight page opens", async () => {
  const base = {
    update: { version: "99.0.0", canInstall: true },
    skippedVersion: "",
    phase: { kind: "idle" } as UpdatePhase,
    check: { kind: "idle" } as const,
    currentVersion: "0.6.8",
  };
  const view = deriveSettingsUpdate({ ...base, skipping: true });
  assert.equal(view.disabled, true);
  assert.equal(view.showUpdate, false);

  let updateAttempt = 3;
  const attempt = updateAttempt;
  const attemptedVersion = "99.0.0";
  let error = "";
  let clears = 0;
  let rejectOpen!: (reason: string) => void;
  const opening = openUpdatePage(
    () => new Promise<void>((_, reject) => { rejectOpen = reject; }),
    () => attempt === updateAttempt && base.update.version === attemptedVersion,
    () => { error = ""; clears++; },
    (message) => { error = message; },
  );
  // Starting a skip bumps updateAttempt while the release-page call is in flight.
  updateAttempt += 1;
  rejectOpen("old browser failure");
  await opening;
  assert.equal(error, "");
  assert.equal(clears, 0);
});

test("fit window responses are sequenced and DPI-aware", () => {
  assert.equal(fitResponseIsCurrent(4, 4), true);
  assert.equal(fitResponseIsCurrent(3, 4), false);
  assert.equal(fitCacheMatches(null, { height: 400, ratio: 1 }), false);
  assert.equal(fitCacheMatches({ height: 400, ratio: 1 }, { height: 400, ratio: 1 }), true);
  assert.equal(fitCacheMatches({ height: 400, ratio: 1 }, { height: 400, ratio: 1.5 }), false);
  assert.equal(fitCacheMatches({ height: 400, ratio: 1 }, { height: 420, ratio: 1 }), false);
});

test("update snapshots received during install are stashed and drained by seq", () => {
  const a = { version: "99.0.0", canInstall: true };
  const b = { version: "100.0.0", canInstall: true };
  let pending = stashUpdateSnapshot(null, { seq: 3, update: a });
  assert.equal(pending.seq, 3);
  pending = stashUpdateSnapshot(pending, { seq: 2, update: a });
  assert.equal(pending.seq, 3);
  pending = stashUpdateSnapshot(pending, { seq: 5, update: b });
  assert.equal(pending.seq, 5);
  assert.equal(pending.update?.version, "100.0.0");

  assert.equal(drainPendingUpdate(6, b, pending).accepted, false);
  const failed: UpdatePhase = { kind: "error", message: "install failed" };
  const sameVersion = drainPendingUpdate(3, a, { seq: 5, update: a });
  assert.equal(sameVersion.accepted, true);
  assert.equal(sameVersion.versionChanged, false);
  assert.equal(sameVersion.update?.version, "99.0.0");
  assert.equal(phaseAfterPendingUpdate(failed, sameVersion).kind, "error");
  const newVersion = drainPendingUpdate(3, a, pending);
  assert.equal(newVersion.accepted, true);
  assert.equal(newVersion.seq, 5);
  assert.equal(newVersion.versionChanged, true);
  assert.equal(newVersion.update?.version, "100.0.0");
  assert.equal(phaseAfterPendingUpdate(failed, newVersion).kind, "idle");
});

test("fit window refits only when room changes require it", () => {
  assert.equal(shouldRefitAfterRoom(468, 780, 468, 650), true, "larger room expands previously capped content");
  assert.equal(shouldRefitAfterRoom(468, 780, 468, 400), false, "larger room does not stretch uncapped content");
  assert.equal(shouldRefitAfterRoom(780, 268, 780, 780), true, "smaller room shrinks below the sent height");
  assert.equal(shouldRefitAfterRoom(780, 700, 600, 600), false, "smaller cap still above the sent height needs no refit");
  assert.equal(shouldRefitAfterRoom(468, 468, 468, 900), false, "unchanged cap never loops");
});

test("onMoved and screenHeight triggers refresh room only when needed", () => {
  assert.equal(screenHeightChanged(null, 720), false, "first observation already starts from room=Infinity");
  assert.equal(screenHeightChanged(720, 720), false, "same monitor work height keeps room");
  assert.equal(screenHeightChanged(720, 1080), true, "moving to a larger monitor resets cached room");
  assert.equal(screenHeightChanged(1080, 720), true, "moving to a smaller monitor resets cached room");

  assert.equal(shouldRefreshRoomAfterMove(720, 720, Infinity), false, "same unconstrained screen needs no extra fit");
  assert.equal(shouldRefreshRoomAfterMove(720, 720, 500), true, "finite room from previous monitor is re-queried");
  assert.equal(shouldRefreshRoomAfterMove(720, 1080, Infinity), true, "work-area height change refreshes even when room is Infinity");
});

test("room compensation budget survives retries and observer echoes and converges once", () => {
  const measured = 650;
  let budget = enterRoomRefitRound(createRoomRefitBudget(), measured);

  // Initial pass at height 780 gets a smaller room (cap 468): spends the single slot.
  const initialPlan = planRoomRefit(budget, 780, 468, 780, measured, true);
  assert.equal(initialPlan.schedule, true);
  budget = initialPlan.budget;
  assert.equal(budget.refits, 1);
  assert.equal(budget.ownResizePending, true);

  // ResizeObserver echo of our own maxHeight write (even if measured shifted slightly) does not reset budget.
  budget = enterRoomRefitRound(budget, measured + 4, { fromObserver: true });
  assert.equal(budget.refits, 1);
  assert.equal(budget.ownResizePending, false);

  // Scheduled compensation call enters; its invoke fails and a retry runs.
  budget = enterRoomRefitRound(budget, measured);
  budget = enterRoomRefitRound(budget, measured, { retrying: true });
  assert.equal(budget.refits, 1, "failure retries never refill compensation budget");

  // Retry succeeds with room flipped back to a larger cap: budget already spent, so stop.
  const oscillating = planRoomRefit(budget, 468, 780, 468, measured, true);
  assert.equal(oscillating.schedule, false, "alternating room after retry does not schedule another compensation");
  budget = oscillating.budget;

  // Further observer echoes at the same measured height also leave it spent.
  budget = enterRoomRefitRound(budget, measured, { fromObserver: true });
  assert.equal(planRoomRefit(budget, 780, 468, 780, measured, true).schedule, false);

  // External causes reset the budget again: real measured content change or focus/move reset.
  const afterContent = enterRoomRefitRound(budget, measured + 120, { fromObserver: true });
  assert.equal(afterContent.refits, 0, "genuine measured content change opens a new round");
  assert.equal(planRoomRefit(afterContent, 780, 468, 780, measured + 120, true).schedule, true);
  assert.equal(resetRoomRefitBudget().refits, 0, "focus or onMoved reset opens a new round");
});

test("download window bounds never exceed the reported room", () => {
  const bounds = computeDownloadWindowBounds(720, 180, 36);
  assert.equal(bounds.maxWindow, 180);
  assert.equal(bounds.maxView, 112);
  assert.ok(32 + 36 + bounds.maxView <= 180);
  const normal = computeDownloadWindowBounds(1080, Infinity, 36);
  assert.equal(normal.maxWindow, 780);
  assert.equal(normal.maxView, 780 - 32 - 36);
});

test("fit retries are tracked per height and ratio without exceeding the cap", () => {
  const key = { height: 400, ratio: 1 };
  let state: FitRetryState = { failedKey: null, retries: 0, pending: false };
  const first = beginFitAttempt(state, key, false);
  assert.equal(first.skip, false);
  state = first.state;
  const initialFailure = failFitAttempt(state, key, MAX_FIT_RETRIES);
  assert.equal(initialFailure.schedule, true);
  assert.equal(initialFailure.state.retries, 1);
  state = initialFailure.state;
  let scheduled = 1;

  for (let i = 0; i < 10; i++) {
    // Forced fit(true) while the same key already has a pending retry merges in.
    const forced = beginFitAttempt({ ...state, pending: true }, key, false);
    assert.equal(forced.skip, true);
    assert.equal(forced.state.retries, state.retries);
    assert.equal(forced.state.pending, true);
    // The pending retry fires and its request fails again.
    const retry = beginFitAttempt({ ...state, pending: false }, key, true);
    assert.equal(retry.skip, false);
    state = retry.state;
    const failed = failFitAttempt(state, key, MAX_FIT_RETRIES);
    state = failed.state;
    if (!failed.schedule) break;
    scheduled++;
  }
  assert.equal(scheduled, MAX_FIT_RETRIES);
  assert.equal(state.retries, MAX_FIT_RETRIES);

  const capped = beginFitAttempt({ ...state, pending: false }, key, false);
  assert.equal(capped.skip, true);
  assert.equal(capped.state.retries, MAX_FIT_RETRIES);

  const newHeight = beginFitAttempt(state, { height: 401, ratio: 1 }, false);
  assert.equal(newHeight.skip, false);
  assert.equal(newHeight.state.retries, 0);
  assert.equal(newHeight.state.failedKey, null);
  const newRatio = beginFitAttempt(state, { height: 400, ratio: 2 }, false);
  assert.equal(newRatio.skip, false);
  assert.equal(newRatio.state.retries, 0);

  const reset = succeedFitAttempt();
  assert.equal(reset.retries, 0);
  assert.equal(reset.failedKey, null);
  assert.equal(reset.pending, false);
  const afterSuccess = beginFitAttempt(reset, key, false);
  assert.equal(afterSuccess.skip, false);
  assert.equal(afterSuccess.state.retries, 0);
});
