export interface PlaylistRequestState {
  seq: number;
  loading: boolean;
  error: string;
}

export function beginPlaylistRequest(state: PlaylistRequestState): number {
  state.seq++;
  state.loading = true;
  state.error = "";
  return state.seq;
}

export function finishPlaylistRequest(state: PlaylistRequestState, seq: number, result: PromiseRejectedResult): undefined;
export function finishPlaylistRequest<T>(state: PlaylistRequestState, seq: number, result: PromiseFulfilledResult<T>): T | undefined;
export function finishPlaylistRequest<T>(state: PlaylistRequestState, seq: number, result: PromiseSettledResult<T>): T | undefined;
export function finishPlaylistRequest<T>(state: PlaylistRequestState, seq: number, result: PromiseSettledResult<T>): T | undefined {
  if (seq !== state.seq) return undefined;
  state.loading = false;
  if (result.status === "fulfilled") {
    state.error = "";
    return result.value;
  }
  state.error = String(result.reason);
  return undefined;
}

export function cancelPlaylistRequest(state: PlaylistRequestState, dialogOpen = false): void {
  // A queued close event may arrive after another probe reopened the dialog.
  if (dialogOpen) return;
  state.seq++;
  state.loading = false;
}
