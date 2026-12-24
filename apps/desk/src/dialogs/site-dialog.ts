import { invoke } from "@tauri-apps/api/core";
import { failure, t } from "../i18n";
import { probes } from "../model/probes";
import { icon, setIconButton } from "../../../../packages/ui/icons.js";

const dialog = document.querySelector<HTMLDialogElement>("#site-dialog")!;
const stage = dialog.querySelector<HTMLElement>("#site-stage")!;
const dot = dialog.querySelector<HTMLElement>("#site-dot")!;
const note = dialog.querySelector<HTMLElement>("#site-result")!;
const address = dialog.querySelector<HTMLElement>("#site-url")!;
const close = dialog.querySelector<HTMLButtonElement>("#site-close")!;
const retry = dialog.querySelector<HTMLButtonElement>("#site-retry")!;
const expand = dialog.querySelector<HTMLButtonElement>("#site-expand")!;

let expanded = false;
let attempt = 0;
let sequence = Date.now();
let invalidate: (() => boolean) | undefined;
let previewScope: typeof probes | undefined;

function setBtn(btn: HTMLButtonElement, name: Parameters<typeof icon>[0], label: string) {
  setIconButton(btn, name, label);
}

function syncExpandBtn() {
  dialog.classList.toggle("expanded", expanded);
  setBtn(expand, expanded ? "minimize" : "maximize", t(expanded ? "restore_window" : "expand_window"));
}

setBtn(close, "close", t("close"));
setBtn(retry, "refresh", t("retry"));
syncExpandBtn();

close.onclick = () => dialog.close();
expand.onclick = () => {
  expanded = !expanded;
  syncExpandBtn();
  requestAnimationFrame(move);
};

dialog.tabIndex = -1;
dialog.addEventListener("click", (event) => {
  if (event.target === dialog) dialog.close();
});

const bounds = () => {
  const r = stage.getBoundingClientRect();
  const s = devicePixelRatio;
  return [r.x, r.y, r.width, r.height].map((n) => Math.max(0, Math.round(n * s)));
};
const action = (op: string, id: number, extra = {}) =>
  invoke<string>("site_view", { op, attempt: id, ...extra });
const stop = () => {
  const id = attempt;
  attempt = 0;
  if (id) void action("close", id).catch(() => {});
};
const move = () => { if (attempt) void action("move", attempt, { bounds: bounds() }).catch(() => {}); };
new ResizeObserver(move).observe(stage);
window.addEventListener("resize", move);
window.visualViewport?.addEventListener("resize", move);
dialog.onclose = () => {
  if (!dialog.open) {
    stop();
    invalidate = undefined;
    previewScope = undefined;
    if (expanded) { expanded = false; syncExpandBtn(); }
  }
};

function setState(state: "loading" | "ok" | "problem", text: string) {
  dot.setAttribute("data-state", state);
  dot.title = text;
  dot.setAttribute("aria-label", text);
  note.className = state === "problem" ? "site-status problem" : "site-status";
  note.textContent = state === "loading" ? text : "";
}

export function checkSiteDialog() {
  if (!dialog.open || !invalidate) return;
  const available = invalidate();
  const changed = previewScope && previewScope !== probes;
  if (available && !changed && !retry.disabled) return;
  stop();
  const reason = available ? t("preview_reconnect") : failure("offline");
  stage.textContent = reason;
  setState("problem", reason);
  retry.disabled = !available;
  previewScope = undefined;
}

type Target = { id: string; owner: string | null; ip: string; port: number };
export function showSiteDialog(
  target: Target,
  access: string,
  valid: () => boolean,
  report: (result: "visible" | { error: string }) => void,
  accessPort?: number,
  onOpenExternal?: () => void,
) {
  stop();
  invalidate = valid;
  retry.disabled = false;
  expanded = false;
  syncExpandBtn();
  const original = `http://${access}:${accessPort ?? target.port}/`;
  address.textContent = original;
  address.title = original;
  dialog.showModal();
  dialog.focus();
  async function load() {
    stop();
    previewScope = target.owner ? probes : undefined;
    if (!valid()) { checkSiteDialog(); return; }
    const id = ++sequence;
    attempt = id;
    const current = () => dialog.open && attempt === id && valid();
    setState("loading", t("page_loading"));
    stage.textContent = "";
    retry.classList.add("spinning");
    try {
      const url = await invoke<string>("open_site", { ...target, attempt: id, bounds: bounds() });
      if (!current()) return;
      address.textContent = url;
      address.title = url;
      move();
      const until = Date.now() + 16000;
      while (current() && Date.now() < until) {
        const outcome = await action("inspect", id, { url });
        if (!current()) return;
        if (outcome === "visible") {
          setState("ok", t("page_visible"));
          report("visible");
          return;
        }
        if (outcome !== "loading") throw outcome;
        await new Promise((resolve) => setTimeout(resolve, 300));
      }
      if (current()) throw "page_not_rendered";
    } catch (e) {
      if (!current()) return;
      stop();
      if (e === "cancelled" || e === "closed") { dialog.close(); return; }
      const error = typeof e === "string" ? e : "browser_failed";
      if (error === "preview_redirect_blocked") {
        const box = document.createElement("div");
        box.className = "site-error-box";
        const strip = document.createElement("div");
        strip.className = "flow-strip";
        const from = document.createElement("span");
        from.className = "flow-node";
        from.textContent = `${access}:${accessPort ?? target.port}`;
        const arrow = document.createElement("span");
        arrow.className = "flow-arrow";
        arrow.textContent = "↗";
        const to = document.createElement("span");
        to.className = "flow-node";
        to.textContent = t("preview_redirect_blocked");
        strip.append(from, arrow, to);
        box.append(strip);
        if (onOpenExternal) {
          const openBtn = document.createElement("button");
          openBtn.type = "button";
          openBtn.className = "button primary";
          openBtn.textContent = t("open_browser");
          openBtn.addEventListener("click", () => { dialog.close(); onOpenExternal(); });
          box.append(openBtn);
        }
        stage.replaceChildren(box);
      } else {
        stage.textContent = failure(error);
      }
      setState("problem", t("unavailable"));
      report({ error });
    } finally {
      if (!attempt || attempt === id) retry.classList.remove("spinning");
    }
  }
  retry.onclick = () => void load();
  void load();
}

export function refreshSiteDialogI18n() {
  setBtn(close, "close", t("close"));
  setBtn(retry, "refresh", t("retry"));
  syncExpandBtn();
}
