import { createIconButton, osBadge, targetOsPill } from "./icons.js";
import { closePopoverMenu, openPopoverMenu } from "./popover.js";
import {
  commonScope,
  effectiveKind,
  formatEndpoint,
  formatRanges,
  groupByHost,
  meaningfulHostName,
  resolveHostOs,
  scopeBadge,
  singleIp,
} from "./host-card.js";

function el(tag, cls = "", ...children) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  node.append(...children);
  return node;
}

/**
 * Shared Server Administration Workspace component.
 * Driven purely by an injected transport (fetch in Web /admin/, core IPC in Client).
 * Renders an identical unified `.panel-bar` + `.panel-body` across Client and Web `/admin/`.
 * @param {{
 *   t: (k: string) => string,
 *   isZh: () => boolean,
 *   failure: (code: unknown) => string,
 *   transport: {
 *     session: () => Promise<any>,
 *     action: (body: Record<string, unknown>) => Promise<void>,
 *   },
 *   dialog: HTMLDialogElement,
 *   getContext?: () => {
 *     member?: string | null,
 *     machineId?: string,
 *     deviceId?: string | null,
 *   },
 *   onData?: (data: any) => void,
 *   onPasswordChanged?: () => void,
 *   onUnauthorized?: () => void,
 * }} opts
 */
