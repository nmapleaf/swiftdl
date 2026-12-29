// Pure update state used by the main window and its unit tests.

export type UpdateInterval = 1 | 6 | 12 | 24;
export const UPDATE_INTERVALS: readonly UpdateInterval[] = [1, 6, 12, 24];

export function normalizeUpdateInterval(value: unknown): UpdateInterval {
  return value === 1 || value === 6 || value === 12 || value === 24 ? value : 12;
}

export type UpdatePhase =
  | { kind: "idle" }
  | { kind: "downloading"; downloaded: number; total: number | null }
  | { kind: "verifying" }
  | { kind: "starting" }
  | { kind: "error"; message: string };

export type UpdateCheck =
  | { kind: "idle" }
  | { kind: "checking" }
  | { kind: "upToDate" }
  | { kind: "error"; error: string };

export function installBusy(phase: UpdatePhase): boolean {
  return phase.kind === "downloading" || phase.kind === "verifying" || phase.kind === "starting";
}

export interface UpdateSnapshotLike<T extends { version: string } = { version: string }> {
  seq: number;
  update: T | null;
}

export interface AcceptUpdateSnapshotResult<T extends { version: string }> {
  accepted: boolean;
  seq: number;
  update: T | null;
  /** The same newer snapshot repeated; callers keep existing error state. */
  duplicate: boolean;
}

/** Monotonic update snapshot filter shared by events and command replies. */
export function acceptUpdateSnapshot<T extends { version: string }>(
  currentSeq: number,
  currentUpdate: T | null,
  incoming: UpdateSnapshotLike<T>,
): AcceptUpdateSnapshotResult<T> {
  if (incoming.seq < currentSeq) {
    return { accepted: false, seq: currentSeq, update: currentUpdate, duplicate: false };
  }
  const duplicate = currentSeq > 0
    && incoming.seq === currentSeq
    && incoming.update?.version === currentUpdate?.version;
  return { accepted: true, seq: incoming.seq, update: incoming.update, duplicate };
}

/** Keeps the larger-seq snapshot broadcast while an install is in flight. */
export function stashUpdateSnapshot<T extends { version: string }>(
  pending: UpdateSnapshotLike<T> | null,
  incoming: UpdateSnapshotLike<T>,
): UpdateSnapshotLike<T> {
  return !pending || incoming.seq > pending.seq ? incoming : pending;
}

export interface DrainPendingUpdateResult<T extends { version: string }> {
  accepted: boolean;
  seq: number;
  update: T | null;
  versionChanged: boolean;
  duplicate: boolean;
}

/** Applies a stashed snapshot only when it is not older than the current one. */
export function drainPendingUpdate<T extends { version: string }>(
  currentSeq: number,
  currentUpdate: T | null,
  pending: UpdateSnapshotLike<T> | null,
): DrainPendingUpdateResult<T> {
  if (!pending || pending.seq < currentSeq) {
    return { accepted: false, seq: currentSeq, update: currentUpdate, versionChanged: false, duplicate: false };
  }
  const result = acceptUpdateSnapshot(currentSeq, currentUpdate, pending);
  return {
    accepted: result.accepted,
    seq: result.seq,
    update: result.update,
    versionChanged: pending.update?.version !== currentUpdate?.version,
    duplicate: result.duplicate,
  };
}

/** A pending version change clears a failed install's error; the same version keeps it. */
export function phaseAfterPendingUpdate<T extends { version: string }>(
  phase: UpdatePhase,
  result: DrainPendingUpdateResult<T>,
): UpdatePhase {
  return result.accepted && result.versionChanged && phase.kind === "error" ? { kind: "idle" } : phase;
}

export type SettingsUpdateStatus =
  | { kind: "current"; version: string }
  | { kind: "checking" }
  | { kind: "upToDate" }
  | { kind: "skipped"; version: string }
  | { kind: "available"; version: string }
  | { kind: "checkFailed"; error: string }
  | { kind: "phase"; phase: "downloading" | "verifying" | "starting"; version: string | null }
  | { kind: "error"; error: string; version: string | null };

export type SettingsUpdateAction = "check" | "install" | "get" | "retry";

export interface SettingsUpdateInput {
  update: { version: string; canInstall: boolean } | null;
  skippedVersion: string;
  phase: UpdatePhase;
  check: UpdateCheck;
  currentVersion: string;
  skipping?: boolean;
}

export interface SettingsUpdateView {
  status: SettingsUpdateStatus;
  action: SettingsUpdateAction;
  /** The row button starts the available update instead of checking again. */
  showUpdate: boolean;
  disabled: boolean;
}

export function deriveSettingsUpdate(input: SettingsUpdateInput): SettingsUpdateView {
  const view = deriveSettingsUpdateBase(input);
  return input.skipping ? { ...view, showUpdate: false, disabled: true } : view;
}

