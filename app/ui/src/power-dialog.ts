/** Pure state machine for the power countdown dialog and its cancel flow. */

export type PowerCountdown = { action: "sleep" | "shutdown"; left: number };
export type PowerEvent = { id: number; countdown: PowerCountdown | null };
export type ActivePowerCountdown = PowerCountdown & { id: number };

export interface PowerState {
  active: ActivePowerCountdown | null;
  maxEndedId: number;
  cancellingId: number | null;
}

export interface PowerUpdate {
  close: boolean;
  open: boolean;
  render: boolean;
  cancelDisabled: boolean | null;
  toast: "cancelled" | "failed" | null;
}

export function createPowerState(): PowerState {
  return { active: null, maxEndedId: 0, cancellingId: null };
}

const idle = (): PowerUpdate => ({
  close: false,
  open: false,
  render: false,
  cancelDisabled: null,
  toast: null,
});

export function applyPowerEvent(state: PowerState, ev: PowerEvent): PowerUpdate {
  if (ev.countdown === null) {
    state.maxEndedId = Math.max(state.maxEndedId, ev.id);
    const endedCurrent = state.active?.id === ev.id;
    if (endedCurrent) state.active = null;
    const wasCancelling = state.cancellingId === ev.id;
    if (wasCancelling) state.cancellingId = null;
    return {
      close: endedCurrent,
      open: false,
      render: false,
      cancelDisabled: wasCancelling ? false : null,
      toast: null,
    };
  }
  if (ev.id <= state.maxEndedId) return idle();
  if (state.active && ev.id < state.active.id) return idle();
  if (state.active && state.active.id === ev.id && ev.countdown.left >= state.active.left) {
    return idle();
  }
  state.active = { id: ev.id, ...ev.countdown };
  return {
    close: false,
    open: true,
    render: true,
    cancelDisabled: state.cancellingId === ev.id ? true : false,
    toast: null,
  };
}

export function beginPowerCancel(state: PowerState): number | null {
  const id = state.active?.id;
  if (!id || state.cancellingId === id) return null;
  state.cancellingId = id;
  return id;
}

export function finishPowerCancel(
  state: PowerState,
  id: number,
  outcome: { ok: true; cancelled: boolean } | { ok: false },
): PowerUpdate {
  const current = state.cancellingId === id;
  if (current) state.cancellingId = null;
  if (!outcome.ok) {
    return {
      close: false,
      open: false,
      render: false,
      cancelDisabled: current ? false : null,
      toast: state.active?.id === id ? "failed" : null,
    };
  }
  state.maxEndedId = Math.max(state.maxEndedId, id);
  const endedCurrent = state.active?.id === id;
  if (endedCurrent) state.active = null;
  const superseded =
    (state.active !== null && state.active.id !== id) || id < state.maxEndedId;
  return {
    close: endedCurrent,
    open: false,
    render: false,
    cancelDisabled: current ? false : null,
    toast: outcome.cancelled && !superseded ? "cancelled" : null,
  };
}

export async function requestPowerCancel(
  state: PowerState,
  cancel: (id: number) => Promise<boolean>,
  apply: (update: PowerUpdate) => void,
): Promise<void> {
  const id = beginPowerCancel(state);
  if (id === null) return;
  apply({
    close: false,
    open: false,
    render: false,
    cancelDisabled: true,
    toast: null,
  });
  let outcome: { ok: true; cancelled: boolean } | { ok: false };
  try {
    outcome = { ok: true, cancelled: await cancel(id) };
  } catch {
    outcome = { ok: false };
  }
  apply(finishPowerCancel(state, id, outcome));
}
