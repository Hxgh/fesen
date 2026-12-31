import { createIconButton } from "../../../../packages/ui/icons.js";
import { closePopoverMenu } from "../../../../packages/ui/popover.js";
import { failure, getLocale, t } from "../i18n";
import {
  RELEASES_PAGE_URL,
  cancelUpdateDownload,
  checkForUpdates,
  confirmInstallUpdate,
  onUpdateState,
  openUpdateReleaseUrl,
  pauseUpdateDownload,
  startUpdateDownload,
} from "../app/updater";
import {
  UPDATE_RING_CIRCUMFERENCE,
  bindDialogBackdropClose,
  createAutoInstallTracker,
  describeUpdateTrigger,
  formatBytes,
  formatShortDate,
  formatUpdateProgress,
  formatUpdateTrustLine,
  formatVersionTransition,
  isActionableUpdateState,
  renderReleaseNotes,
  shouldAutoCloseUpdateModal,
} from "../kit/panel";
import { desktop, state } from "../model/state";
import type { UpdateState } from "../model/types";
import { button, el, notify } from "../ui/dom";

const updateDialog = document.querySelector<HTMLDialogElement>("#update-dialog")!;
const autoInstall = createAutoInstallTracker();

const SVG_NS = "http://www.w3.org/2000/svg";

function svgEl<K extends keyof SVGElementTagNameMap>(tag: K, attrs: Record<string, string>): SVGElementTagNameMap[K] {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, v);
  return node;
}

function buildUpdateTriggerNodes() {
  const glyph = svgEl("svg", {
    viewBox: "0 0 24 24",
    fill: "none",
    class: "icon",
    "stroke-linecap": "round",
    "stroke-linejoin": "round",
    "aria-hidden": "true",
  });
  glyph.append(
    svgEl("path", { d: "M12 17V3" }),
    svgEl("path", { d: "m6 11 6 6 6-6" }),
    svgEl("path", { d: "M19 21H5" }),
  );

  const ring = svgEl("svg", {
    viewBox: "0 0 24 24",
    fill: "none",
    class: "kit-update-ring",
    "aria-hidden": "true",
  });
  ring.setAttribute("hidden", "");
  const ringTrack = svgEl("circle", {
    cx: "12",
    cy: "12",
    r: "10.25",
    class: "upd-ring-track",
  });
  const ringProg = svgEl("circle", {
    cx: "12",
    cy: "12",
    r: "10.25",
    class: "upd-ring-prog",
    "stroke-dasharray": String(UPDATE_RING_CIRCUMFERENCE),
    "stroke-dashoffset": String(UPDATE_RING_CIRCUMFERENCE),
  });
  ring.append(ringTrack, ringProg);

  const dot = el("span", "upd-dot");
  dot.setAttribute("aria-hidden", "true");
  dot.hidden = true;

  return { glyph, ring, ringProg, dot };
}

const triggerNodes = buildUpdateTriggerNodes();
export const updateTrigger = document.createElement("button");
updateTrigger.type = "button";
updateTrigger.id = "update-btn";
updateTrigger.className = "icon-btn ghost lg update-trigger";
updateTrigger.setAttribute("aria-haspopup", "dialog");
updateTrigger.hidden = true;
updateTrigger.append(triggerNodes.glyph, triggerNodes.ring, triggerNodes.dot);

let renderedDialogKey = "";

function updateDialogProgressInPlace(u: UpdateState): boolean {
  if (u.status !== "downloading" && u.status !== "paused") return false;
  const fill = updateDialog.querySelector<HTMLElement>('[data-upd-fill="1"]');
  const bytesEl = updateDialog.querySelector<HTMLElement>('[data-upd-bytes="1"]');
  const speedEl = updateDialog.querySelector<HTMLElement>('[data-upd-speed="1"]');
  if (!fill || !bytesEl || !speedEl) return false;
  const prog = formatUpdateProgress(u);
  if (prog.percent !== null) {
    fill.classList.remove("indeterminate");
    fill.style.width = `${prog.percent}%`;
  } else {
    fill.style.width = "";
    fill.classList.toggle("indeterminate", u.status === "downloading");
  }
  bytesEl.textContent = [prog.percent !== null ? `${prog.percent}%` : "", prog.transferred].filter(Boolean).join(" · ");
  speedEl.textContent = prog.speed;
  return true;
}

