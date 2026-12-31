const NS = "http://www.w3.org/2000/svg";

const paths = {
  shield: "M12 3.5 5 6.5v5.5c0 4.5 3 7.5 7 8.5 4-1 7-4 7-8.5V6.5L12 3.5Z",
  globe: "M21 12a9 9 0 1 1-18 0 9 9 0 0 1 18 0ZM3.5 12h17M12 3c2.1 2.5 3.2 5.5 3.2 9S14.1 18.5 12 21c-2.1-2.5-3.2-5.5-3.2-9S9.9 5.5 12 3Z",
  server: "M5 4.5h14a1 1 0 0 1 1 1v5H4v-5a1 1 0 0 1 1-1ZM4 14h16v5a1 1 0 0 1-1 1H5a1 1 0 0 1-1-1v-5Zm3-6.5h2m-2 9.5h2",
  terminal: "M4 5.5h16a1 1 0 0 1 1 1v11a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1v-11a1 1 0 0 1 1-1ZM8 10l3 2.5L8 15m5 0h3",
  device: "M3.5 4.5h17v12h-17zM8 20h8m-4-3.5V20",
  sliders: "M4 7h6m4 0h6M4 17h4m4 0h8M14 7a2 2 0 1 1-4 0 2 2 0 0 1 4 0ZM12 17a2 2 0 1 1-4 0 2 2 0 0 1 4 0Z",
  refresh: "M19.5 5.5v4.5H15M4.5 18.5V14H9m10.1-4.8A7.2 7.2 0 0 0 6.2 7m-1.3 7.8A7.2 7.2 0 0 0 17.8 17",
  plus: "M12 6v12M6 12h12",
  chevron: "m7.5 10 4.5 4.5L16.5 10",
  copy: "M8.5 8.5h11v11h-11zM5.5 15.5h-1v-11h11v1",
  external: "M14 4.5h5.5V10m0-5.5L10.5 13.5M10 5H5.5a1 1 0 0 0-1 1v12.5a1 1 0 0 0 1 1H18a1 1 0 0 0 1-1V14",
  link: "M10 13a4.5 4.5 0 0 0 6.36.54l2.5-2.5a4.5 4.5 0 0 0-6.36-6.36l-1.43 1.43M14 11a4.5 4.5 0 0 0-6.36-.54l-2.5 2.5a4.5 4.5 0 0 0 6.36 6.36l1.42-1.42",
  share: "M20.5 5.5a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0ZM8.5 12a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0ZM20.5 18.5a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0ZM8.2 10.8l7.6-4.1M8.2 13.2l7.6 4.1",
  unlink: "M10 13a4.5 4.5 0 0 0 6.36.54l2.5-2.5a4.5 4.5 0 0 0-6.36-6.36l-1.43 1.43M14 11a4.5 4.5 0 0 0-6.36-.54l-2.5 2.5a4.5 4.5 0 0 0 6.36 6.36l1.42-1.42M3.5 3.5 20.5 20.5",
  edit: "M15.8 5.2a2.1 2.1 0 0 1 3 3L8.5 18.5 4.5 19.5l1-4Z",
  settings: "M10.325 4.317c.426-1.756 2.924-1.756 3.35 0a1.724 1.724 0 0 0 2.573 1.066c1.543-.94 3.31.826 2.37 2.37a1.724 1.724 0 0 0 1.065 2.572c1.756.426 1.756 2.924 0 3.35a1.724 1.724 0 0 0-1.066 2.573c.94 1.543-.826 3.31-2.37 2.37a1.724 1.724 0 0 0-2.572 1.065c-.426 1.756-2.924 1.756-3.35 0a1.724 1.724 0 0 0-2.573-1.066c-1.543.94-3.31-.826-2.37-2.37a1.724 1.724 0 0 0-1.065-2.572c-1.756-.426-1.756-2.924 0-3.35a1.724 1.724 0 0 0 1.066-2.573c-.94-1.543.826-3.31 2.37-2.37c1 .608 2.296.07 2.572-1.065Z M12 15a3 3 0 1 0 0-6a3 3 0 0 0 0 6Z",
  console: "M4 4.5h6.5a1 1 0 0 1 1 1v13a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1v-13a1 1 0 0 1 1-1ZM14.5 4.5H20a1 1 0 0 1 1 1V10a1 1 0 0 1-1 1h-5.5a1 1 0 0 1-1-1V5.5a1 1 0 0 1 1-1ZM14.5 14H20a1 1 0 0 1 1 1v3.5a1 1 0 0 1-1 1h-5.5a1 1 0 0 1-1-1V15a1 1 0 0 1 1-1Z",
  home: "M4.5 10.5 12 4l7.5 6.5V19a1 1 0 0 1-1 1H14v-5h-4v5H5.5a1 1 0 0 1-1-1v-8.5Z",
  check: "m5 13 4 4L19 7",
  alert: "m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3ZM12 9v4m0 4h.01",
  xCircle: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM9.2 9.2l5.6 5.6m0-5.6-5.6 5.6",
  clock: "M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18ZM12 7.5V12l3 2",
  swap: "m16 3 4 4-4 4M20 7H4m4 14-4-4 4-4M4 17h16",
  cornerRight: "M5 5v4a3 3 0 0 0 3 3h11M15.5 8.5 19 12l-3.5 3.5",
  close: "M17.5 6.5 6.5 17.5M6.5 6.5l11 11",
  maximize: "M15 4.5h4.5V9M9 19.5H4.5V15M19.5 4.5 14 10M4.5 19.5 10 14",
  minimize: "M14 10h4.5V5.5M10 14H5.5v4.5M18.5 5.5 14 10M5.5 18.5 10 14",
  search: "M11 19a8 8 0 1 0 0-16 8 8 0 0 0 0 16Zm10 2-4.35-4.35",
  list: "M8.5 6.5h11M8.5 12h11M8.5 17.5h11M4.5 6.5h.01M4.5 12h.01M4.5 17.5h.01",
  cards: "M4.7 3.5h4.6a1.2 1.2 0 0 1 1.2 1.2v4.6a1.2 1.2 0 0 1-1.2 1.2H4.7a1.2 1.2 0 0 1-1.2-1.2V4.7a1.2 1.2 0 0 1 1.2-1.2Zm10 0h4.6a1.2 1.2 0 0 1 1.2 1.2v4.6a1.2 1.2 0 0 1-1.2 1.2h-4.6a1.2 1.2 0 0 1-1.2-1.2V4.7a1.2 1.2 0 0 1 1.2-1.2Zm-10 10h4.6a1.2 1.2 0 0 1 1.2 1.2v4.6a1.2 1.2 0 0 1-1.2 1.2H4.7a1.2 1.2 0 0 1-1.2-1.2v-4.6a1.2 1.2 0 0 1 1.2-1.2Zm10 0h4.6a1.2 1.2 0 0 1 1.2 1.2v4.6a1.2 1.2 0 0 1-1.2 1.2h-4.6a1.2 1.2 0 0 1-1.2-1.2v-4.6a1.2 1.2 0 0 1 1.2-1.2Z",
  collapse: "M5 12h14M8.5 5.5 12 9l3.5-3.5M8.5 18.5 12 15l3.5 3.5",
  activity: "M3.5 12h3.5l2.5-6.5 4.5 13 3-6.5h3.5",
  gauge: "M6.3 17.7a8 8 0 1 1 11.4 0M12 13.2l3.4-4",
  trash: "M4.5 6.5h15M9.5 4h5M7.5 6.5v12a1 1 0 0 0 1 1h7a1 1 0 0 0 1-1v-12M10 10.5v5m4-5v5",
  window: "M4 4h16a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2Zm10 0v4m4-4v4M2 8h20",
  info: "M12 2a10 10 0 1 0 0 20 10 10 0 0 0 0-20Zm0 14v-4m0-4h.01",
  user: "M19 20.5v-2a4 4 0 0 0-4-4H9a4 4 0 0 0-4 4v2M16 7.5a4 4 0 1 1-8 0 4 4 0 0 1 8 0Z",
  users: "M16 20v-1.8a3.6 3.6 0 0 0-3.6-3.6H6.6A3.6 3.6 0 0 0 3 18.2V20M13 8a3.5 3.5 0 1 1-7 0 3.5 3.5 0 0 1 7 0Zm8 12v-1.8a3.6 3.6 0 0 0-2.6-3.45M15.4 4.6a3.5 3.5 0 0 1 0 6.8",
  lock: "M6.5 11h11a1.5 1.5 0 0 1 1.5 1.5V19a1.5 1.5 0 0 1-1.5 1.5h-11A1.5 1.5 0 0 1 5 19v-6.5A1.5 1.5 0 0 1 6.5 11ZM8 11V7.5a4 4 0 0 1 8 0V11",
};

