import assert from "node:assert/strict";
import test from "node:test";
import { openUpdatePage } from "./update-open.js";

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
