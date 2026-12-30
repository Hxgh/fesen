import { icon } from "./icons.js";

let active = null;
let tipState = null;
let tipTimer = 0;
let tipAutoHide = 0;

export function hideTooltip() {
  if (tipTimer) {
    clearTimeout(tipTimer);
    tipTimer = 0;
  }
  if (tipAutoHide) {
    clearTimeout(tipAutoHide);
    tipAutoHide = 0;
  }
  if (!tipState) return;
  tipState.el.remove();
  tipState = null;
}

function showTooltip(anchor, { tap = false } = {}) {
  if (!anchor?.isConnected || active !== null) return;
  const tipTitle = anchor.dataset.tipTitle || "";
  const tipDesc = anchor.dataset.tipDesc || "";
  if (!tipTitle && !tipDesc) return;
  hideTooltip();

  const el = document.createElement("div");
  el.className = "ui-tooltip";
  el.setAttribute("role", "tooltip");
  if (tipTitle) {
    const titleNode = document.createElement("span");
    titleNode.className = "ui-tooltip-title";
    titleNode.textContent = tipTitle;
    el.append(titleNode);
  }
  if (tipDesc) {
    const descNode = document.createElement("span");
    descNode.className = "ui-tooltip-desc";
    descNode.textContent = tipDesc;
    el.append(descNode);
  }

  const host = anchor.closest("dialog") || document.body;
  host.append(el);
  const rect = anchor.getBoundingClientRect();
  const margin = 10;
  const gap = 6;
  const tw = el.offsetWidth;
  const th = el.offsetHeight;
  const placeBelow = rect.top - th - gap < margin && window.innerHeight - rect.bottom > rect.top;
  const left = Math.max(margin, Math.min(rect.left + rect.width / 2 - tw / 2, window.innerWidth - tw - margin));
  const top = placeBelow
    ? Math.min(rect.bottom + gap, Math.max(margin, window.innerHeight - th - margin))
    : Math.max(margin, rect.top - th - gap);
  el.style.left = `${Math.round(left)}px`;
  el.style.top = `${Math.round(top)}px`;
  el.setAttribute("data-origin", placeBelow ? "top" : "bottom");
  tipState = { el, anchor, tap };
  if (tap) {
    tipAutoHide = window.setTimeout(() => {
      if (tipState?.anchor === anchor && tipState.tap) hideTooltip();
    }, 2800);
  }
}

function tipAnchorOf(target) {
  return target instanceof Element ? target.closest("[data-tip-title], [data-tip-desc]") : null;
}

if (typeof document !== "undefined") {
  document.addEventListener("pointerover", (event) => {
    if (event.pointerType === "touch" || active !== null) return;
    const anchor = tipAnchorOf(event.target);
    if (!anchor) return;
    if (tipState?.anchor === anchor) return;
    if (tipTimer) clearTimeout(tipTimer);
    tipTimer = window.setTimeout(() => {
      tipTimer = 0;
      if (anchor.isConnected && anchor.matches(":hover")) showTooltip(anchor);
    }, 90);
  });

  document.addEventListener("pointerout", (event) => {
    const anchor = tipAnchorOf(event.target);
    if (!anchor) return;
    if (event.relatedTarget instanceof Node && anchor.contains(event.relatedTarget)) return;
    if (tipTimer) {
      clearTimeout(tipTimer);
      tipTimer = 0;
    }
    if (tipState?.anchor === anchor && !tipState.tap) hideTooltip();
  });

  document.addEventListener("focusin", (event) => {
    const anchor = tipAnchorOf(event.target);
    if (!anchor || active !== null) return;
    if (anchor.matches(":focus-visible")) showTooltip(anchor);
  });

  document.addEventListener("focusout", (event) => {
    const anchor = tipAnchorOf(event.target);
    if (anchor && tipState?.anchor === anchor) hideTooltip();
  });

  document.addEventListener("click", (event) => {
    const anchor = tipAnchorOf(event.target);
    if (!anchor || anchor.dataset.tipTap !== "1") {
      if (tipState && (!anchor || tipState.anchor !== anchor || !tipState.tap)) hideTooltip();
      return;
    }
    event.stopPropagation();
    if (tipState?.anchor === anchor && tipState.tap) hideTooltip();
    else showTooltip(anchor, { tap: true });
  });

  window.addEventListener("pointerdown", (event) => {
    const anchor = tipAnchorOf(event.target);
    if (anchor?.dataset.tipTap === "1") return;
    hideTooltip();
  }, true);
  window.addEventListener("scroll", () => hideTooltip(), true);
  window.addEventListener("resize", () => hideTooltip());
  window.addEventListener("blur", () => hideTooltip());
  window.addEventListener("keydown", (event) => {
    if (event.key === "Escape") hideTooltip();
  }, true);
}

export function isPopoverOpen() {
  return active !== null;
}

export function closePopoverMenu() {
  if (!active) return;
  active.cleanup();
  active.anchor.setAttribute("aria-expanded", "false");
  active.el.remove();
  active = null;
}

/**
 * @param {HTMLButtonElement} anchor
 * @param {HTMLElement} panel
 * @param {HTMLElement[]} focusTargets
 * @param {boolean} menuMode
 */