const osPaths = {
  windows: "M2.5 2.5h8.8v8.8H2.5zm10.2 0h8.8v8.8h-8.8zm-10.2 10.2h8.8v8.8H2.5zm10.2 0h8.8v8.8h-8.8z",
  macos: "M14.95 5.45c.8-1 1.35-2.35 1.2-3.7-1.15.05-2.55.77-3.35 1.75-.72.84-1.35 2.2-1.18 3.5 1.3.1 2.55-.65 3.33-1.55ZM12 8.2C10.5 8.2 9.7 7.4 8.2 7.4 5.2 7.4 3.8 10.1 3.8 13c0 4.5 2.6 9.1 5 9.1 1.4 0 2-.9 3.2-.9s1.8.9 3.2.9c1.9 0 4-2.9 4.8-5.2-.2-.1-2.9-1.2-2.9-4.1 0-2.6 2.1-3.8 2.2-3.9C18.1 7.3 16.7 7.4 15.8 7.4 14.3 7.4 13.5 8.2 12 8.2Z",
  android: "M6.6 8.3 4.6 4.8a.9.9 0 1 1 1.55-.9l2.05 3.55A9.6 9.6 0 0 1 12 6.7c1.35 0 2.65.27 3.8.75l2.05-3.55a.9.9 0 1 1 1.55.9l-2 3.5A9.2 9.2 0 0 1 21.5 16v2.3a1.2 1.2 0 0 1-1.2 1.2H3.7a1.2 1.2 0 0 1-1.2-1.2V16c0-3.25 1.6-6.1 4.1-7.7ZM8.3 13a1.3 1.3 0 1 0 0 2.6 1.3 1.3 0 0 0 0-2.6Zm7.4 0a1.3 1.3 0 1 0 0 2.6 1.3 1.3 0 0 0 0-2.6Z",
  linux: "M12 2c-2.85 0-4.7 1.85-4.7 4.75 0 1.3-.55 2.4-1.65 3.9-1.1 1.65-1.85 3.35-1.85 5.2 0 2.25 1.2 4 3.05 4.95-.32.45-.32 1.2.32 1.52.88.44 2.3.32 3.28-.1.54.1.98.1 1.55.1s1.01 0 1.55-.1c.98.42 2.4.54 3.28.1.64-.32.64-1.07.32-1.52 1.85-.95 3.05-2.7 3.05-4.95 0-1.85-.75-3.55-1.85-5.2-1.1-1.5-1.65-2.6-1.65-3.9C16.7 3.85 14.85 2 12 2Zm-1.85 3.3a1 1 0 1 1 0 2 1 1 0 0 1 0-2Zm3.7 0a1 1 0 1 1 0 2 1 1 0 0 1 0-2ZM10.25 7.7 12 9.25l1.75-1.55-1.75-.85-1.75.85ZM12 10.75c-2.4 0-3.9 2.25-3.9 5.05 0 2.6 1.5 4.25 3.9 4.25s3.9-1.65 3.9-4.25c0-2.8-1.5-5.05-3.9-5.05Z",
};

