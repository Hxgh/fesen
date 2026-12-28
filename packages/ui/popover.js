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

  document.body.append(menu);
  const rect = anchor.getBoundingClientRect();
  const margin = 12;
  const gap = 6;
  const mw = menu.offsetWidth;
  const mh = menu.offsetHeight;
  const spaceBelow = window.innerHeight - rect.bottom - gap - margin;
  const spaceAbove = rect.top - gap - margin;
  const flipUp = mh > spaceBelow && spaceAbove > spaceBelow;
  const maxHeight = Math.max(88, Math.floor(flipUp ? spaceAbove : spaceBelow));
  const clampedH = Math.min(mh, maxHeight);
  const left = Math.max(margin, Math.min(rect.right - mw, window.innerWidth - mw - margin));
  const top = flipUp
    ? Math.max(margin, rect.top - clampedH - gap)
    : Math.min(rect.bottom + gap, Math.max(margin, window.innerHeight - clampedH - margin));
  menu.style.left = `${Math.round(left)}px`;
  menu.style.top = `${Math.round(top)}px`;
  menu.style.maxHeight = `${maxHeight}px`;
  menu.setAttribute("data-origin", flipUp ? "bottom" : "top");
  anchor.setAttribute("aria-expanded", "true");
  if (buttons.length && anchor.matches(":focus-visible")) {
    buttons[0].focus({ preventScroll: true });
  }

  const onPointerDown = (event) => {
    const target = event.target;
    if (target && (menu.contains(target) || anchor.contains(target))) return;
    closePopoverMenu();
  };
  const onKeyDown = (event) => {
    if (event.key === "Escape") {
      event.preventDefault();
      closePopoverMenu();
      anchor.focus();
      return;
    }
    if (event.key === "Tab") {
      closePopoverMenu();
      return;
    }
    if (event.key === "ArrowDown" || event.key === "ArrowUp") {
      event.preventDefault();
      const cur = buttons.indexOf(document.activeElement);
      const next = event.key === "ArrowDown"
        ? (cur + 1) % buttons.length
        : (cur - 1 + buttons.length) % buttons.length;
      buttons[next]?.focus();
    }
  };
  const onDismiss = (event) => {
    if (event.type === "scroll" && event.target && menu.contains(event.target)) return;
    closePopoverMenu();
  };

  window.addEventListener("pointerdown", onPointerDown, true);
  window.addEventListener("keydown", onKeyDown, true);
  window.addEventListener("resize", onDismiss);
  window.addEventListener("scroll", onDismiss, true);

  active = {
    el: menu,
    anchor,
    cleanup: () => {
      window.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("keydown", onKeyDown, true);
      window.removeEventListener("resize", onDismiss);
      window.removeEventListener("scroll", onDismiss, true);
    },
  };
}
