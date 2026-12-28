import { strict as assert } from "node:assert";
import { test } from "node:test";
import {
  bindDialogBackdropClose, formatVersionTransition, getUpdatePercent, isActionableUpdateState,
} from "../src/kit/panel.ts";

test("the update control reflects progress, actionable errors and pending restart", () => {
  assert.equal(formatVersionTransition("v0.1.31", "0.1.32"), "v0.1.31 → v0.1.32");
  assert.equal(getUpdatePercent({ status: "downloading", downloaded: 123, total: 400, speed_bps: 1024 }), 31);
  assert.equal(getUpdatePercent({ status: "downloading", downloaded: 123, total: null }), null);
  assert.equal(isActionableUpdateState({ status: "error", stage: "download" }), true);
  assert.equal(isActionableUpdateState({ status: "restart_required" }), true);
  assert.equal(getUpdatePercent({ status: "restart_required" }), 100);
});

test("installation prevents Escape and backdrop dismissal until handoff", () => {
  const dialog = new EventTarget();
  let closed = false;
  dialog.close = () => { closed = true; };
  let status = "installing";
  const unbind = bindDialogBackdropClose(dialog, () => status !== "installing");
  const escape = () => dialog.dispatchEvent(new Event("cancel", { cancelable: true }));
  assert.equal(escape(), false);
  dialog.dispatchEvent(new Event("click"));
  assert.equal(closed, false);
  status = "restart_required";
  assert.equal(escape(), true);
  dialog.dispatchEvent(new Event("click"));
  assert.equal(closed, true);
  unbind();
});