const osTitles = {
  windows: "Windows",
  macos: "macOS",
  linux: "Linux",
  android: "Android",
};

const osIconCache = new Map();
const iconCache = new Map();

/**
 * Monochrome operating system icon SVG.
 * @param {"windows" | "macos" | "linux" | "android"} os
 */
export function osIcon(os) {
  const key = osPaths[os] ? os : "linux";
  let proto = osIconCache.get(key);
  if (!proto) {
    proto = document.createElementNS(NS, "svg");
    proto.setAttribute("viewBox", "0 0 24 24");
    proto.setAttribute("fill", "currentColor");
    proto.setAttribute("aria-hidden", "true");
    proto.setAttribute("class", "icon os-icon");
    const path = document.createElementNS(NS, "path");
    path.setAttribute("d", osPaths[key]);
    if (key === "linux" || key === "android") path.setAttribute("fill-rule", "evenodd");
    proto.append(path);
    osIconCache.set(key, proto);
  }
  return /** @type {SVGSVGElement} */ (proto.cloneNode(true));
}

/**
 * Encapsulated OS icon badge with optional fallback glyph, local theme tint, and hover details.
 * @param {"windows" | "macos" | "linux" | "android" | null | undefined} os
 * @param {"server" | "device" | false | {
 *   fallback?: "server" | "device" | false,
 *   local?: boolean,
 *   prefix?: string,
 *   fallbackTitle?: string,
 * }} [opts]
 * @param {string} [fallbackTitle]
 */
