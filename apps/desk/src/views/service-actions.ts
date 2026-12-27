import { invoke } from "@tauri-apps/api/core";
import { failure, t } from "../i18n";
import { icon } from "../../../../packages/ui/icons.js";
import { meaningfulHostName, singleIp, singlePort, singleSpan } from "../../../../packages/ui/host-card.js";
import { openPopoverMenu } from "../../../../packages/ui/popover.js";
import { edit, editor, render, request, showError, switchForwardPort } from "../app/runtime";
import { customize } from "../dialogs/access-dialog";
import { confirmRemoveShare, openAddShare, openScopeDialog } from "../dialogs/share-dialog";
import { showSiteDialog } from "../dialogs/site-dialog";
import { accessIpFor, addresses, effectiveKind, kindBadgeText, mapsForService, toInt, toIp } from "../model/net";
import { forwardFor, forwardsOfService, labelFor, probes, serviceKey, state } from "../model/state";
import type { IconName, LocalForwardStatus, MenuEntry, Offering, Probe, Share, Status } from "../model/types";
import { button, el, field, notify, str, submit } from "../ui/dom";
import { tool } from "../ui/dom";

export async function testConnection(service: Offering, ip: string, port: number) {
  const key = serviceKey(service);
  const previous = probes.get(key);
  if (state.busy || !state.status?.online || (previous && previous.result === undefined)) return;
  const kind = effectiveKind(service);
  const current: Probe = { ip, port, access: accessIpFor(service.id, ip, state.status), kind, prev: previous?.result };
  probes.set(key, current);
  render(true);
  try {
    const reply = await request({ op: "test_connection", id: service.id, ip, port }, false);
    if (probes.get(key) !== current) return;
    if (!reply.online || reply.network_generation !== state.status?.network_generation) {
      probes.delete(key);
      render(true);
      return;
    }
    const outcome = reply.probe;
    const httpStatus = outcome?.http_status ?? reply.http_status;
    current.result = kind === "http" && httpStatus === undefined
      ? { error: "http_invalid" }
      : {
        httpStatus,
        rttMs: outcome?.rtt_ms,
        hostOs: outcome?.host_os,
        detail: outcome?.detail,
      };
  } catch (error) {
    current.result = { error: typeof error === "string" ? error : "internal" };
  }
  current.prev = undefined;
  if (probes.get(key) === current) render(true);
}

export function testHostServices(items: Offering[]) {
  if (state.busy || !state.status?.online) return;
  const batch = probes;
  const tasks: { service: Offering; ip: string; port: number }[] = [];
  for (const service of items) {
    const ip = singleIp(service);
    const port = singlePort(service);
    if (ip && port) tasks.push({ service, ip, port });
  }
  let cursor = 0;
  const workers = Math.min(4, tasks.length);
  for (let i = 0; i < workers; i++) {
    void (async () => {
      while (batch === probes && cursor < tasks.length) {
        const next = tasks[cursor++]!;
        await testConnection(next.service, next.ip, next.port);
      }
    })();
  }
}

function probeSpinner(): SVGSVGElement {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("fill", "none");
  svg.setAttribute("class", "icon probe-spinner");
  svg.setAttribute("aria-hidden", "true");
  const track = document.createElementNS(ns, "circle");
  track.setAttribute("cx", "12");
  track.setAttribute("cy", "12");
  track.setAttribute("r", "7.5");
  track.setAttribute("class", "probe-spin-track");
  const arc = document.createElementNS(ns, "path");
  arc.setAttribute("d", "M12 4.5a7.5 7.5 0 0 1 7.5 7.5");
  arc.setAttribute("stroke-linecap", "round");
  arc.setAttribute("class", "probe-spin-arc");
  svg.append(track, arc);
  return svg;
}

function probeErrorIcon(code?: string): IconName {
  if (code === "target_unavailable") return "xCircle";
  if (code === "target_timeout") return "clock";
  if (code === "direct_failed" || code === "offline") return "unlink";
  return "alert";
}

