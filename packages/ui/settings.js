import { icon } from "./icons.js";

function el(tag, cls = "", ...children) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  node.append(...children);
  return node;
}

/**
 * Create a standardized native `<select>` wrapped with a custom chevron icon.
 * @param {{
 *   label: string,
 *   value: string,
 *   options: Array<[string, string]>,
 *   disabled?: boolean,
 *   cls?: string,
 *   focusKey?: string,
 *   onChange: (value: string) => void,
 * }} opts
 */
export function createSelectControl(opts) {
  const select = el("select");
  select.setAttribute("aria-label", opts.label);
  select.disabled = Boolean(opts.disabled);
  if (opts.focusKey) select.dataset.settingFocus = opts.focusKey;
  for (const [val, text] of opts.options) {
    const opt = el("option", "", text);
    opt.value = val;
    opt.selected = val === opts.value;
    select.append(opt);
  }
  select.addEventListener("change", () => opts.onChange(select.value));
  const wrapCls = opts.cls ? `select-wrap ${opts.cls}` : "select-wrap";
  return el("div", wrapCls, select, icon("chevron"));
}

/**
 * Create a standardized accessible 28x16 toggle switch control.
 * @param {{
 *   checked: boolean,
 *   label: string,
 *   disabled?: boolean,
 *   focusKey?: string,
 *   onToggle: (next: boolean) => void,
 * }} opts
 */
export function createSwitchControl(opts) {
  const sw = el("button", "switch");
  sw.type = "button";
  sw.setAttribute("role", "switch");
  sw.setAttribute("aria-label", opts.label);
  sw.setAttribute("aria-checked", String(Boolean(opts.checked)));
  sw.disabled = Boolean(opts.disabled);
  if (opts.focusKey) sw.dataset.settingFocus = opts.focusKey;
  const track = el("span", "switch-track");
  track.setAttribute("aria-hidden", "true");
  sw.append(track);
  sw.addEventListener("click", () => opts.onToggle(!opts.checked));
  return sw;
}

/**
 * Create a normalized horizontal Settings list row.
 * @param {{
 *   title: string,
 *   sub?: string | HTMLElement | null,
 *   monoSub?: boolean,
 *   badSub?: boolean,
 *   subAttrs?: Record<string, string>,
 *   titleAttrs?: Record<string, string>,
 *   control: HTMLElement,
 * }} opts
 */
export function createSettingsItem(opts) {
  const titleEl = el("span", "settings-item-title", opts.title);
  if (opts.titleAttrs) {
    for (const [k, v] of Object.entries(opts.titleAttrs)) titleEl.setAttribute(k, v);
  }
  const main = el("div", "settings-item-main", titleEl);
  if (opts.sub) {
    const subCls = [
      "settings-item-sub",
      opts.monoSub ? "mono" : "",
      opts.badSub ? "is-bad" : "",
    ].filter(Boolean).join(" ");
    const subNode = el("div", subCls);
    if (opts.subAttrs) {
      for (const [k, v] of Object.entries(opts.subAttrs)) subNode.setAttribute(k, v);
    }
    if (typeof opts.sub === "string") {
      const text = el("span", "settings-item-sub-text", opts.sub);
      if (opts.subAttrs) {
        for (const [k, v] of Object.entries(opts.subAttrs)) text.setAttribute(k, v);
      }
      subNode.append(text);
    } else {
      subNode.append(opts.sub);
    }
    main.append(subNode);
  }
  return el("div", "settings-item", main, el("div", "settings-item-ctl", opts.control));
}

/**
 * Build standard Appearance / Language / Scale Settings rows.
 */