function mountPopover(anchor, panel, focusTargets, menuMode) {
  document.body.append(panel);
  const rect = anchor.getBoundingClientRect();
  const margin = 12;
  const gap = 6;
  const mw = panel.offsetWidth;
  const mh = panel.offsetHeight;
  const spaceBelow = window.innerHeight - rect.bottom - gap - margin;
  const spaceAbove = rect.top - gap - margin;
  const flipUp = mh > spaceBelow && spaceAbove > spaceBelow;
  const maxHeight = Math.max(88, Math.floor(flipUp ? spaceAbove : spaceBelow));
  const clampedH = Math.min(mh, maxHeight);
  const left = Math.max(margin, Math.min(rect.right - mw, window.innerWidth - mw - margin));
  const top = flipUp
    ? Math.max(margin, rect.top - clampedH - gap)
    : Math.min(rect.bottom + gap, Math.max(margin, window.innerHeight - clampedH - margin));
  panel.style.left = `${Math.round(left)}px`;
  panel.style.top = `${Math.round(top)}px`;
  panel.style.maxHeight = `${maxHeight}px`;
  panel.setAttribute("data-origin", flipUp ? "bottom" : "top");
  anchor.setAttribute("aria-expanded", "true");
  if (focusTargets.length && anchor.matches(":focus-visible")) {
    focusTargets[0].focus({ preventScroll: true });
  }

  const onPointerDown = (event) => {
    const target = event.target;
    if (target && (panel.contains(target) || anchor.contains(target))) return;
    closePopoverMenu();
  };
  const onKeyDown = (event) => {
    if (event.key === "Escape") {
      event.preventDefault();
      closePopoverMenu();
      anchor.focus();
      return;
    }
    if (menuMode && event.key === "Tab") {
      closePopoverMenu();
      return;
    }
    if (menuMode && (event.key === "ArrowDown" || event.key === "ArrowUp")) {
      event.preventDefault();
      const cur = focusTargets.indexOf(document.activeElement);
      const next = event.key === "ArrowDown"
        ? (cur + 1) % focusTargets.length
        : (cur - 1 + focusTargets.length) % focusTargets.length;
      focusTargets[next]?.focus();
    }
  };
  const onFocusIn = (event) => {
    const target = event.target;
    if (target instanceof Node && (panel.contains(target) || anchor.contains(target))) return;
    closePopoverMenu();
  };
  const onDismiss = (event) => {
    if (event.type === "scroll" && event.target && panel.contains(event.target)) return;
    closePopoverMenu();
  };

  window.addEventListener("pointerdown", onPointerDown, true);
  window.addEventListener("keydown", onKeyDown, true);
  if (!menuMode) window.addEventListener("focusin", onFocusIn, true);
  window.addEventListener("resize", onDismiss);
  window.addEventListener("scroll", onDismiss, true);

  active = {
    el: panel,
    anchor,
    cleanup: () => {
      window.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("keydown", onKeyDown, true);
      if (!menuMode) window.removeEventListener("focusin", onFocusIn, true);
      window.removeEventListener("resize", onDismiss);
      window.removeEventListener("scroll", onDismiss, true);
    },
  };
}

/**
 * Anchored dropdown popover menu (icon + label), shared across Client and Web Admin.
 * @param {HTMLButtonElement} anchor
 * @param {Array<{sep: true} | {icon: string, label: string, danger?: boolean, active?: boolean, onSelect: () => void}>} entries
 */
export function openPopoverMenu(anchor, entries) {
  hideTooltip();
  if (active?.anchor === anchor) {
    closePopoverMenu();
    return;
  }
  closePopoverMenu();

  const menu = document.createElement("div");
  menu.className = "popover-menu";
  menu.setAttribute("role", "menu");
  const buttons = [];

  for (const entry of entries) {
    if ("sep" in entry) {
      const sep = document.createElement("div");
      sep.className = "menu-sep";
      sep.setAttribute("role", "separator");
      menu.append(sep);
      continue;
    }
    const item = document.createElement("button");
    item.type = "button";
    item.className = `menu-item${entry.danger ? " danger" : ""}${entry.active ? " active" : ""}`;
    if (entry.active !== undefined) {
      item.setAttribute("role", "menuitemradio");
      item.setAttribute("aria-checked", String(!!entry.active));
    } else {
      item.setAttribute("role", "menuitem");
    }
    item.append(icon(entry.icon), entry.label);
    if (entry.active) {
      const chk = icon("check");
      chk.classList.add("menu-check");
      item.append(chk);
    }
    item.addEventListener("click", () => {
      closePopoverMenu();
      entry.onSelect();
    });
    buttons.push(item);
    menu.append(item);
  }

  mountPopover(anchor, menu, buttons, true);
}

/**
 * Anchored interactive popover panel sharing lifecycle and placement with popover menus.
 * @param {HTMLButtonElement} anchor
 * @param {Node} content
 * @param {string} [label]
 */
export function openPopoverPanel(anchor, content, label = "") {
  hideTooltip();
  if (active?.anchor === anchor) {
    closePopoverMenu();
    return;
  }
  closePopoverMenu();

  const panel = document.createElement("div");
  panel.className = "popover-panel";
  panel.setAttribute("role", "dialog");
  if (label) panel.setAttribute("aria-label", label);
  panel.append(content);
  const focusTargets = /** @type {HTMLElement[]} */ (
    Array.from(panel.querySelectorAll('button:not(:disabled), a[href], [tabindex]:not([tabindex="-1"])'))
  );
  mountPopover(anchor, panel, focusTargets, false);
}