function probeErrorTone(code?: string): "is-icon-warn" | "is-icon-bad" {
  return code === "target_timeout" || code === "conflict" ? "is-icon-warn" : "is-icon-bad";
}

export function hostProbeBadge(items: Offering[], data: Status, routing: boolean): HTMLElement | null {
  const testable = items.filter((s) => singleIp(s) !== null && singlePort(s) !== null);
  if (!testable.length) return null;

  let pendingCount = 0;
  let okCount = 0;
  let badCount = 0;
  let firstOkRtt: number | undefined;
  let firstErr: string | undefined;
  let firstErrCode: string | undefined;
  const segStates: string[] = [];
  for (const s of testable) {
    const p = probes.get(serviceKey(s));
    const isProbing = !!p && !p.result;
    if (isProbing) pendingCount += 1;
    const res = p?.result ?? p?.prev;
    if (!res) {
      segStates.push(isProbing ? "pending" : "");
      continue;
    }
    const httpBad = res.httpStatus !== undefined && (res.httpStatus < 200 || res.httpStatus >= 400);
    if (res.error || httpBad) {
      badCount += 1;
      segStates.push(isProbing ? "bad pending" : "bad");
      firstErr ??= res.error ? failure(res.error) : `HTTP ${res.httpStatus}`;
      firstErrCode ??= res.error;
      if (res.rttMs !== undefined) firstOkRtt ??= res.rttMs;
    } else {
      okCount += 1;
      segStates.push(isProbing ? "ok pending" : "ok");
      firstOkRtt ??= res.rttMs;
    }
  }

  const doneCount = okCount + badCount;
  const pending = pendingCount > 0;

  if (pending && (testable.length === 1 || doneCount === 0)) {
    const badge = el("button", "probe-badge is-pending", probeSpinner()) as HTMLButtonElement;
    badge.type = "button";
    badge.title = t("test_host");
    badge.setAttribute("aria-label", t("test_host"));
    badge.setAttribute("data-pending", "true");
    badge.disabled = true;
    return badge;
  }

  if (doneCount === 0) {
    const badge = el("button", "probe-badge is-idle", icon("gauge")) as HTMLButtonElement;
    badge.type = "button";
    badge.title = t("test_host");
    badge.setAttribute("aria-label", t("test_host"));
    badge.disabled = !data.online;
    badge.addEventListener("click", () => testHostServices(items));
    return badge;
  }

  if (testable.length === 1) {
    const s = testable[0]!;
    const ip = singleIp(s)!;
    const port = singlePort(s)!;
    const fwd = forwardFor(s.id, ip, port, data);
    let badge: HTMLButtonElement;
    if (badCount === 1 && (firstErrCode || firstOkRtt === undefined)) {
      const label = firstErr ?? t("unavailable");
      badge = el("button", `probe-badge ${probeErrorTone(firstErrCode)}`, icon(probeErrorIcon(firstErrCode))) as HTMLButtonElement;
      badge.type = "button";
      badge.title = `${t("test_host")} · ${label}`;
      badge.setAttribute("aria-label", `${t("test_host")}：${label}`);
    } else if (firstOkRtt === undefined) {
      const tone = (routing || !!fwd?.active) ? "good" : "";
      badge = el("button", `probe-badge is-ok${tone ? ` ${tone}` : ""}`, icon("check")) as HTMLButtonElement;
      badge.type = "button";
      badge.title = `${t("test_host")} · ${t("reachable")}`;
      badge.setAttribute("aria-label", `${t("test_host")}：${t("reachable")}`);
    } else {
      const caption = `${firstOkRtt}ms`;
      badge = el("button", "probe-badge is-rtt", caption) as HTMLButtonElement;
      badge.type = "button";
      badge.title = `${t("test_host")} · ${firstErr ? `${firstErr} · ` : ""}${caption}`;
      badge.setAttribute("aria-label", `${t("test_host")}：${caption}`);
    }
    badge.disabled = !data.online;
    badge.addEventListener("click", () => testHostServices(items));
    return badge;
  }

  const ratio = `${okCount}/${testable.length}`;
  const showSeg = testable.length <= 8;
  const children: HTMLElement[] = [];
  if (showSeg) {
    const segBar = el("span", "seg-bar", ...segStates.map((st) => el("i", st)));
    segBar.setAttribute("aria-hidden", "true");
    children.push(segBar);
  }
  children.push(el("span", pending && !showSeg ? "is-pulsing" : "", ratio));
  const badge = el("button", pending ? "probe-badge is-health is-reprobing" : "probe-badge is-health", ...children) as HTMLButtonElement;
  badge.type = "button";
  badge.dataset.hasHealth = "1";
  if (pending) badge.setAttribute("data-pending", "true");
  badge.title = `${t("test_host")} · ${ratio}`;
  badge.setAttribute("aria-label", `${t("test_host")}：${ratio}`);
  badge.disabled = pending || !data.online;
  badge.addEventListener("click", () => testHostServices(items));
  return badge;
}