function renderUpdateDialog(forceRebuild = false) {
  if (!updateDialog.open) return;
  const u = state.update;
  if (shouldAutoCloseUpdateModal(u)) {
    updateDialog.close();
    return;
  }
  const ver = "version" in u && u.version ? u.version : "";
  const stage = u.status === "error" ? u.stage : "";
  const key = `${getLocale()}:${u.status}:${ver}:${stage}:${"notes" in u ? (u.notes ?? "").length : 0}`;
  if (!forceRebuild && key === renderedDialogKey && updateDialogProgressInPlace(u)) {
    return;
  }
  renderedDialogKey = key;
  const cur = "current" in u && u.current ? u.current : state.appVersion;
  const busyInstalling = u.status === "installing";

  const titleKey = u.status === "available"
    ? "update_available_head"
    : u.status === "downloading"
      ? "update_downloading_head"
      : u.status === "paused"
        ? "update_paused_head"
        : u.status === "ready"
          ? "update_ready_head"
          : u.status === "installing"
            ? "update_installing_title"
            : u.status === "restart_required"
              ? "update_restart_required"
              : u.status === "error"
                ? "update_error_head"
                : "update_confirm_title";
  const title = el("h2", "", t(titleKey));
  title.id = "update-title";

  const versionText = formatVersionTransition(cur, ver);
  const titleRow = el(
    "div",
    "update-title-row",
    title,
    ...(versionText ? [el("span", "update-version-badge", versionText)] : []),
  );
  const sizeBytes = u.status === "ready" || (u.status === "available" && u.size) || (u.status === "error" && u.size)
    ? ("size" in u ? u.size : null)
    : (u.status === "downloading" || u.status === "paused") && u.total
      ? u.total
      : null;
  const metaParts = [
    "pub_date" in u && u.pub_date ? formatShortDate(u.pub_date) : "",
    formatBytes(sizeBytes),
    formatUpdateTrustLine({ license: "MIT", minisign: desktop ? "required" : "none", locale: getLocale() }),
  ].filter(Boolean);
  const metaEl = el("span", "update-meta", u.status === "available" || u.status === "ready" ? metaParts.join(" · ") : "");
  const head = el("div", "update-head", titleRow, metaEl);

  const closeBtn = createIconButton({
    icon: "close",
    title: t("close"),
    variant: "ghost",
    size: "md",
    onClick: () => { if (!busyInstalling) updateDialog.close(); },
  });
  closeBtn.hidden = busyInstalling;
  closeBtn.disabled = busyInstalling;
  const header = el("div", "dialog-header", head, closeBtn);

  const body = el("div", "dialog-body");

  if (u.status === "downloading" || u.status === "paused") {
    const prog = formatUpdateProgress(u);
    const barFill = el("div", "update-progress-fill");
    barFill.setAttribute("data-upd-fill", "1");
    if (prog.percent !== null) barFill.style.width = `${prog.percent}%`;
    else if (u.status === "downloading") barFill.classList.add("indeterminate");
    const bytesEl = el("span", "muted mono", [prog.percent !== null ? `${prog.percent}%` : "", prog.transferred].filter(Boolean).join(" · "));
    bytesEl.setAttribute("data-upd-bytes", "1");
    const speedEl = el("span", "muted mono", prog.speed);
    speedEl.setAttribute("data-upd-speed", "1");
    body.append(el(
      "div",
      "update-progress-box",
      el("div", "update-progress-meta", bytesEl, speedEl),
      el("div", "update-progress-track", barFill),
    ));
  }

  if (u.status === "installing") {
    const barFill = el("div", "update-progress-fill indeterminate");
    body.append(el("div", "update-progress-box", el("div", "update-progress-track", barFill)));
  }

  if (u.status === "restart_required") {
    body.append(el("div", "settings-note is-warn", t("update_restart_notice")));
  }

  if (u.status === "ready" || u.status === "installing") {
    const chips = !desktop
      ? [el("span", "impact-chip", t("impact_overwrite_install"))]
      : (state.status?.online || state.status?.running)
        ? [
          el("span", "impact-chip is-warn", t("impact_pause_conn")),
          el("span", "impact-chip", t("impact_auto_restart")),
        ]
        : [el("span", "impact-chip", t("impact_auto_restart"))];
    body.append(el("div", "impact-strip", ...chips));
  }

  if ("notes" in u && u.notes !== undefined && (u.status === "available" || u.status === "ready")) {
    const notes = el("div", "update-notes-body");
    renderReleaseNotes(notes, u.notes, t("update_empty_notes"));
    body.append(el(
      "div",
      "update-notes-panel",
      el("div", "field-label", t("update_notes")),
      notes,
    ));
  }

  if (u.status === "error") {
    if (u.message === "install_permission" && !desktop) {
      const step = (n: string, label: string) => el("span", "step-pill", el("span", "step-num", n), label);
      body.append(el(
        "div",
        "step-strip",
        step("1", t("step_sys_settings")),
        el("span", "flow-arrow", "→"),
        step("2", t("step_allow_install")),
        el("span", "flow-arrow", "→"),
        step("3", t("step_retry_install")),
      ));
    } else {
      const msg = failure(u.message);
      const alert = el("p", "feedback error", msg);
      alert.setAttribute("role", "alert");
      body.append(alert);
    }
  }

  const footer = el("div", "dialog-footer");
  const manual = u.status === "error" && u.message === "update_rollback_failed";
  const releaseUrl = manual ? u.release_url || RELEASES_PAGE_URL : ("release_url" in u && u.release_url) ? u.release_url : RELEASES_PAGE_URL;
  footer.append(button(t("about_open_github"), () => void openUpdateReleaseUrl(releaseUrl), "button leading"));

  if (u.status === "available") {
    const primaryLabel = desktop
      ? (getLocale() === "zh-CN" ? "立即更新并重启" : "Update & restart")
      : (getLocale() === "zh-CN" ? "立即下载并安装" : "Download & install");
    footer.append(
      button(t("update_later"), () => updateDialog.close(), "button"),
      button(primaryLabel, () => {
        autoInstall.arm();
        void startUpdateDownload();
      }, "button primary"),
    );
  } else if (u.status === "downloading") {
    footer.append(
      button(t("update_cancel_download"), () => {
        autoInstall.disarm();
        void cancelUpdateDownload();
      }, "button"),
      button(t("update_pause_download"), () => {
        autoInstall.disarm();
        void pauseUpdateDownload();
      }, "button"),
    );
  } else if (u.status === "paused") {
    footer.append(
      button(t("update_cancel_download"), () => {
        autoInstall.disarm();
        void cancelUpdateDownload();
      }, "button"),
      button(t("update_resume_download"), () => void startUpdateDownload(), "button primary"),
    );
  } else if (u.status === "ready") {
    footer.append(
      button(t("update_later"), () => updateDialog.close(), "button"),
      button(t(desktop ? "update_install_now" : "update_install_android"), () => void confirmInstallUpdate(), "button primary"),
    );
  } else if (u.status === "restart_required") {
    footer.append(button(t("close"), () => updateDialog.close(), "button primary"));
  } else if (u.status === "error") {
    footer.append(button(t("close"), () => updateDialog.close(), "button"));
    if (u.stage === "install" && u.version && !manual) {
      if (u.message === "update_verify_failed" || u.message === "update_not_ready") {
        footer.append(button(t("update_redownload"), () => void startUpdateDownload(), "button primary"));
      } else if (u.message === "install_permission" && !desktop) {
        footer.append(button(t("update_install_android"), () => void confirmInstallUpdate(), "button primary"));
      } else {
        footer.append(button(t("update_retry"), () => void confirmInstallUpdate(), "button primary"));
      }
    } else if (u.stage === "download" && u.version) {
      footer.append(button(t("update_retry"), () => void startUpdateDownload(), "button primary"));
    } else if (!manual) {
      footer.append(button(t("update_retry"), () => void checkForUpdates(false), "button primary"));
    }
  } else if (u.status !== "installing") {
    footer.append(button(t("close"), () => updateDialog.close(), "button"));
  }

  updateDialog.replaceChildren(header, body, footer);
}

