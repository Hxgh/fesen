import { createIconButton } from "../../../../packages/ui/icons.js";
import { closePopoverMenu } from "../../../../packages/ui/popover.js";
import { failure, t } from "../i18n";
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
import { formatBytes, formatShortDate, getUpdatePercent, isActionableUpdateState } from "../kit/panel";
import { desktop, state } from "../model/state";
import type { UpdateState } from "../model/types";
import { button, el, notify } from "../ui/dom";

const updateDialog = document.querySelector<HTMLDialogElement>("#update-dialog")!;

const SVG_NS = "http://www.w3.org/2000/svg";
const RING_CIRCUMFERENCE = 2 * Math.PI * 9.75; // ~61.261

function appendInlineCode(parent: HTMLElement, text: string) {
  const parts = text.split(/(`[^`]+`)/g);
  for (const part of parts) {
    if (part.startsWith("`") && part.endsWith("`") && part.length >= 2) {
      parent.append(el("code", "update-inline-code", part.slice(1, -1)));
    } else if (part) {
      parent.append(document.createTextNode(part));
    }
  }
}

function renderReleaseNotes(raw?: string | null): HTMLElement {
  const box = el("div", "update-notes-body");
  const clean = (raw ?? "").trim();
  if (!clean) {
    box.append(el("p", "muted", t("update_empty_notes")));
    return box;
  }
  let list: HTMLUListElement | null = null;
  const flushList = () => {
    if (list) {
      box.append(list);
      list = null;
    }
  };
  for (const line of clean.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed) {
      flushList();
      continue;
    }
    const heading = trimmed.match(/^#{1,4}\s+(.+)$/);
    if (heading?.[1]) {
      flushList();
      box.append(el("div", "update-notes-heading", heading[1]));
      continue;
    }
    const bullet = trimmed.match(/^[-*]\s+(.+)$/);
    if (bullet?.[1]) {
      if (!list) list = document.createElement("ul");
      const li = document.createElement("li");
      appendInlineCode(li, bullet[1]);
      list.append(li);
      continue;
    }
    flushList();
    const p = document.createElement("p");
    appendInlineCode(p, trimmed);
    box.append(p);
  }
  flushList();
  return box;
}

function progressSummary(u: UpdateState): string {
  if (u.status !== "downloading" && u.status !== "paused") return "";
  const pct = getUpdatePercent(u);
  const done = formatBytes(u.downloaded) || "0 B";
  const total = formatBytes(u.total);
  if (pct !== null && total) return `${pct}% · ${done} / ${total}`;
  return done || t(u.status === "paused" ? "update_paused_title" : "update_downloading_title").replace("{ver}", u.version);
}

function svgEl<K extends keyof SVGElementTagNameMap>(tag: K, attrs: Record<string, string>): SVGElementTagNameMap[K] {
  const node = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, v);
  return node;
}

function buildUpdateButtonGlyph() {
  const svg = svgEl("svg", {
    viewBox: "0 0 24 24",
    fill: "none",
    class: "icon update-glyph",
    "stroke-linecap": "round",
    "stroke-linejoin": "round",
    "aria-hidden": "true",
  });
  const ringTrack = svgEl("circle", {
    cx: "12",
    cy: "12",
    r: "9.75",
    class: "upd-ring-track",
  });
  const ringProg = svgEl("circle", {
    cx: "12",
    cy: "12",
    r: "9.75",
    class: "upd-ring-prog",
    "stroke-dasharray": RING_CIRCUMFERENCE.toFixed(2),
    "stroke-dashoffset": RING_CIRCUMFERENCE.toFixed(2),
    transform: "rotate(-90 12 12)",
  });
  const dlGroup = svgEl("g", { class: "upd-glyph-dl" });
  const dlArrow = svgEl("path", {
    d: "M12 6.8v7.4m0 0-3-3m3 3 3-3",
    class: "upd-arrow",
  });
  const dlTray = svgEl("path", {
    d: "M8.2 16.8h7.6",
    class: "upd-tray",
  });
  dlGroup.append(dlArrow, dlTray);

  const checkGroup = svgEl("g", { class: "upd-glyph-check" });
  checkGroup.append(
    svgEl("path", { d: "M8.8 11.8l2.3 2.3 4.3-4.6", class: "upd-check" }),
    svgEl("path", { d: "M8.2 16.8h7.6", class: "upd-tray" }),
  );

  svg.append(ringTrack, ringProg, dlGroup, checkGroup);
  return { svg, ringProg };
}

const triggerGlyph = buildUpdateButtonGlyph();
export const updateTrigger = document.createElement("button");
updateTrigger.type = "button";
updateTrigger.id = "update-btn";
updateTrigger.className = "icon-btn solid lg update-trigger";
updateTrigger.setAttribute("aria-haspopup", "dialog");
updateTrigger.hidden = true;
updateTrigger.append(triggerGlyph.svg);

let renderedDialogKey = "";

function updateDialogProgressInPlace(u: UpdateState): boolean {
  if (u.status !== "downloading" && u.status !== "paused") return false;
  const fill = updateDialog.querySelector<HTMLElement>('[data-upd-fill="1"]');
  const text = updateDialog.querySelector<HTMLElement>('[data-upd-text="1"]');
  if (!fill || !text) return false;
  const pct = getUpdatePercent(u);
  if (pct !== null) {
    fill.classList.remove("indeterminate");
    fill.style.width = `${pct}%`;
  } else {
    fill.style.width = "";
    fill.classList.toggle("indeterminate", u.status === "downloading");
  }
  text.textContent = progressSummary(u);
  return true;
}

function renderUpdateDialog(forceRebuild = false) {
  if (!updateDialog.open) return;
  const u = state.update;
  const ver = "version" in u && u.version ? u.version : "";
  const stage = u.status === "error" ? u.stage : "";
  const key = `${u.status}:${ver}:${stage}:${"notes" in u ? (u.notes ?? "").length : 0}`;
  if (!forceRebuild && key === renderedDialogKey && updateDialogProgressInPlace(u)) {
    return;
  }
  renderedDialogKey = key;
  const cur = "current" in u && u.current ? u.current : state.appVersion;
  const busyInstalling = u.status === "installing";

  const title = el("h2", "", t(
    u.status === "ready" || u.status === "installing"
      ? "update_confirm_title"
      : u.status === "downloading"
        ? "update_downloading_title"
        : u.status === "paused"
          ? "update_paused_title"
          : "update_confirm_title",
  ).replace("{ver}", ver));
  title.id = "update-title";

  const closeBtn = createIconButton({
    icon: "close",
    title: t("close"),
    variant: "ghost",
    size: "md",
    onClick: () => { if (!busyInstalling) updateDialog.close(); },
  });
  closeBtn.disabled = busyInstalling;
  const header = el("div", "dialog-header", title, closeBtn);

  const body = el("div", "dialog-body");

  if (ver) {
    const metaRight: HTMLElement[] = [];
    const sizeText = u.status === "ready" || (u.status === "available" && u.size) || (u.status === "error" && u.size)
      ? formatBytes("size" in u ? u.size : null)
      : (u.status === "downloading" || u.status === "paused") && u.total
        ? formatBytes(u.total)
        : "";
    if (sizeText) metaRight.push(el("span", "confirm-port", sizeText));
    const card = el(
      "div",
      "confirm-card",
      el(
        "div",
        "confirm-head",
        el("span", "confirm-addr", cur ? `v${cur} → v${ver}` : `v${ver}`),
        el("div", "update-card-badges", ...metaRight),
      ),
      ...("pub_date" in u && u.pub_date && formatShortDate(u.pub_date)
        ? [el("span", "confirm-name", formatShortDate(u.pub_date))]
        : []),
    );
    body.append(card);
  }

  if (u.status === "downloading" || u.status === "paused") {
    const pct = getUpdatePercent(u);
    const barFill = el("div", "update-progress-fill");
    barFill.setAttribute("data-upd-fill", "1");
    if (pct !== null) barFill.style.width = `${pct}%`;
    else if (u.status === "downloading") barFill.classList.add("indeterminate");
    const progText = el("span", "muted mono", progressSummary(u));
    progText.setAttribute("data-upd-text", "1");
    body.append(el(
      "div",
      "update-progress-box",
      el("div", "update-progress-track", barFill),
      progText,
    ));
  }

  if ("notes" in u && u.notes !== undefined) {
    body.append(el(
      "div",
      "update-notes-panel",
      el("div", "field-label", t("update_notes")),
      renderReleaseNotes(u.notes),
    ));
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
  const releaseUrl = manual ? u.release_url || RELEASES_PAGE_URL : "release_url" in u ? u.release_url : null;
  if (releaseUrl) {
    const linkBtn = button(t("update_view_github"), () => void openUpdateReleaseUrl(releaseUrl), "button ghost leading");
    footer.append(linkBtn);
  }

  if (u.status === "available") {
    footer.append(
      button(t("update_later"), () => updateDialog.close(), "button"),
      button(t("update_download_now"), () => void startUpdateDownload(), "button primary"),
    );
  } else if (u.status === "downloading") {
    footer.append(
      button(t("update_cancel_download"), () => {
        void cancelUpdateDownload();
        updateDialog.close();
      }),
      button(t("update_pause_download"), () => void pauseUpdateDownload(), "button primary"),
    );
  } else if (u.status === "paused") {
    footer.append(
      button(t("update_cancel_download"), () => {
        void cancelUpdateDownload();
        updateDialog.close();
      }),
      button(t("update_resume_download"), () => void startUpdateDownload(), "button primary"),
    );
  } else if (u.status === "ready") {
    footer.append(
      button(t("update_later"), () => updateDialog.close(), "button"),
      button(t(desktop ? "update_install_now" : "update_install_android"), () => void confirmInstallUpdate(), "button primary"),
    );
  } else if (u.status === "installing") {
    const btn = button(t("update_installing_title"), () => {}, "button primary");
    btn.disabled = true;
    footer.append(btn);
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
  } else {
    footer.append(button(t("close"), () => updateDialog.close(), "button"));
  }

  updateDialog.replaceChildren(header, body, footer);
}

export function openUpdateDialog() {
  closePopoverMenu();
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
  const visible = isActionableUpdateState(u);
  updateTrigger.hidden = !visible;
  if (!visible) {
    if (updateDialog.open && u.status === "up_to_date") updateDialog.close();
    return;
  }

  const ver = "version" in u && u.version ? u.version : "";
  const pct = getUpdatePercent(u);
  const indeterminate = u.status === "downloading" && pct === null;
  let offset = RING_CIRCUMFERENCE;
  if (u.status === "ready" || u.status === "installing") {
    offset = 0;
  } else if (u.status === "downloading" || u.status === "paused") {
    const frac = pct !== null ? Math.max(0.03, pct / 100) : 0.28;
    offset = RING_CIRCUMFERENCE * (1 - frac);
  }
  triggerGlyph.ringProg.setAttribute("stroke-dashoffset", offset.toFixed(2));

  updateTrigger.classList.toggle("is-available", u.status === "available");
  updateTrigger.classList.toggle("is-downloading", u.status === "downloading");
  updateTrigger.classList.toggle("is-indeterminate", indeterminate);
  updateTrigger.classList.toggle("is-paused", u.status === "paused");
  updateTrigger.classList.toggle("is-ready", u.status === "ready");
  updateTrigger.classList.toggle("is-installing", u.status === "installing");
  updateTrigger.classList.toggle("is-error", u.status === "error");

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
  let statusText = "";
  let btnText = t("check_updates");
  let btnCls = "button";
  let disabled = false;
  let onClick = () => {
    void checkForUpdates(false);
  };

  if (u.status === "checking") {
    btnText = t("checking_updates");
    disabled = true;
  } else if (u.status === "up_to_date") {
    statusText = t("up_to_date");
  } else if (u.status === "available") {
    statusText = t("update_available_short").replace("{ver}", u.version);
    btnText = t("update_download_now");
    btnCls = "button primary";
    onClick = () => void startUpdateDownload();
  } else if (u.status === "downloading") {
    statusText = progressSummary(u);
    btnText = t("update_pause_download");
    onClick = () => void pauseUpdateDownload();
  } else if (u.status === "paused") {
    statusText = progressSummary(u);
    btnText = t("update_resume_download");
    btnCls = "button primary";
    onClick = () => void startUpdateDownload();
  } else if (u.status === "ready") {
    statusText = t("update_ready_title").replace("{ver}", u.version);
    btnText = t("update_ready_short").replace("{ver}", u.version);
    btnCls = "button primary";
    onClick = () => {
      document.querySelector<HTMLDialogElement>("#settings-dialog")?.close();
      openUpdateDialog();
    };
  } else if (u.status === "installing") {
    btnText = t("update_installing_title");
    disabled = true;
  } else if (u.status === "error") {
    statusText = failure(u.message);
    const needsRedownload = u.stage === "install"
      && !!u.version
      && (u.message === "update_verify_failed" || u.message === "update_not_ready");
    const manual = u.message === "update_rollback_failed";
    btnText = t(manual ? "update_view_github" : needsRedownload ? "update_redownload" : "update_retry");
    onClick = () => {
      if (manual) void openUpdateReleaseUrl(u.release_url || RELEASES_PAGE_URL);
      else if (needsRedownload) void startUpdateDownload();
      else if (u.stage === "install" && u.version) void confirmInstallUpdate();
      else if (u.stage === "download" && u.version) void startUpdateDownload();
      else void checkForUpdates(false);
    };
  }

  const control = button(btnText, onClick, btnCls);
  control.dataset.settingFocus = "update-action";
  control.disabled = disabled;
  return { sub: statusText, badSub: u.status === "error", control };
}

let updateUiInitialized = false;

export function initUpdateUi(onSettingsRedraw: () => void) {
  if (updateUiInitialized) return;
  updateUiInitialized = true;

  updateDialog.addEventListener("click", (event) => {
    if (event.target === updateDialog && state.update.status !== "installing") {
      updateDialog.close();
    }
  });
  updateDialog.addEventListener("cancel", (event) => {
    if (state.update.status === "installing") event.preventDefault();
  });

  updateTrigger.addEventListener("click", () => {
    openUpdateDialog();
  });

  onUpdateState((next, prev) => {
    syncUpdateUi();
    if (
      next.status === "downloading"
      && prev.status === "downloading"
      && next.version === prev.version
    ) {
      const subText = document.querySelector<HTMLElement>(
        '#settings-dialog[open] .settings-item-sub-text[data-update-status="1"]',
      );
      if (subText) subText.textContent = progressSummary(next);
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
