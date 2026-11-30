import { icon } from "./icons.js";

let active = null;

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
