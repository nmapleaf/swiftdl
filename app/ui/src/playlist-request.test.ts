import assert from "node:assert/strict";
import test from "node:test";
import { beginPlaylistRequest, finishPlaylistRequest, cancelPlaylistRequest } from "./playlist-request.js";

type Playlist = { title: string; entries: string[] };
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

// The same coordinator used by openPlaylist: completion order must not decide
// which request owns the shared title, rows, loading state or error.
async function load(state: { seq: number; loading: boolean; error: string }, promise: Promise<Playlist>, apply: (info: Playlist) => void): Promise<void> {
  const seq = beginPlaylistRequest(state);
  const info = await promise.then(
    (value) => finishPlaylistRequest<Playlist>(state, seq, { status: "fulfilled", value }),
    (reason) => finishPlaylistRequest<Playlist>(state, seq, { status: "rejected", reason }),
  );
  if (info) apply(info);
}

test("an older failed playlist probe cannot overwrite a newer successful one", async () => {
  const state = { seq: 0, loading: false, error: "" };
  let visible = { title: "", entries: [] as string[] };
  const a = deferred<Playlist>(), b = deferred<Playlist>();
  const first = load(state, a.promise, (info) => { visible = info; });
  const second = load(state, b.promise, (info) => { visible = info; });
  b.resolve({ title: "B", entries: ["B video"] });
  await second;
  a.reject("A failed");
  await first;
  assert.deepEqual(visible, { title: "B", entries: ["B video"] });
  assert.equal(state.error, "");
  assert.equal(state.loading, false);
});

test("a late close event cannot cancel a probe after the dialog reopened", async () => {
  const state = { seq: 0, loading: false, error: "" };
  const a = deferred<Playlist>(), b = deferred<Playlist>();
  let title = "";
  const first = load(state, a.promise, (info) => { title = info.title; });
  // Real close handler: if (!dialog.open) cancelPlaylistRequest(state).
  const close = (open: boolean) => { if (!open) cancelPlaylistRequest(state); };
  close(false);
  const second = load(state, b.promise, (info) => { title = info.title; });
  close(true); // queued close from A; B has already reopened the dialog.
  b.resolve({ title: "B", entries: ["B video"] });
  await second;
  assert.equal(title, "B");
  a.reject("A failed");
  await first;
});

test("Escape/close invalidates a pending probe and its late success", async () => {
  const state = { seq: 0, loading: false, error: "" };
  let applied = false;
  const a = deferred<Playlist>();
  const pending = load(state, a.promise, () => { applied = true; });
  cancelPlaylistRequest(state);
  assert.equal(state.loading, false);
  a.resolve({ title: "late A", entries: ["hidden result"] });
  await pending;
  assert.equal(applied, false);
  assert.equal(state.error, "");
});
