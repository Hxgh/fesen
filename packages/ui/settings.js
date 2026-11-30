import { createIconButton } from "./icons.js";

function el(tag, cls = "", ...children) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  node.append(...children);
  return node;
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
    if (typeof opts.sub === "string") {
      const text = el("span", "settings-item-sub-text", opts.sub);
      text.title = opts.sub;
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
  const items = [];

  const themeSeg = el("div", "segmented");
  for (const [id, key] of [["system", "theme_system"], ["light", "theme_light"], ["dark", "theme_dark"]]) {
    const btn = el("button", id === theme.get() ? "active" : "", t(key));
    btn.type = "button";
    btn.setAttribute("aria-pressed", String(id === theme.get()));
    btn.addEventListener("click", () => { theme.set(id); redraw(); });
    themeSeg.append(btn);
  }
  items.push(createSettingsItem({ title: t("appearance"), control: themeSeg }));

  const langMode = i18n.getMode ? i18n.getMode() : i18n.getLocale();
  const langSeg = el("div", "segmented");
  for (const [id, key] of [["auto", "lang_auto"], ["zh-CN", "lang_zh_short"], ["en", "lang_en_short"]]) {
    const btn = el("button", id === langMode ? "active" : "", t(key));
    btn.type = "button";
    btn.setAttribute("aria-pressed", String(id === langMode));
    btn.addEventListener("click", () => {
      i18n.setLocale(id);
      opts.onLocaleChange?.();
      redraw();
    });
    langSeg.append(btn);
  }
  items.push(createSettingsItem({ title: t("language"), control: langSeg }));

  if (scale) {
    const curScale = scale.get();
    const scaleSeg = el("div", "segmented");
    for (const [id, key] of [["sm", "scale_sm"], ["md", "scale_md"], ["lg", "scale_lg"]]) {
      const btn = el("button", id === curScale ? "active" : "", t(key));
      btn.type = "button";
      btn.setAttribute("aria-pressed", String(id === curScale));
      btn.addEventListener("click", () => { scale.set(id); redraw(); });
      scaleSeg.append(btn);
    }
    items.push(createSettingsItem({ title: t("ui_scale"), control: scaleSeg }));
  }

  return items;
}

const activeCleanups = new WeakMap();

/**
 * Shared Settings modal: sticky underline .tabs + continuous scroll-spy sections of .settings-item rows.
 * @param {HTMLDialogElement} dialog
 * @param {{
 *   t: (k: string) => string,
 *   theme: { get: () => string, set: (v: string) => void },
 *   scale?: { get: () => string, set: (v: string) => void },
 *   i18n: { getMode?: () => string, getLocale: () => string, setLocale: (v: string) => void },
 *   onLocaleChange?: () => void,
 *   sections?: (redraw: () => void) => { id: string, label: string, items: HTMLElement[] }[],
 * }} opts
 */