export function chooseTarget(
  service: Share,
  title: string,
  action: (ip: string, port: number) => void,
  previous?: Probe,
  submitLabel = t("test"),
) {
  const { ips, ports } = service.rules;
  if (singleSpan(ips) && singleSpan(ports)) {
    action(ips[0]!.start, ports[0]!.start);
    return;
  }
  edit(
    title,
    submit(submitLabel),
    (data) => {
      const ip = str(data, "ip").trim();
      const port = Number(str(data, "port"));
      if (
        !/^\d{1,3}(\.\d{1,3}){3}$/.test(ip)
        || toIp(toInt(ip)) !== ip
        || !ips.some((r) => toInt(r.start) <= toInt(ip) && toInt(ip) <= toInt(r.end))
        || !Number.isInteger(port)
        || !ports.some((r) => r.start <= port && port <= r.end)
      ) {
        state.message = "invalid_target";
        showError();
        return;
      }
      state.message = "";
      editor.close();
      action(ip, port);
    },
    field(t("original_ip"), "ip", previous?.ip ?? ips[0]!.start, { required: true, maxLength: 15 }),
    field(t("port"), "port", String(previous?.port ?? ports[0]!.start), { required: true, type: "number", min: "1", max: "65535" }),
  );
}

function performAction(
  id: string,
  owner: string | undefined,
  ip: string,
  port: number,
  action: "copy" | "command" | "browser",
) {
  void invoke<string>("service_action", { id, owner: owner ?? null, ip, port, action })
    .then((value) => { if (action !== "browser") notify(`${t("address_copied")} · ${value}`); })
    .catch((error) => notify(failure(typeof error === "string" ? error
      : action === "browser" ? "external_browser_failed" : "clipboard_failed"), true));
}

export function runServiceAction(
  service: Share,
  owner: string | undefined,
  kind: "copy" | "command" | "browser",
  label: string,
) {
  chooseTarget(service, label, (ip, port) => {
    const run = () => performAction(service.id, owner, ip, port, kind);
    if (owner && state.status?.system_routing === false) {
      const fwd = forwardFor(service.id, ip, port, state.status);
      if (!fwd?.active) {
        customize(service as Offering, labelFor(service.id, state.status), false, true, { ip, port, onReady: run });
        return;
      }
    }
    run();
  }, owner ? probes.get(`${owner}:${service.id}`) : undefined, label);
}