export function openUpdateDialog() {
  if (!isActionableUpdateState(state.update)) return;
  closePopoverMenu();
  document.querySelector<HTMLDialogElement>("#settings-dialog[open]")?.close();
  updateDialog.tabIndex = -1;
  if (!updateDialog.open) {
    updateDialog.showModal();
    renderUpdateDialog(true);
    updateDialog.focus();
  } else {
    renderUpdateDialog(true);
  }
}

export function syncUpdateUi() {
  const u = state.update;
  const trig = describeUpdateTrigger(u);
  updateTrigger.hidden = !trig.visible;
  if (!trig.visible) {
    if (updateDialog.open && shouldAutoCloseUpdateModal(u)) updateDialog.close();
    return;
  }

  const ver = "version" in u && u.version ? u.version : "";
  triggerNodes.ring.toggleAttribute("hidden", !trig.showRing);
  if (trig.showRing) {
    triggerNodes.ringProg.setAttribute("stroke-dasharray", trig.ringDasharray);
    triggerNodes.ringProg.setAttribute("stroke-dashoffset", String(trig.ringOffset));
  }
  triggerNodes.dot.hidden = !trig.showDot;

  updateTrigger.classList.toggle("is-available", trig.tone === "available");
  updateTrigger.classList.toggle("is-downloading", trig.tone === "downloading");
  updateTrigger.classList.toggle("is-indeterminate", trig.tone === "downloading" && trig.spinning);
  updateTrigger.classList.toggle("is-paused", trig.tone === "paused");
  updateTrigger.classList.toggle("is-ready", trig.tone === "ready" || trig.tone === "restart_required");
  updateTrigger.classList.toggle("is-installing", trig.tone === "installing");
  updateTrigger.classList.toggle("is-error", trig.tone === "error");

  let ariaLabel = "";
  if (u.status === "available") {
    ariaLabel = t("update_available_title").replace("{ver}", ver);
  } else if (u.status === "downloading") {
    ariaLabel = t("update_downloading_title").replace("{ver}", ver);
  } else if (u.status === "paused") {
    ariaLabel = t("update_paused_title").replace("{ver}", ver);
  } else if (u.status === "ready") {
    ariaLabel = t("update_ready_title").replace("{ver}", ver);
  } else if (u.status === "installing") {
    ariaLabel = t("update_installing_title");
  } else if (u.status === "restart_required") {
    ariaLabel = t("update_restart_required");
  } else if (u.status === "error") {
    ariaLabel = failure(u.message);
  }
  updateTrigger.setAttribute("aria-label", ariaLabel);
  updateTrigger.title = ariaLabel;

  if (updateDialog.open) renderUpdateDialog();
}