export function osBadge(os, opts = false, fallbackTitle = "") {
  const cfg = typeof opts === "object" && opts !== null
    ? opts
    : { fallback: opts, fallbackTitle };
  const fallback = cfg.fallback ?? false;
  const local = !!cfg.local;
  const prefix = cfg.prefix ? String(cfg.prefix).trim() : "";
  const fbTitle = cfg.fallbackTitle ?? fallbackTitle;

  if (os && osTitles[os]) {
    const tag = document.createElement("span");
    tag.className = local ? "host-os-tag is-local" : "host-os-tag";
    const label = prefix ? `${prefix} · ${osTitles[os]}` : osTitles[os];
    tag.title = label;
    tag.setAttribute("aria-label", label);
    tag.append(osIcon(os));
    return tag;
  }
  if (!fallback) return null;
  const tag = document.createElement("span");
  tag.className = local ? "host-os-tag is-fallback is-local" : "host-os-tag is-fallback";
  const label = prefix || fbTitle;
  if (label) {
    tag.title = label;
    tag.setAttribute("aria-label", label);
  } else {
    tag.setAttribute("aria-hidden", "true");
  }
  const svg = icon(fallback === "device" ? "device" : "server");
  svg.classList.add("os-icon");
  tag.append(svg);
  return tag;
}

/**
 * Target-host OS pill (shown only when a remote/LAN target host OS is genuinely detected).
 * @param {"windows" | "linux" | "macos" | "android" | null | undefined} os
 * @param {string} [prefix]
 */
export function targetOsPill(os, prefix = "") {
  if (!os || !osTitles[os]) return null;
  const pill = document.createElement("span");
  pill.className = "target-os-pill";
  const label = prefix ? `${prefix} · ${osTitles[os]}` : osTitles[os];
  pill.title = label;
  pill.setAttribute("aria-label", label);
  pill.append(osIcon(os), document.createTextNode(osTitles[os]));
  return pill;
}

/** @param {keyof typeof paths | "more"} name */
export function icon(name) {
  const key = name === "more" || paths[name] ? name : "server";
  let proto = iconCache.get(key);
  if (!proto) {
    proto = document.createElementNS(NS, "svg");
    proto.setAttribute("viewBox", "0 0 24 24");
    proto.setAttribute("aria-hidden", "true");
    proto.setAttribute("class", "icon");
    if (key === "more") {
      proto.setAttribute("fill", "currentColor");
      proto.setAttribute("stroke", "none");
      for (const cx of ["6.5", "12", "17.5"]) {
        const c = document.createElementNS(NS, "circle");
        c.setAttribute("cx", cx);
        c.setAttribute("cy", "12");
        c.setAttribute("r", "1.35");
        proto.append(c);
      }
    } else {
      proto.setAttribute("fill", "none");
      proto.setAttribute("stroke", "currentColor");
      proto.setAttribute("stroke-width", "1.6");
      proto.setAttribute("stroke-linecap", "round");
      proto.setAttribute("stroke-linejoin", "round");
      const path = document.createElementNS(NS, "path");
      path.setAttribute("d", paths[key]);
      proto.append(path);
    }
    iconCache.set(key, proto);
  }
  return /** @type {SVGSVGElement} */ (proto.cloneNode(true));
}