export function openWebPreview(service: Share, owner?: string) {
  const title = t(owner ? "web_test" : "local_web_test");
  state.message = "";
  showError();
  chooseTarget(service, title, (ip, port) => {
    const launchPreview = (fwd = owner ? forwardFor(service.id, ip, port, state.status) : undefined) => {
      if (owner && fwd && !fwd.active) {
        customize(service as Offering, labelFor(service.id, state.status), false, true, { ip, port, onReady: launchPreview });
        return;
      }
      const access = owner ? (fwd ? "127.0.0.1" : accessIpFor(service.id, ip, state.status)) : ip;
      const accessPort = fwd ? fwd.local_port : port;
      const session = state.tabOwner;
      const valid = () => {
        const s = owner
          ? state.status?.services.find((svc) => svc.owner === owner && svc.id === service.id)
          : state.status?.shares.find((svc) => svc.id === service.id);
        if (!state.status?.member || session !== JSON.stringify([state.status.server, state.status.member]) || !s || effectiveKind(s) !== "http") {
          return false;
        }
        if (owner) {
          if (!state.status.online) return false;
          const curFwd = forwardFor(service.id, ip, port, state.status);
          if (fwd) {
            if (!curFwd?.active || curFwd.local_port !== accessPort) return false;
          } else if (accessIpFor(service.id, ip, state.status) !== access) {
            return false;
          }
        }
        return s.rules.ips.some((r) => toInt(r.start) <= toInt(ip) && toInt(ip) <= toInt(r.end))
          && s.rules.ports.some((r) => r.start <= port && port <= r.end);
      };
      showSiteDialog({ id: service.id, owner: owner ?? null, ip, port }, access, valid, (result) => {
        if (!owner) return;
        const key = `${owner}:${service.id}`;
        const prior = probes.get(key);
        const prev = prior?.ip === ip && prior.port === port && prior.access === access
          && prior.localPort === fwd?.local_port ? prior.result : undefined;
        probes.set(key, {
          ip,
          port,
          access,
          localPort: fwd?.local_port,
          kind: "http",
          result: result === "visible"
            ? { visible: true, rttMs: prev?.rttMs, httpStatus: prev?.httpStatus }
            : result,
        });
        render(true);
      }, accessPort, () => performAction(service.id, owner, ip, port, "browser"));
    };

    const existing = owner ? forwardFor(service.id, ip, port, state.status) : undefined;
    if (owner && state.status?.system_routing === false && !existing) {
      if (state.busy) return;
      state.busy = true;
      void (async () => {
        try {
          const suggested = await request({ op: "suggest_local_port", preferred: port }, false);
          if (!suggested.suggested_port) throw "conflict";
          state.status = await request({
            op: "set_local_forward",
            service: service.id,
            target_ip: ip,
            target_port: port,
            local_port: suggested.suggested_port,
          }, false);
          render(true);
          const forward = forwardFor(service.id, ip, port, state.status);
          if (!forward?.active) throw "route_missing";
          notify(`127.0.0.1:${forward.local_port}`);
          state.busy = false;
          launchPreview(forward);
        } catch {
          state.busy = false;
          const lbl = labelFor(service.id, state.status);
          customize(service as Offering, lbl, false, true, { ip, port, onReady: launchPreview });
        }
      })();
      return;
    }
    launchPreview(existing);
  });
}

export function rowActions(
  service: Share,
  name: string,
  owner: string | undefined,
  routing: boolean,
  configure: () => void,
) {
  const more = tool("more", `${t("more_actions")} · ${name}`, () => {
    const kind = effectiveKind(service);
    const primary: MenuEntry[] = [];
    const conflictFwd = owner ? forwardsOfService(service.id, state.status).find((f) => f.error === "conflict") : undefined;
    if (conflictFwd?.suggested_port) {
      primary.push({
        icon: "alert",
        label: t("switch_to_port").replace("{port}", String(conflictFwd.suggested_port)),
        onSelect: () => void switchForwardPort(
          conflictFwd.service,
          conflictFwd.target_ip,
          conflictFwd.target_port,
          conflictFwd.suggested_port!,
        ),
      });
    }
    if (kind === "http") {
      primary.push({
        icon: "globe",
        label: t(owner ? "web_test" : "local_web_test"),
        onSelect: () => openWebPreview(service, owner),
      });
    }
    if (kind === "http" || kind === "https") {
      primary.push({
        icon: "external",
        label: t("open_browser"),
        onSelect: () => runServiceAction(service, owner, "browser", t("open_browser")),
      });
    }
    if (owner && (kind === "ssh" || kind === "rdp" || kind === "smb")) {
      primary.push({
        icon: "terminal",
        label: t("copy_command"),
        onSelect: () => runServiceAction(service, owner, "command", t("copy_command")),
      });
    }
    if (!owner || routing || forwardsOfService(service.id, state.status).some((f) => f.active)) {
      primary.push({
        icon: "copy",
        label: t("copy_address"),
        onSelect: () => runServiceAction(service, owner, "copy", t("copy_address")),
      });
    }

    const secondary: MenuEntry[] = [
      {
        icon: owner ? "sliders" : "edit",
        label: t(owner ? "access_settings" : "edit_share"),
        onSelect: configure,
      },
    ];
    if (!owner) {
      secondary.push({
        icon: "lock",
        label: t("scope_change_action"),
        onSelect: () => openScopeDialog([service], name),
      });
      const hostIp = singleIp(service);
      if (hostIp) {
        secondary.push({
          icon: "plus",
          label: t("manage_host_ports"),
          onSelect: () => openAddShare({ ip: hostIp, name: meaningfulHostName(service.name, hostIp, service.host_os ?? null) }),
        });
      }
      secondary.push({
        icon: "close",
        label: t("remove"),
        danger: true,
        onSelect: () => confirmRemoveShare(service),
      });
    }
    openPopoverMenu(more, [...primary, { sep: true }, ...secondary]);
  });
  more.setAttribute("aria-haspopup", "menu");
  more.setAttribute("aria-expanded", "false");
  return more;
}