export function createGeneralSettingsItems(opts, redraw) {
  const { t, theme, scale, i18n } = opts;
  const sub = (k) => {
    const val = t(k);
    return val !== k ? val : null;
  };
  const items = [];

  items.push(createSettingsItem({
    title: t("appearance"),
    sub: sub("appearance_sub"),
    control: createSelectControl({
      label: t("appearance"),
      value: theme.get(),
      focusKey: "appearance",
      options: [
        ["system", t("theme_system")],
        ["light", t("theme_light")],
        ["dark", t("theme_dark")],
      ],
      onChange: (next) => {
        theme.set(next);
        redraw();
      },
    }),
  }));

  const langMode = i18n.getMode ? i18n.getMode() : i18n.getLocale();
  items.push(createSettingsItem({
    title: t("language"),
    sub: sub("language_sub"),
    control: createSelectControl({
      label: t("language"),
      value: langMode,
      focusKey: "language",
      options: [
        ["system", t("lang_auto")],
        ["zh-CN", t("lang_zh")],
        ["en", t("lang_en")],
      ],
      onChange: (next) => {
        i18n.setLocale(next);
        opts.onLocaleChange?.();
        redraw();
      },
    }),
  }));

  if (scale) {
    items.push(createSettingsItem({
      title: t("ui_scale"),
      sub: sub("ui_scale_sub"),
      control: createSelectControl({
        label: t("ui_scale"),
        value: scale.get(),
        focusKey: "ui_scale",
        options: [
          ["sm", t("scale_sm")],
          ["md", t("scale_md")],
          ["lg", t("scale_lg")],
        ],
        onChange: (next) => {
          scale.set(next);
          redraw();
        },
      }),
    }));
  }

  return items;
}

const activeCleanups = new WeakMap();

/**
 * Shared Settings modal: left sidebar navigation + single-column scroll-spy sections.
 * @param {HTMLDialogElement} dialog
 * @param {{
 *   t: (k: string) => string,
 *   theme: { get: () => string, set: (v: string) => void },
 *   scale?: { get: () => string, set: (v: string) => void },
 *   i18n: { getMode?: () => string, getLocale: () => string, setLocale: (v: string) => void },
 *   onLocaleChange?: () => void,
 *   initialSection?: string,
 *   onSectionSelect?: (id: string) => void,
 *   onClose?: () => void,
 *   sections?: (redraw: () => void) => Array<{
 *     id: string,
 *     label: string,
 *     icon?: string,
 *     action?: HTMLElement | null,
 *     note?: HTMLElement | null,
 *     items?: HTMLElement[],
 *     groups?: Array<{ title?: string, items: HTMLElement[] }>,
 *   }>,
 * }} opts
 */