export function buildSettingsUpdateControl(): {
  sub: string;
  badSub: boolean;
  control: HTMLButtonElement;
} {
  const u = state.update;
  const actionable = isActionableUpdateState(u);
  let statusText = "";
  let btnText = t("check_updates");
  let disabled = false;
  const runInlineCheck = () => {
    void checkForUpdates(false).then((next) => {
      if (isActionableUpdateState(next)) openUpdateDialog();
    });
  };
  let onClick: () => void = runInlineCheck;

  if (u.status === "checking") {
    statusText = t("checking_updates");
    btnText = t("checking_updates");
    disabled = true;
  } else if (u.status === "up_to_date") {
    statusText = t("up_to_date");
  } else if (u.status === "available") {
    statusText = t("update_available_title").replace("{ver}", u.version);
    btnText = t("update_details");
    onClick = openUpdateDialog;
  } else if (u.status === "downloading") {
    statusText = formatUpdateProgress(u).detail;
    btnText = t("update_details");
    onClick = openUpdateDialog;
  } else if (u.status === "paused") {
    statusText = formatUpdateProgress(u).detail;
    btnText = t("update_details");
    onClick = openUpdateDialog;
  } else if (u.status === "ready") {
    statusText = t("update_ready_title").replace("{ver}", u.version);
    btnText = t("update_details");
    onClick = openUpdateDialog;
  } else if (u.status === "installing") {
    statusText = t("update_installing_title");
    btnText = t("update_installing_title");
    disabled = true;
  } else if (u.status === "restart_required") {
    statusText = t("update_restart_required");
    btnText = t("update_details");
    onClick = openUpdateDialog;
  } else if (u.status === "error") {
    statusText = failure(u.message);
    if (actionable) {
      btnText = t("update_details");
      onClick = openUpdateDialog;
    } else {
      btnText = t("update_retry");
      onClick = runInlineCheck;
    }
  }

  const control = button(btnText, onClick, "button");
  control.dataset.settingFocus = "update-action";
  control.disabled = disabled;
  return { sub: statusText, badSub: u.status === "error", control };
}

let updateUiInitialized = false;

export function initUpdateUi(onSettingsRedraw: () => void) {
  if (updateUiInitialized) return;
  updateUiInitialized = true;

  bindDialogBackdropClose(updateDialog, () => state.update.status !== "installing");

  updateTrigger.addEventListener("click", () => {
    openUpdateDialog();
  });

  onUpdateState((next, prev) => {
    syncUpdateUi();
    if (autoInstall.shouldTriggerInstall(next)) {
      void confirmInstallUpdate();
    }
    if (
      next.status === "downloading"
      && prev.status === "downloading"
      && next.version === prev.version
    ) {
      const subText = document.querySelector<HTMLElement>(
        '#settings-dialog[open] .settings-item-sub-text[data-update-status="1"]',
      );
      if (subText) subText.textContent = formatUpdateProgress(next).detail;
      return;
    }
    onSettingsRedraw();
    if (next.status === "ready" && prev.status === "downloading") {
      notify(t("update_ready_toast").replace("{ver}", next.version));
    } else if (next.status === "error" && next.stage === "download" && !updateDialog.open) {
      notify(t(next.message as Parameters<typeof t>[0]), true);
    }
  });

  syncUpdateUi();
}