export function probeVisual(service: Offering, data: Status, routing: boolean) {
  const kind = effectiveKind(service);
  const ips = addresses(service.rules.ips, mapsForService(service.id, data));
  const overlapped = ips.virtual.length > 0;
  const one = singleSpan(service.rules.ips) && singleSpan(service.rules.ports);
  const fwds = forwardsOfService(service.id, data);
  const singleFwd = one
    ? fwds.find((f) => f.target_ip === service.rules.ips[0]!.start && f.target_port === service.rules.ports[0]!.start)
    : undefined;
  const probe = probes.get(serviceKey(service));
  const result = probe?.result;
  const http = result?.httpStatus;
  const pending = !!probe && !result;
  const httpBad = http !== undefined && (http < 200 || http >= 400);
  const errCode = result?.error;

  let badge: HTMLButtonElement;
  if (pending) {
    badge = el("button", "probe-badge is-pending", probeSpinner()) as HTMLButtonElement;
    badge.type = "button";
    badge.title = t("test_connection");
    badge.setAttribute("aria-label", t("test_connection"));
    badge.setAttribute("data-pending", "true");
    badge.disabled = true;
  } else if (!result) {
    badge = el("button", "probe-badge is-idle", icon("gauge")) as HTMLButtonElement;
    badge.type = "button";
    badge.title = t("test_connection");
    badge.setAttribute("aria-label", t("test_connection"));
    badge.disabled = !data.online;
    badge.addEventListener("click", () => chooseTarget(service, t("test_connection"), (ip, port) => void testConnection(service, ip, port), probe));
  } else if (!errCode && !httpBad && result.rttMs === undefined) {
    const tone = (routing || !!singleFwd?.active) ? "good" : "";
    const detailTip = [http !== undefined ? `HTTP ${http}` : "", t("reprobe")].filter(Boolean).join(" · ");
    badge = el("button", `probe-badge is-ok${tone ? ` ${tone}` : ""}`, icon("check")) as HTMLButtonElement;
    badge.type = "button";
    badge.title = detailTip;
    badge.setAttribute("aria-label", `${t("refresh_status")}：${t("reachable")}`);
    badge.disabled = !data.online;
    badge.addEventListener("click", () => chooseTarget(service, t("test_connection"), (ip, port) => void testConnection(service, ip, port), probe));
  } else if (errCode) {
    const caption = failure(errCode);
    badge = el("button", `probe-badge ${probeErrorTone(errCode)}`, icon(probeErrorIcon(errCode))) as HTMLButtonElement;
    badge.type = "button";
    badge.title = `${caption} · ${t("reprobe")}`;
    badge.setAttribute("aria-label", `${t("refresh_status")}：${caption}`);
    badge.disabled = !data.online;
    badge.addEventListener("click", () => chooseTarget(service, t("test_connection"), (ip, port) => void testConnection(service, ip, port), probe));
  } else if (httpBad && result.rttMs === undefined) {
    const caption = `HTTP ${http}`;
    badge = el("button", "probe-badge is-icon-bad", icon("alert")) as HTMLButtonElement;
    badge.type = "button";
    badge.title = `${caption} · ${t("reprobe")}`;
    badge.setAttribute("aria-label", `${t("refresh_status")}：${caption}`);
    badge.disabled = !data.online;
    badge.addEventListener("click", () => chooseTarget(service, t("test_connection"), (ip, port) => void testConnection(service, ip, port), probe));
  } else {
    const caption = `${result.rttMs}ms`;
    const detailTip = [http !== undefined ? `HTTP ${http}` : "", caption, t("reprobe")].filter(Boolean).join(" · ");
    badge = el("button", "probe-badge is-rtt", caption) as HTMLButtonElement;
    badge.type = "button";
    badge.title = detailTip;
    badge.setAttribute("aria-label", `${t("refresh_status")}：${caption}`);
    badge.disabled = !data.online;
    badge.addEventListener("click", () => chooseTarget(service, t("test_connection"), (ip, port) => void testConnection(service, ip, port), probe));
  }

  const shown = result ?? probe?.prev;
  const shownHttp = shown?.httpStatus;
  const shownHttpBad = shownHttp !== undefined && (shownHttp < 200 || shownHttp >= 400);
  const shownErr = shown?.error;
  let httpTag: HTMLElement | null = null;
  if (shownHttp !== undefined && !shownErr) {
    const cls = `${shownHttpBad ? "http-code bad" : "http-code"}${pending ? " is-stale" : ""}`;
    httpTag = el("span", cls, String(shownHttp));
    httpTag.title = `HTTP ${shownHttp}`;
  }

  let note: HTMLElement | null = null;
  if (probe && shown && !one) {
    const outcome = shownErr ? failure(shownErr)
      : shown.rttMs !== undefined
        ? (shownHttp !== undefined ? `HTTP ${shownHttp} · ${shown.rttMs}ms` : `${shown.rttMs}ms`)
        : shown.visible ? t("page_visible")
        : shownHttp !== undefined ? `HTTP ${shownHttp}`
        : kind === "tcp" ? t("reachable") : kindBadgeText(kind);
    note = el("p", shownErr || shownHttpBad ? "probe-note problem" : "probe-note", `${probe.access}:${probe.localPort ?? probe.port} · ${outcome}`);
    note.setAttribute("role", "status");
  }
  return { ips, overlapped, fwds, singleFwd, badge, httpTag, note, pending, result };
}