export function createAdminWorkspace(opts) {
  const { t, isZh, failure, transport, dialog } = opts;
  let data = null;
  let tab = 0; // 0=members, 1=devices, 2=services
  let loading = false;
  let errorText = "";

  const onUpdateListeners = new Set();
  const emitUpdate = () => { for (const fn of onUpdateListeners) fn(); };

  function getTabIndex() { return tab; }
  function setTabIndex(index) {
    tab = index;
    closePopoverMenu();
    emitUpdate();
  }

  function getData() { return data; }

  async function refresh({ throwOnError = false } = {}) {
    if (loading) {
      if (throwOnError) throw new Error(t("busy"));
      return;
    }
    loading = true;
    errorText = "";
    emitUpdate();
    try {
      data = await transport.session();
      opts.onData?.(data);
    } catch (err) {
      if (err === "unauthorized" || err?.status === 401) {
        data = null;
        opts.onUnauthorized?.();
      } else {
        errorText = err instanceof Error ? err.message : failure(err);
      }
      if (throwOnError) throw err;
    } finally {
      loading = false;
      emitUpdate();
    }
  }

  function openJoinDialog() {
    if (!data?.link) return;
    const host = (() => {
      try { return new URL(new URL(data.link).searchParams.get("server")).host; }
      catch { return ""; }
    })();
    const title = el("h2", "", t("join"));
    title.id = "editor-title";
    const closeBtn = createIconButton({
      icon: "close",
      title: t("close"),
      variant: "ghost",
      size: "md",
      onClick: () => dialog.close(),
    });
    const header = el("div", "dialog-header", title, closeBtn);

    const textarea = el("textarea", "join-address");
    textarea.readOnly = true;
    textarea.rows = 2;
    textarea.spellcheck = false;
    textarea.value = data.link;
    textarea.setAttribute("aria-label", t("join"));

    const body = el("div", "dialog-body",
      ...(host ? [el("p", "muted mono", host)] : []),
      textarea
    );

    const copyBtn = el("button", "button primary", t("copy_link"));
    copyBtn.type = "button";
    let timer;
    copyBtn.addEventListener("click", async () => {
      try { await navigator.clipboard.writeText(data.link); }
      catch { textarea.focus(); textarea.select(); return; }
      clearTimeout(timer);
      copyBtn.textContent = t("copied");
      timer = setTimeout(() => { copyBtn.textContent = t("copy_link"); }, 1600);
    });

    const footerNodes = [];
    if (location.protocol.startsWith("http") && location.pathname.startsWith("/admin")) {
      const openLink = el("a", "button", t("open_join"));
      openLink.href = data.link;
      footerNodes.push(openLink);
    }
    footerNodes.push(copyBtn);

    dialog.tabIndex = -1;
    dialog.replaceChildren(header, body, el("div", "dialog-footer", ...footerNodes));
    if (!dialog.open) {
      dialog.showModal();
      dialog.focus();
    }
  }

  function openActionDialog(command, subject = "", meta = null) {
    const key = command.op === "enable" && !command.enabled ? "disable" : command.op;
    const danger = key === "disable" || key === "revoke" || key === "remove_device";
    const needsUser = key === "create";
    const needsCurrent = key === "change_password";
    const needsPass = key === "create" || key === "reset" || key === "change_password";

    let submitting = false;
    const title = el("h2", "", t(key));
    title.id = "editor-title";
    const closeBtn = createIconButton({
      icon: "close",
      title: t("close"),
      variant: "ghost",
      size: "md",
      onClick: () => { if (!submitting) dialog.close(); },
    });
    const header = el("div", "dialog-header", title, closeBtn);

    const body = el("div", "dialog-body");
    if (subject) {
      const statusNode = meta?.statusKey
        ? el("span", `state-dot${meta.tone ? ` ${meta.tone}` : ""}`, t(meta.statusKey))
        : null;
      body.append(el("div", "confirm-card", el("div", "confirm-head", el("span", "confirm-addr", subject), ...(statusNode ? [statusNode] : []))));
    }
    const impactMap = {
      disable: [["impact_disconnect", "is-bad"], ["impact_block_login", "is-bad"]],
      revoke: [["impact_disconnect", "is-bad"], ["impact_revoke_cred", "is-bad"], ["impact_relogin", "is-warn"]],
      remove_device: [["impact_remove_record", "is-bad"]],
      reset: [["impact_relogin", "is-warn"]],
      change_password: [["impact_other_relogin", "is-warn"]],
    };
    if (impactMap[key]) {
      body.append(el("div", "impact-strip", ...impactMap[key].map(([ck, cls]) => el("span", `impact-chip ${cls}`, t(ck)))));
    }

    let userInput = null;
    if (needsUser) {
      userInput = el("input");
      Object.assign(userInput, { name: "username", required: true, maxLength: 64, autocomplete: "off", pattern: "[A-Za-z0-9._\\-]+" });
      body.append(el("label", "", t("account"), userInput));
    }
    let currentInput = null;
    if (needsCurrent) {
      currentInput = el("input");
      Object.assign(currentInput, { name: "current", type: "password", required: true, minLength: 8, maxLength: 256, autocomplete: "current-password" });
      body.append(el("label", "", t("current_password"), currentInput));
    }
    let passInput = null;
    if (needsPass) {
      passInput = el("input");
      Object.assign(passInput, { name: "password", type: "password", required: true, minLength: 8, maxLength: 256, autocomplete: "new-password" });
      body.append(el("label", "", t("new_password"), passInput));
    }

    const errBox = el("p", "feedback error");
    errBox.setAttribute("role", "alert");
    errBox.hidden = true;
    body.append(errBox);

    const cancelBtn = el("button", "button", t("cancel"));
    cancelBtn.type = "button";
    cancelBtn.addEventListener("click", () => { if (!submitting) dialog.close(); });
    const submitBtn = el("button", `button ${danger ? "danger" : "primary"}`, t(key));
    submitBtn.type = "submit";
    const footer = el("div", "dialog-footer", cancelBtn, submitBtn);

    const formEl = el("form", "", header, body, footer);
    formEl.addEventListener("submit", async (e) => {
      e.preventDefault();
      if (submitting) return;
      const payload = { ...command };
      if (userInput) payload.username = userInput.value.trim();
      if (currentInput) {
        payload.current = currentInput.value;
        currentInput.value = "";
      }
      if (passInput) {
        payload.password = passInput.value;
        passInput.value = "";
      }
      submitting = true;
      dialog.dataset.busy = "1";
      submitBtn.disabled = true;
      cancelBtn.disabled = true;
      errBox.hidden = true;
      try {
        await transport.action(payload);
        dialog.close();
        if (key === "change_password" && opts.onPasswordChanged) {
          data = null;
          opts.onPasswordChanged();
          return;
        }
        await refresh();
      } catch (err) {
        if (err === "unauthorized" || err?.status === 401) {
          dialog.close();
          data = null;
          opts.onUnauthorized?.();
          return;
        }
        errBox.textContent = err instanceof Error ? err.message : failure(err);
        errBox.hidden = false;
      } finally {
        submitting = false;
        delete dialog.dataset.busy;
        submitBtn.disabled = false;
        cancelBtn.disabled = false;
      }
    });

    dialog.tabIndex = -1;
    dialog.replaceChildren(formEl);
    if (!dialog.open) {
      dialog.showModal();
      const firstInput = userInput || currentInput || passInput;
      if (firstInput) firstInput.focus();
      else dialog.focus();
    }
  }

  function entityRow(name, statusKey, tone, actions, { metaNodes = [], osType = null, fallbackOs = false, local = false, selfName = false } = {}) {
    const badge = osBadge(osType, {
      fallback: fallbackOs ? "device" : false,
      local,
      prefix: local ? t("badge_local") : "",
    });
    const nameEl = el("span", selfName ? "entity-name self" : "entity-name", name);
    const main = el("div", "entity-main", ...(badge ? [badge] : []), nameEl);
    if (metaNodes.length) {
      const metaWrap = el("span", "entity-meta-wrap");
      metaNodes.forEach((node, idx) => {
        if (idx > 0) metaWrap.append(el("span", "meta-sep", "·"));
        metaWrap.append(node);
      });
      main.append(metaWrap);
    }

    const right = el("div", "entity-actions", el("span", `state-dot${tone ? ` ${tone}` : ""}`, t(statusKey)));
    if (actions.length) {
      const more = createIconButton({
        icon: "more",
        title: `${t("configure")} · ${name}`,
        variant: "ghost",
        size: "md",
        onClick: () => openPopoverMenu(more, actions),
      });
      more.setAttribute("aria-haspopup", "menu");
      more.setAttribute("aria-expanded", "false");
      right.append(more);
    } else {
      right.append(el("span", "entity-slot"));
    }
    return el("div", "entity-row", main, right);
  }

  function buildServiceMeta(s, clean, ctx) {
    const isLocal = !!(ctx.deviceId && s.owner === ctx.deviceId);
    const currentMember = ctx.member || data?.admin || "";
    const isSelfAccount = !!(currentMember && s.member === currentMember);
    const parts = [];
    if (clean) parts.push(el("span", "service-name", clean));
    if (s.member) {
      parts.push(el("span", isSelfAccount ? "source-tag self" : "source-tag", s.member));
    }
    if (s.device) {
      parts.push(el("span", "service-name", s.device));
    }
    if (isLocal) {
      parts.push(el("span", "local-tag", t("badge_local")));
    }
    return { isLocal, isSelfAccount, parts };
  }

  function appendMetaWithSeps(container, parts) {
    parts.forEach((node, idx) => {
      if (idx > 0) container.append(el("span", "meta-sep", "·"));
      container.append(node);
    });
    return container;
  }

  function renderServices(services, ctx) {
    const wrap = el("div", "service-list");
    const zh = isZh();
    const entries = groupByHost(services, (s) => `${s.owner || s.member}:${singleIp(s)}`);
    for (const entry of entries) {
      if (!entry.grouped || entry.items.length === 1) {
        const s = entry.grouped ? entry.items[0] : entry.item;
        const kind = effectiveKind(s);
        const os = resolveHostOs([s]);
        const ip = singleIp(s);
        const clean = ip ? meaningfulHostName(s.name, ip, os) : s.name;
        const { parts } = buildServiceMeta(s, clean, ctx);
        const hostOsTag = targetOsPill(os);
        const title = el("div", "host-title-line", el("p", "endpoint", formatEndpoint(s.rules, zh)));
        if (hostOsTag) title.append(hostOsTag);
        if (kind !== "tcp") title.append(el("span", "proto-tag", kind.toUpperCase()));
        const sBadge = scopeBadge(s.scope, { zh, showGroup: true });
        if (sBadge) title.append(sBadge);
        const metaNodes = [];
        if (parts.length) {
          metaNodes.push(appendMetaWithSeps(el("div", "service-meta"), parts));
        }
        const main = el("div", "service-main", title, ...metaNodes);
        wrap.append(el("article", "service-row", main, el("span", "state-dot good", t("broadcasting"))));
        continue;
      }
      const os = resolveHostOs(entry.items);
      const first = entry.items[0];
      const clean = meaningfulHostName(first.name, entry.ip, os);
      const { parts } = buildServiceMeta(first, clean, ctx);
      const hostOsTag = targetOsPill(os);
      const sharedScope = commonScope(entry.items);
      const sharedBadge = sharedScope ? scopeBadge(sharedScope, { zh, showGroup: true }) : null;
      const title = el(
        "div",
        "host-title-line",
        el("p", "endpoint", entry.ip),
        ...(hostOsTag ? [hostOsTag] : []),
        ...(sharedBadge ? [sharedBadge] : [])
      );
      const subNodes = [];
      if (parts.length) {
        subNodes.push(appendMetaWithSeps(el("div", "service-meta"), parts));
      }
      const head = el("div", "host-head",
        el("div", "host-info", title, ...subNodes),
        el("span", "state-dot good", t("broadcasting"))
      );
      const portsWrap = el("div", "host-ports", ...entry.items.map((s) => {
        const kind = effectiveKind(s);
        const pm = el("div", "port-main",
          el("span", "port-num", `:${formatRanges(s.rules?.ports, zh)}`),
          el("span", "proto-tag", kind.toUpperCase())
        );
        if (!sharedScope) {
          const portBadge = scopeBadge(s.scope, { zh, showGroup: true });
          if (portBadge) pm.append(portBadge);
        }
        const subName = s.name !== first.name ? meaningfulHostName(s.name, entry.ip, os) : "";
        if (subName) pm.append(el("span", "port-sub", subName));
        return el("div", "port-row-wrap", el("div", "port-row", pm));
      }));
      wrap.append(el("article", "host-card", head, portsWrap));
    }
    return wrap;
  }

  function renderTabs(navEl) {
    const services = data?.services || [];
    const counts = [
      data?.users?.length ?? 0,
      data?.devices?.length ?? 0,
      services.length,
    ];
    const keys = ["members", "devices", "services"];
    if (tab >= keys.length) tab = 0;
    navEl.setAttribute("role", "tablist");
    navEl.setAttribute("aria-label", t("workspace"));
    const tabBtns = keys.map((key, idx) => {
      const b = el("button", "", t(key));
      b.type = "button";
      b.setAttribute("role", "tab");
      b.setAttribute("aria-selected", String(idx === tab));
      b.tabIndex = idx === tab ? 0 : -1;
      b.append(el("span", "count", String(counts[idx])));
      b.addEventListener("click", () => setTabIndex(idx));
      b.addEventListener("keydown", (event) => {
        if (event.key !== "ArrowRight" && event.key !== "ArrowLeft") return;
        event.preventDefault();
        const next = (idx + (event.key === "ArrowRight" ? 1 : keys.length - 1)) % keys.length;
        setTabIndex(next);
        tabBtns[next]?.focus();
      });
      return b;
    });
    navEl.replaceChildren(...tabBtns);
  }

  function buildToolbarButtons() {
    const btns = [];
    if (tab === 0) {
      btns.push(createIconButton({
        icon: "plus",
        title: t("create"),
        variant: "ghost",
        size: "md",
        onClick: () => openActionDialog({ op: "create" }),
      }));
    }
    const refreshBtn = createIconButton({
      icon: "refresh",
      title: t("refresh"),
      variant: "ghost",
      size: "md",
      spinning: loading,
      onClick: () => void refresh(),
    });
    refreshBtn.disabled = loading;
    btns.push(refreshBtn);

    const joinBtn = createIconButton({
      icon: "share",
      title: t("join"),
      variant: "ghost",
      size: "md",
      onClick: openJoinDialog,
    });
    joinBtn.disabled = !data?.link;
    btns.push(joinBtn);
    return btns;
  }

  function renderPanel({ enterPanel = false, enterBody = false } = {}) {
    const panel = el("section", enterPanel ? "panel panel-enter" : "panel");
    const ctx = opts.getContext?.() || {};

    if (data) {
      const nav = el("nav", "tabs");
      renderTabs(nav);
      const toolbar = el("div", "toolbar", ...buildToolbarButtons());
      panel.append(el("div", "panel-bar", nav, toolbar));
    }

    const body = el("div", enterBody && !enterPanel ? "panel-body panel-enter" : "panel-body");
    if (errorText) {
      const err = el("p", "feedback error panel-feedback", errorText);
      err.setAttribute("role", "alert");
      body.append(err);
    }
    if (!data) {
      if (loading || !errorText) {
        body.append(el("p", "loading", t("loading")));
      } else {
        const retryBtn = el("button", "button", t("refresh"));
        retryBtn.type = "button";
        retryBtn.addEventListener("click", () => void refresh());
        body.append(el("div", "empty", retryBtn));
      }
      panel.append(body);
      return panel;
    }

    const services = data.services || [];

    if (tab === 0) {
      const list = el("div", "list-card", ...data.users.map((u) => {
        const isSelf = u.name === data.admin;
        const menu = [];
        if (u.admin) {
          if (isSelf) {
            menu.push({
              icon: "sliders",
              label: t("change_password"),
              onSelect: () => openActionDialog({ op: "change_password" }, u.name, { statusKey: "admin", tone: "good" }),
            });
          }
        } else {
          const uMeta = { statusKey: u.disabled ? "disabled" : "enabled", tone: u.disabled ? "bad" : "good" };
          menu.push({ icon: "sliders", label: t("reset"), onSelect: () => openActionDialog({ op: "reset", username: u.name }, u.name, uMeta) });
          menu.push({
            icon: u.disabled ? "check" : "alert",
            label: t(u.disabled ? "enable" : "disable"),
            danger: !u.disabled,
            onSelect: () => openActionDialog({ op: "enable", username: u.name, enabled: u.disabled }, u.name, uMeta),
          });
        }
        return entityRow(
          u.name,
          u.disabled ? "disabled" : u.admin ? "admin" : "enabled",
          u.disabled ? "bad" : "good",
          menu,
          {
            metaNodes: isSelf ? [el("span", "source-tag self", t("source_self"))] : [],
            selfName: isSelf,
          }
        );
      }));
      if (data.users.length <= 1) list.dataset.single = "1";
      body.append(list);
    } else if (tab === 1) {
      if (!data.devices.length) {
        body.append(el("p", "empty", t("devices_empty")));
      } else {
        const isLocalDevice = (d) =>
          !!(ctx.deviceId && d.id === ctx.deviceId)
          || (!d.revoked && !!ctx.machineId && d.machine_id === ctx.machineId
            && (!ctx.member || d.member === ctx.member));
        const ordered = [...data.devices].sort((a, b) => {
          const al = isLocalDevice(a) ? 1 : 0;
          const bl = isLocalDevice(b) ? 1 : 0;
          return bl - al;
        });
        const list = el("div", "list-card", ...ordered.map((d) => {
          const local = isLocalDevice(d);
          const shortId = `#${(d.machine_id || d.id || "").slice(0, 6)}`;
          const metaNodes = [];
          if (local) metaNodes.push(el("span", "source-tag self", t("badge_local")));
          if (d.member) metaNodes.push(el("span", "entity-meta", d.member));
          if (shortId) metaNodes.push(el("span", "entity-meta", shortId));
          return entityRow(
            d.label,
            d.revoked ? "revoked" : d.online ? "online_state" : "offline_state",
            d.revoked ? "bad" : d.online ? "good" : "",
            d.revoked
              ? [{ icon: "close", label: t("remove_device"), danger: true, onSelect: () => openActionDialog({ op: "remove_device", device: d.id }, d.label, { statusKey: "revoked", tone: "bad" }) }]
              : local
                ? []
                : [{ icon: "close", label: t("revoke"), danger: true, onSelect: () => openActionDialog({ op: "revoke", device: d.id }, d.label, { statusKey: d.online ? "online_state" : "offline_state", tone: d.online ? "good" : "" }) }],
            {
              metaNodes,
              osType: d.os || null,
              fallbackOs: true,
              local,
              selfName: local,
            }
          );
        }));
        if (ordered.length <= 1) list.dataset.single = "1";
        body.append(list);
      }
    } else {
      body.append(services.length ? renderServices(services, ctx) : el("p", "empty", t("services_empty")));
    }
    panel.append(body);
    return panel;
  }

  return {
    refresh,
    getData,
    setData(next) { data = next; emitUpdate(); },
    getTabIndex,
    setTabIndex,
    openJoinDialog,
    renderTabs,
    buildToolbarButtons,
    renderPanel,
    onUpdate(fn) {
      onUpdateListeners.add(fn);
      return () => onUpdateListeners.delete(fn);
    },
  };
}