function deriveSettingsUpdateBase(input: SettingsUpdateInput): SettingsUpdateView {
  const busy = installBusy(input.phase);
  const available = input.update && input.update.version !== input.skippedVersion ? input.update : null;
  const installAction: SettingsUpdateAction = available
    ? (available.canInstall ? "install" : "get")
    : "check";
  if (busy) {
    return {
      status: {
        kind: "phase",
        phase: input.phase.kind as "downloading" | "verifying" | "starting",
        version: input.update?.version ?? null,
      },
      action: installAction,
      showUpdate: false,
      disabled: true,
    };
  }
  if (input.phase.kind === "error") {
    return {
      status: { kind: "error", error: input.phase.message, version: input.update?.version ?? null },
      action: available ? "retry" : "check",
      showUpdate: !!available,
      disabled: false,
    };
  }
  if (input.check.kind === "checking") {
    return { status: { kind: "checking" }, action: "check", showUpdate: false, disabled: true };
  }
  if (input.check.kind === "error") {
    return {
      status: { kind: "checkFailed", error: input.check.error },
      action: installAction,
      showUpdate: !!available,
      disabled: false,
    };
  }
  if (input.update && input.skippedVersion && input.update.version === input.skippedVersion) {
    return { status: { kind: "skipped", version: input.update.version }, action: "check", showUpdate: false, disabled: false };
  }
  if (available) {
    return { status: { kind: "available", version: available.version }, action: installAction, showUpdate: true, disabled: false };
  }
  if (input.check.kind === "upToDate") {
    return { status: { kind: "upToDate" }, action: "check", showUpdate: false, disabled: false };
  }
  return { status: { kind: "current", version: input.currentVersion }, action: "check", showUpdate: false, disabled: false };
}

export interface UpdateSettingsDraft {
  autoCheckUpdates: boolean;
  updateIntervalHours: number;
}

/**
 * Keeps an open Settings draft intact while background settings events arrive.
 * Untouched fields follow the incoming settings, matching unchangedDraft.
 */
export function updateSettingsDraft(
  previous: UpdateSettingsDraft,
  current: UpdateSettingsDraft,
  incoming: UpdateSettingsDraft,
  dialogOpen: boolean,
): { autoCheckUpdates: boolean; updateIntervalHours: UpdateInterval } {
  const prev = { autoCheckUpdates: previous.autoCheckUpdates !== false, updateIntervalHours: normalizeUpdateInterval(previous.updateIntervalHours) };
  const cur = { autoCheckUpdates: current.autoCheckUpdates !== false, updateIntervalHours: normalizeUpdateInterval(current.updateIntervalHours) };
  const inc = { autoCheckUpdates: incoming.autoCheckUpdates !== false, updateIntervalHours: normalizeUpdateInterval(incoming.updateIntervalHours) };
  const pick = <T>(fromPrev: T, fromCurrent: T, fromIncoming: T): T =>
    dialogOpen && fromCurrent === fromPrev ? fromIncoming : fromCurrent;
  return {
    autoCheckUpdates: pick(prev.autoCheckUpdates, cur.autoCheckUpdates, inc.autoCheckUpdates),
    updateIntervalHours: normalizeUpdateInterval(pick(prev.updateIntervalHours, cur.updateIntervalHours, inc.updateIntervalHours)),
  };
}

export const MAX_FIT_RETRIES = 5;

export interface FitCacheKey {
  height: number;
  ratio: number;
}

export function fitCacheMatches(previous: FitCacheKey | null, next: FitCacheKey): boolean {
  return previous !== null && previous.height === next.height && previous.ratio === next.ratio;
}

export function fitResponseIsCurrent(seq: number, currentSeq: number): boolean {
  return seq === currentSeq;
}

export interface DownloadWindowBounds {
  maxWindow: number;
  maxView: number;
}

/** Hard upper bounds for the download window at any display scale. */
export function computeDownloadWindowBounds(screenHeight: number, room: number, barHeight: number): DownloadWindowBounds {
  const screen = Number.isFinite(screenHeight) && screenHeight > 0 ? screenHeight : 812;
  const availableRoom = Number.isFinite(room) && room > 0 ? room : 812;
  const bar = Number.isFinite(barHeight) && barHeight > 0 ? barHeight : 0;
  const budget = Math.min(screen, availableRoom);
  const maxWindow = Math.min(780, budget > 272 ? Math.floor(budget - 32) : Math.max(120, Math.floor(budget)));
  const maxView = Math.max(48, maxWindow - 32 - bar);
  return { maxWindow, maxView };
}

/** Whether a changed work-area height invalidates the cached room and sent-height key. */
export function screenHeightChanged(previousScreenHeight: number | null, nextScreenHeight: number): boolean {
  return previousScreenHeight !== null && previousScreenHeight !== nextScreenHeight;
}