export function portConflictIcon(fwd: LocalForwardStatus): HTMLElement {
  const base = t("local_port_occupied").replace("{port}", String(fwd.local_port));
  if (fwd.suggested_port) {
    const tip = `${base} · ${t("switch_to_port").replace("{port}", String(fwd.suggested_port))}`;
    const btn = el("button", "tag-ico is-warn", icon("alert")) as HTMLButtonElement;
    btn.type = "button";
    btn.title = tip;
    btn.setAttribute("aria-label", tip);
    btn.addEventListener("click", () => {
      void switchForwardPort(fwd.service, fwd.target_ip, fwd.target_port, fwd.suggested_port!);
    });
    return btn;
  }
  const tag = el("span", "tag-ico is-warn", icon("alert"));
  tag.title = base;
  tag.setAttribute("aria-label", base);
  return tag;
}

export function portConflictPill(fwd: LocalForwardStatus): HTMLElement {
  const label = t("local_port_occupied").replace("{port}", String(fwd.local_port));
  if (fwd.suggested_port) {
    return button(`${label} · ${t("switch_to_port").replace("{port}", String(fwd.suggested_port))}`, () => {
      void switchForwardPort(fwd.service, fwd.target_ip, fwd.target_port, fwd.suggested_port!);
    }, "badge warn");
  }
  return el("span", "badge warn", label);
}