/**
 * Update an icon button's icon(s) and accessible tooltip/label.
 * @param {HTMLButtonElement} btn
 * @param {keyof typeof paths | "more"} name
 * @param {string} title
 * @param {boolean} [dropdown]
 */
export function setIconButton(btn, name, title, dropdown = false) {
  const nodes = [icon(name)];
  if (dropdown) {
    const caret = icon("chevron");
    caret.classList.add("dropdown-caret");
    nodes.push(caret);
  }
  btn.replaceChildren(...nodes);
  btn.title = title;
  btn.setAttribute("aria-label", title);
}

/**
 * Unified icon button component shared across all Fesen surfaces.
 * @param {{
 *   icon: keyof typeof paths | "more",
 *   title: string,
 *   label?: string,
 *   variant?: "solid" | "ghost",
 *   size?: "sm" | "md" | "lg",
 *   tone?: "default" | "accent" | "muted",
 *   dropdown?: boolean,
 *   active?: boolean,
 *   spinning?: boolean,
 *   className?: string,
 *   onClick?: (event: MouseEvent) => void,
 * }} opts
 */
export function createIconButton(opts) {
  const btn = document.createElement("button");
  btn.type = "button";
  const variant = opts.variant === "solid" ? "solid" : "ghost";
  const size = opts.size === "lg" ? "lg" : opts.size === "sm" ? "sm" : "md";
  const classes = ["icon-btn", variant, size];
  if (opts.tone === "accent") classes.push("accent");
  else if (opts.tone === "muted") classes.push("muted");
  if (opts.dropdown) classes.push("dropdown");
  if (opts.active) classes.push("is-active");
  if (opts.spinning) classes.push("spinning");
  if (opts.className) classes.push(opts.className);
  btn.className = classes.join(" ");
  setIconButton(btn, opts.icon, opts.title, !!opts.dropdown);
  if (opts.label) btn.setAttribute("aria-label", opts.label);
  if (opts.dropdown) {
    btn.setAttribute("aria-haspopup", "menu");
    btn.setAttribute("aria-expanded", "false");
  }
  if (opts.onClick) btn.addEventListener("click", opts.onClick);
  return btn;
}

const GEN_BARS = [
  [8, 9, 48, 10],
  [8, 27, 20, 10],
  [36, 27, 20, 10],
  [8, 45, 20, 10],
  [36, 45, 20, 10],
];

/**
 * Pure Gen (☶) geometric brand mark.
 * @param {"idle" | "connecting" | "ready" | "active"} [state]
 */
export function brandMark(state = "active") {
  const svg = document.createElementNS(NS, "svg");
  svg.setAttribute("viewBox", "0 0 64 64");
  svg.setAttribute("fill", "currentColor");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("class", "brand-mark");
  svg.setAttribute("data-state", state === "ready" ? "active" : state);
  for (const [x, y, width, height] of GEN_BARS) {
    const rect = document.createElementNS(NS, "rect");
    rect.setAttribute("x", String(x));
    rect.setAttribute("y", String(y));
    rect.setAttribute("width", String(width));
    rect.setAttribute("height", String(height));
    rect.setAttribute("rx", "2");
    svg.append(rect);
  }
  return svg;
}

/**
 * Brand mark state controller (idle dimmed / connecting pulse / active solid).
 * @param {"idle" | "connecting" | "active"} [initialState]
 */
export function createTrigram(initialState = "idle") {
  const el = brandMark(initialState);
  let state = initialState;

  /**
   * @param {"idle" | "connecting" | "active"} nextState
   * @param {boolean} [_instant]
   */
  function setState(nextState, _instant = false) {
    if (nextState === state) return;
    state = nextState;
    el.setAttribute("data-state", nextState);
  }

  return {
    el,
    setState,
    destroy() {},
  };
}