export function openSettingsModal(dialog, opts) {
  activeCleanups.get(dialog)?.();
  const { t } = opts;
  let activeId = opts.initialSection || "general";
  let navEl = null;
  let scrollEl = null;
  let currentSections = [];
  let navButtons = new Map();
  let sectionEls = new Map();
  let lockUntil = 0;
  let scrollRaf = 0;

  function prefersReducedMotion() {
    return Boolean(window.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches);
  }

  function scrollNavTo(id, immediate = false) {
    if (!navEl || window.innerWidth > 767) return;
    const btn = navButtons.get(id);
    if (!btn) return;
    const target = btn.offsetLeft + btn.offsetWidth / 2 - navEl.clientWidth / 2;
    const maxLeft = Math.max(0, navEl.scrollWidth - navEl.clientWidth);
    const left = Math.max(0, Math.min(maxLeft, target));
    if (Math.abs(navEl.scrollLeft - left) <= 1) return;
    navEl.scrollTo({
      left,
      behavior: immediate || prefersReducedMotion() ? "auto" : "smooth",
    });
  }

  function syncActiveNav(id, centerMobile = false, immediate = false) {
    activeId = id;
    const idx = Math.max(0, currentSections.findIndex((s) => s.id === id));
    if (navEl) navEl.dataset.activeIdx = String(idx);
    for (const [secId, btn] of navButtons) {
      const selected = secId === id;
      if (selected) btn.setAttribute("aria-current", "true");
      else btn.removeAttribute("aria-current");
    }
    if (centerMobile) scrollNavTo(id, immediate);
  }

  function syncFromScroll(allowCenter = true) {
    if (!scrollEl || !currentSections.length || Date.now() < lockUntil) return;
    const maxScroll = scrollEl.scrollHeight - scrollEl.clientHeight;
    if (maxScroll <= 2) {
      syncActiveNav(currentSections[0].id, false);
      return;
    }
    if (scrollEl.scrollTop <= 4) {
      const firstId = currentSections[0].id;
      syncActiveNav(firstId, allowCenter && firstId !== activeId);
      return;
    }
    if (scrollEl.scrollTop + scrollEl.clientHeight >= scrollEl.scrollHeight - 8) {
      const lastId = currentSections[currentSections.length - 1].id;
      syncActiveNav(lastId, allowCenter && lastId !== activeId);
      return;
    }
    const baseTop = scrollEl.getBoundingClientRect().top;
    const trigger = Math.max(48, scrollEl.clientHeight * 0.35);
    let picked = currentSections[0].id;
    for (const sec of currentSections) {
      const node = sectionEls.get(sec.id);
      if (node && node.getBoundingClientRect().top - baseTop <= trigger) {
        picked = sec.id;
      }
    }
    syncActiveNav(picked, allowCenter && picked !== activeId);
  }

  function scrollToSection(id, immediate = false) {
    syncActiveNav(id, true, immediate);
    if (!immediate) opts.onSectionSelect?.(id);
    if (!scrollEl) return;
    const target = sectionEls.get(id);
    if (!target) return;
    const maxScroll = Math.max(0, scrollEl.scrollHeight - scrollEl.clientHeight);
    if (maxScroll <= 2) return;
    const padTop = Number.parseFloat(getComputedStyle(scrollEl).paddingTop) || 20;
    const delta = target.getBoundingClientRect().top - scrollEl.getBoundingClientRect().top - padTop;
    const nextTop = Math.max(0, Math.min(maxScroll, scrollEl.scrollTop + delta));
    const reduced = immediate || prefersReducedMotion();
    lockUntil = reduced ? 0 : Date.now() + 450;
    scrollEl.scrollTo({ top: nextTop, behavior: reduced ? "auto" : "smooth" });
  }

  function normalizeGroups(sec) {
    if (Array.isArray(sec.groups)) {
      return sec.groups.filter((g) => Array.isArray(g.items) && g.items.length > 0);
    }
    if (Array.isArray(sec.items) && sec.items.length > 0) {
      return [{ items: sec.items }];
    }
    return [];
  }

  function draw() {
    const prevScroll = scrollEl ? scrollEl.scrollTop : 0;
    const prevNavScroll = navEl ? navEl.scrollLeft : 0;
    const activeEl = dialog.contains(document.activeElement) ? document.activeElement : null;
    const focusKey = activeEl instanceof HTMLElement ? (activeEl.dataset.settingFocus || "") : "";
    const focusNav = activeEl instanceof HTMLElement ? (activeEl.dataset.settingsNav || "") : "";

    dialog.replaceChildren();

    const rawSections = opts.sections
      ? opts.sections(draw)
      : [{ id: "general", label: t("settings_tab_general"), icon: "sliders", items: createGeneralSettingsItems(opts, draw) }];
    currentSections = rawSections
      .map((sec) => ({ ...sec, _groups: normalizeGroups(sec) }))
      .filter((sec) => sec._groups.length > 0);
    if (currentSections.length && !currentSections.some((s) => s.id === activeId)) {
      activeId = currentSections[0].id;
    }

    const single = currentSections.length <= 1;
    dialog.dataset.single = single ? "1" : "0";

    const title = el("h2", "", t("settings"));
    title.id = "settings-heading";
    dialog.setAttribute("aria-labelledby", title.id);
    const closeBtn = el("button", "settings-done-btn", t("done"));
    closeBtn.type = "button";
    closeBtn.addEventListener("click", () => dialog.close());
    closeBtn.dataset.settingFocus = "close";
    dialog.append(el("div", "dialog-header settings-header", title, closeBtn));

    navEl = null;
    navButtons = new Map();
    const shellChildren = [];
    if (!single) {
      const nav = el("nav", "settings-nav");
      nav.setAttribute("aria-label", t("settings"));
      const btns = currentSections.map((sec, idx) => {
        const btn = el(
          "button",
          "settings-nav-btn",
          ...(sec.icon ? [icon(sec.icon)] : []),
          el("span", "", sec.label),
        );
        btn.type = "button";
        btn.dataset.settingsNav = sec.id;
        btn.addEventListener("click", () => scrollToSection(sec.id));
        btn.addEventListener("keydown", (event) => {
          const horizontal = window.innerWidth <= 767;
          const prevKey = horizontal ? "ArrowLeft" : "ArrowUp";
          const nextKey = horizontal ? "ArrowRight" : "ArrowDown";
          let nextIdx = -1;
          if (event.key === nextKey) nextIdx = (idx + 1) % currentSections.length;
          else if (event.key === prevKey) nextIdx = (idx + currentSections.length - 1) % currentSections.length;
          else if (event.key === "Home") nextIdx = 0;
          else if (event.key === "End") nextIdx = currentSections.length - 1;
          if (nextIdx < 0) return;
          event.preventDefault();
          const nextSec = currentSections[nextIdx];
          scrollToSection(nextSec.id);
          btns[nextIdx]?.focus({ preventScroll: true });
        });
        navButtons.set(sec.id, btn);
        return btn;
      });
      nav.append(...btns);
      navEl = nav;
      shellChildren.push(nav);
    }

    sectionEls = new Map();
    const sectionNodes = currentSections.map((sec) => {
      const groupNodes = sec._groups.map((grp) => {
        const list = el("div", "list-card settings-list", ...grp.items);
        if (!grp.title) return list;
        return el("div", "settings-group", el("div", "settings-group-title", grp.title), list);
      });
      const wrap = el(
        "section",
        "settings-section",
        el("h3", "settings-section-title", sec.label,
          ...(sec.action ? [el("span", "settings-section-action", sec.action)] : [])),
        el("div", "settings-groups", ...groupNodes),
        ...(sec.note ? [sec.note] : []),
      );
      wrap.dataset.section = sec.id;
      sectionEls.set(sec.id, wrap);
      return wrap;
    });

    const scroll = el("div", "settings-scroll", ...sectionNodes);
    const unlock = () => { lockUntil = 0; };
    scroll.addEventListener("wheel", unlock, { passive: true });
    scroll.addEventListener("touchstart", unlock, { passive: true });
    scroll.addEventListener("pointerdown", unlock, { passive: true });
    scroll.addEventListener("scroll", () => {
      if (scrollRaf) return;
      scrollRaf = window.requestAnimationFrame(() => {
        scrollRaf = 0;
        syncFromScroll();
      });
    }, { passive: true });
    scrollEl = scroll;
    shellChildren.push(scroll);

    dialog.append(el("div", "settings-shell", ...shellChildren));

    if (Date.now() < lockUntil) {
      // An async section refresh can replace the scroller mid-navigation.
      scrollToSection(activeId, true);
    } else {
      if (prevScroll > 0) {
        scroll.scrollTop = prevScroll;
        syncFromScroll(false);
      } else {
        syncActiveNav(activeId, false);
      }
      // The selected label can be wider; restore against the final scroll range.
      if (navEl && prevNavScroll > 0) navEl.scrollLeft = prevNavScroll;
    }

    if (focusKey) {
      const target = [...dialog.querySelectorAll("[data-setting-focus]")]
        .find((node) => node instanceof HTMLElement && node.dataset.settingFocus === focusKey);
      if (target instanceof HTMLElement) target.focus({ preventScroll: true });
    } else if (focusNav) {
      navButtons.get(focusNav)?.focus({ preventScroll: true });
    }
  }

  dialog.tabIndex = -1;
  draw();
  if (!dialog.open) {
    dialog.showModal();
    dialog.focus();
  }
  if (opts.initialSection) scrollToSection(activeId, true);
  const onBackdropClick = (event) => {
    if (event.target === dialog) dialog.close();
  };
  dialog.addEventListener("click", onBackdropClick);
  const cleanup = () => {
    dialog.removeEventListener("close", cleanup);
    dialog.removeEventListener("click", onBackdropClick);
    if (scrollRaf) {
      window.cancelAnimationFrame(scrollRaf);
      scrollRaf = 0;
    }
    if (activeCleanups.get(dialog) === cleanup) activeCleanups.delete(dialog);
    opts.onClose?.();
  };
  activeCleanups.set(dialog, cleanup);
  dialog.addEventListener("close", cleanup, { once: true });
}