export function openSettingsModal(dialog, opts) {
  activeCleanups.get(dialog)?.();
  const { t } = opts;
  let activeId = "general";
  let headerEl = null;
  let tabbarEl = null;
  let bodyEl = null;
  let currentSections = [];
  let navButtons = new Map();
  let sectionEls = new Map();
  let lockUntil = 0;
  let scrollRaf = 0;
  let layoutRaf = 0;

  function syncAdaptiveTabs() {
    if (!dialog.open || !headerEl || !bodyEl) return;
    if (!tabbarEl) {
      headerEl.classList.remove("settings-header");
      return;
    }
    const maxH = Number.parseFloat(getComputedStyle(dialog).maxHeight) || (window.innerHeight - 32);
    const headerDelta = headerEl.classList.contains("settings-header") ? 10 : 2;
    const naturalWithoutTabs = headerEl.offsetHeight + bodyEl.scrollHeight + headerDelta;
    const needsTabs = naturalWithoutTabs > maxH;
    tabbarEl.hidden = !needsTabs;
    headerEl.classList.toggle("settings-header", needsTabs);
    if (needsTabs) syncTabFromScroll();
  }

  function scheduleAdaptiveTabs() {
    if (layoutRaf) window.cancelAnimationFrame(layoutRaf);
    layoutRaf = window.requestAnimationFrame(() => {
      layoutRaf = 0;
      syncAdaptiveTabs();
    });
  }

  function setActiveTab(id) {
    activeId = id;
    for (const [secId, btn] of navButtons) {
      const selected = secId === id;
      btn.setAttribute("aria-selected", String(selected));
      btn.tabIndex = selected ? 0 : -1;
    }
  }

  function syncTabFromScroll() {
    if (!bodyEl || !currentSections.length || Date.now() < lockUntil) return;
    const maxScroll = bodyEl.scrollHeight - bodyEl.clientHeight;
    if (maxScroll <= 2) return;
    if (bodyEl.scrollTop + bodyEl.clientHeight >= bodyEl.scrollHeight - 8) {
      setActiveTab(currentSections[currentSections.length - 1].id);
      return;
    }
    const baseTop = bodyEl.getBoundingClientRect().top;
    const trigger = Math.max(48, bodyEl.clientHeight * 0.35);
    let picked = currentSections[0].id;
    for (const sec of currentSections) {
      const node = sectionEls.get(sec.id);
      if (!node) continue;
      if (node.getBoundingClientRect().top - baseTop <= trigger) {
        picked = sec.id;
      }
    }
    setActiveTab(picked);
  }

  function scrollToSection(id) {
    setActiveTab(id);
    if (!bodyEl) return;
    const target = sectionEls.get(id);
    if (!target) return;
    const maxScroll = Math.max(0, bodyEl.scrollHeight - bodyEl.clientHeight);
    if (maxScroll <= 2) return;
    const delta = target.getBoundingClientRect().top - bodyEl.getBoundingClientRect().top - 12;
    const nextTop = Math.max(0, Math.min(maxScroll, bodyEl.scrollTop + delta));
    const reduced = window.matchMedia?.("(prefers-reduced-motion: reduce)")?.matches;
    lockUntil = reduced ? 0 : Date.now() + 450;
    bodyEl.scrollTo({ top: nextTop, behavior: reduced ? "auto" : "smooth" });
  }

  function draw() {
    const prevScroll = bodyEl ? bodyEl.scrollTop : 0;
    dialog.replaceChildren();

    currentSections = opts.sections
      ? opts.sections(draw).filter((s) => s.items.length > 0)
      : [{ id: "general", label: t("settings_tab_general"), items: createGeneralSettingsItems(opts, draw) }];
    if (currentSections.length && !currentSections.some((s) => s.id === activeId)) {
      activeId = currentSections[0].id;
    }

    const title = el("h2", "", t("settings"));
    title.id = "settings-heading";
    const closeBtn = createIconButton({
      icon: "close",
      title: t("close"),
      variant: "ghost",
      size: "md",
      onClick: () => dialog.close(),
    });
    const showTabs = currentSections.length > 1;
    dialog.dataset.wide = currentSections.length >= 3 ? "1" : "0";
    headerEl = el("div", "dialog-header", title, closeBtn);
    dialog.append(headerEl);

    navButtons = new Map();
    tabbarEl = null;
    if (showTabs) {
      const nav = el("nav", "tabs");
      nav.setAttribute("role", "tablist");
      nav.setAttribute("aria-label", t("settings"));
      const tabBtns = currentSections.map((sec, idx) => {
        const selected = sec.id === activeId;
        const btn = el("button", "", sec.label);
        btn.type = "button";
        btn.setAttribute("role", "tab");
        btn.setAttribute("aria-selected", String(selected));
        btn.tabIndex = selected ? 0 : -1;
        btn.addEventListener("click", () => scrollToSection(sec.id));
        btn.addEventListener("keydown", (event) => {
          if (event.key !== "ArrowRight" && event.key !== "ArrowLeft") return;
          event.preventDefault();
          const next = (idx + (event.key === "ArrowRight" ? 1 : currentSections.length - 1)) % currentSections.length;
          scrollToSection(currentSections[next].id);
          tabBtns[next]?.focus();
        });
        navButtons.set(sec.id, btn);
        return btn;
      });
      nav.append(...tabBtns);
      tabbarEl = el("div", "panel-bar settings-tabbar", nav);
      tabbarEl.hidden = true;
      dialog.append(tabbarEl);
    }

    sectionEls = new Map();
    const sectionNodes = currentSections.map((sec) => {
      const list = el("div", "list-card settings-list", ...sec.items);
      const wrap = showTabs
        ? el("section", "settings-section", el("h3", "settings-section-title", sec.label), list)
        : el("section", "settings-section", list);
      wrap.dataset.section = sec.id;
      sectionEls.set(sec.id, wrap);
      return wrap;
    });

    const body = el("div", "dialog-body settings-body", ...sectionNodes);
    const unlock = () => { lockUntil = 0; };
    body.addEventListener("wheel", unlock, { passive: true });
    body.addEventListener("touchstart", unlock, { passive: true });
    body.addEventListener("pointerdown", unlock, { passive: true });
    body.addEventListener("scroll", () => {
      if (scrollRaf) return;
      scrollRaf = window.requestAnimationFrame(() => {
        scrollRaf = 0;
        syncTabFromScroll();
      });
    }, { passive: true });
    bodyEl = body;
    dialog.append(body);

    if (prevScroll > 0) {
      body.scrollTop = prevScroll;
      syncTabFromScroll();
    }
    scheduleAdaptiveTabs();
  }

  dialog.tabIndex = -1;
  draw();
  if (!dialog.open) {
    dialog.showModal();
    dialog.focus();
  }
  scheduleAdaptiveTabs();
  const cleanup = () => {
    window.removeEventListener("resize", scheduleAdaptiveTabs);
    if (layoutRaf) {
      window.cancelAnimationFrame(layoutRaf);
      layoutRaf = 0;
    }
    if (activeCleanups.get(dialog) === cleanup) activeCleanups.delete(dialog);
  };
  activeCleanups.set(dialog, cleanup);
  window.addEventListener("resize", scheduleAdaptiveTabs);
  dialog.addEventListener("close", cleanup, { once: true });
}