/** Whether a debounced window-move notification should re-query monitor room. */
export function shouldRefreshRoomAfterMove(
  previousScreenHeight: number | null,
  nextScreenHeight: number,
  room: number,
): boolean {
  return screenHeightChanged(previousScreenHeight, nextScreenHeight) || Number.isFinite(room);
}

/** Whether the room reported by fit_window needs a compensation pass. */
export function shouldRefitAfterRoom(
  previousMaxWindow: number,
  nextMaxWindow: number,
  height: number,
  measured: number,
  roomAdjusted = false,
): boolean {
  return !roomAdjusted
    && nextMaxWindow !== previousMaxWindow
    && (nextMaxWindow < height || (nextMaxWindow > previousMaxWindow && measured > height));
}

export const MAX_ROOM_REFITS = 1;

/** Persistent compensation budget shared across retries and ResizeObserver callbacks. */
export interface RoomRefitBudget {
  refits: number;
  lastMeasured: number | null;
  /** Set when compensation changes view.style.maxHeight; consumed by its observer echo. */
  ownResizePending: boolean;
}

export function createRoomRefitBudget(): RoomRefitBudget {
  return { refits: 0, lastMeasured: null, ownResizePending: false };
}

/** Opens a fresh round on external triggers (focus, cross-screen move, screen change). */
export function resetRoomRefitBudget(): RoomRefitBudget {
  return { refits: 0, lastMeasured: null, ownResizePending: false };
}

/**
 * Budget at fit entry: failure retries and the ResizeObserver echo of our own
 * maxHeight write never reset the budget; a real measured-height change outside
 * those does.
 */
export function enterRoomRefitRound(
  budget: RoomRefitBudget,
  measured: number,
  options: { retrying?: boolean; fromObserver?: boolean } = {},
): RoomRefitBudget {
  const ownEcho = !!options.fromObserver && budget.ownResizePending;
  const state = ownEcho ? { ...budget, ownResizePending: false } : budget;
  if (options.retrying || ownEcho) return state;
  if (state.lastMeasured !== null && state.lastMeasured !== measured) {
    return { ...state, refits: 0, lastMeasured: measured };
  }
  return { ...state, lastMeasured: measured };
}

export interface RoomRefitPlan {
  budget: RoomRefitBudget;
  schedule: boolean;
}

/** Consumes the single compensation slot when a fit_window reply warrants refitting. */
export function planRoomRefit(
  budget: RoomRefitBudget,
  previousMaxWindow: number,
  nextMaxWindow: number,
  height: number,
  measured: number,
  changesMaxHeight: boolean,
): RoomRefitPlan {
  if (budget.refits >= MAX_ROOM_REFITS
    || !shouldRefitAfterRoom(previousMaxWindow, nextMaxWindow, height, measured, false)) {
    return { budget, schedule: false };
  }
  return {
    budget: {
      ...budget,
      refits: budget.refits + 1,
      ownResizePending: budget.ownResizePending || changesMaxHeight,
    },
    schedule: true,
  };
}

export interface FitRetryState {
  failedKey: FitCacheKey | null;
  retries: number;
  pending: boolean;
}

export interface FitAttemptDecision {
  state: FitRetryState;
  /** Same failing key already has a retry pending or exhausted its cap. */
  skip: boolean;
}

/** Starts a fit request, resetting the streak only for a different key or after success. */
export function beginFitAttempt(
  state: FitRetryState,
  key: FitCacheKey,
  retrying: boolean,
  maxRetries = MAX_FIT_RETRIES,
): FitAttemptDecision {
  const sameFailed = state.failedKey !== null
    && state.failedKey.height === key.height
    && state.failedKey.ratio === key.ratio;
  if (sameFailed) {
    if (!retrying && (state.retries >= maxRetries || state.pending)) {
      return { state, skip: true };
    }
    return { state, skip: false };
  }
  return {
    state: { failedKey: null, retries: 0, pending: false },
    skip: false,
  };
}

export interface FitFailureDecision {
  state: FitRetryState;
  schedule: boolean;
  merged: boolean;
}

/** Records one failed request for its key and decides whether to schedule a retry. */
export function failFitAttempt(
  state: FitRetryState,
  key: FitCacheKey,
  maxRetries = MAX_FIT_RETRIES,
): FitFailureDecision {
  const merged = state.pending;
  if (state.retries >= maxRetries) {
    return { state: { failedKey: key, retries: state.retries, pending: false }, schedule: false, merged };
  }
  return {
    state: { failedKey: key, retries: state.retries + 1, pending: true },
    schedule: true,
    merged,
  };
}

export function succeedFitAttempt(): FitRetryState {
  return { failedKey: null, retries: 0, pending: false };
}
