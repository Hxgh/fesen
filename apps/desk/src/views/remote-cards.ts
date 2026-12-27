import { isZh, t } from "../i18n";
import { icon, osBadge, targetOsPill } from "../../../../packages/ui/icons.js";
import { commonScope, groupByHost, meaningfulHostName, resolveHostOs, scopeBadge, singleIp } from "../../../../packages/ui/host-card.js";
import { toggleCollapsed } from "../app/runtime";
import { customize } from "../dialogs/access-dialog";
import { accessIpFor, effectiveKind, endpoint, kindBadgeText, ranges, sourceText, toInt } from "../model/net";
import { isCollapsed, labelFor, probes, serviceKey, state } from "../model/state";
import type { HostOs, Label, Offering, ShareScope, SourceInfo, Status } from "../model/types";
import { collapseToggle, el } from "../ui/dom";
import { hostProbeBadge, portConflictIcon, portConflictPill, probeVisual, rowActions } from "./service-actions";

function remoteScopeBadge(scope: ShareScope | undefined, member: string, currentMember: string | null): HTMLElement | null {
  return scopeBadge(scope, { zh: isZh(), redacted: member !== currentMember, showGroup: false });
}

export type HostEntry =
  | { grouped: true; ip: string; items: Offering[] }
  | { grouped: false; item: Offering };

export type DeviceBucket = {
  owner: string;
  src: SourceInfo;
  items: Offering[];
  entries: HostEntry[];
};

export type AccountGroup = {
  memberKey: string;
  memberLabel: string;
  self: boolean;
  buckets: DeviceBucket[];
  totalServices: number;
};

function buildRemotePortRows(
  ip: string,
  items: Offering[],
  data: Status,
  routing: boolean,
  firstAccess: string,
  hostOs: HostOs | null,
  rawHostName: string,
  labels: (Label | undefined)[],
  showPerPortScope: boolean,
) {
  return items.map((service, idx) => {
    const kind = effectiveKind(service);
    const label = labels[idx];
    const { singleFwd, badge, httpTag, note } = probeVisual(service, data, routing);
    const portText = `:${ranges(service.rules.ports)}`;
    const svcAccess = accessIpFor(service.id, ip, data);
    const rowRawName = label?.remark || service.name;
    const rawSub = rowRawName !== rawHostName ? meaningfulHostName(rowRawName, ip, hostOs) : "";
    const subName = rawSub.toUpperCase() === kindBadgeText(kind) ? "" : rawSub;
    const scopeEl = showPerPortScope ? remoteScopeBadge(service.scope, service.member, data.member) : null;
    const fwdInline = singleFwd && singleFwd.error !== "conflict"
      ? el("span", "fwd-inline", icon("cornerRight"), `:${singleFwd.local_port}` === portText ? "127.0.0.1" : `127.0.0.1:${singleFwd.local_port}`)
      : null;
    if (fwdInline && singleFwd) {
      const tip = `127.0.0.1:${singleFwd.local_port} ← ${ip}${portText}`;
      fwdInline.title = tip;
      fwdInline.setAttribute("aria-label", tip);
    }
    const row = el(
      "div",
      "port-row",
      el(
        "div",
        "port-main",
        el("span", "port-num", portText),
        el("span", "inline-tags", el("span", "proto-tag", kindBadgeText(kind)), ...(httpTag ? [httpTag] : [])),
        ...(scopeEl ? [scopeEl] : []),
        ...(singleFwd?.error === "conflict"
          ? [portConflictIcon(singleFwd)]
          : fwdInline
            ? [fwdInline]
            : svcAccess !== firstAccess
              ? [el("span", "port-subname mono", svcAccess)]
              : []),
        ...(subName ? [el("span", "port-subname", subName)] : []),
      ),
      el(
        "div",
        "port-actions",
        badge,
        rowActions(service, label?.remark || `${ip} ${portText}`, service.owner, routing, () => customize(service, label, routing)),
      ),
    );
    return el("div", "port-row-wrap", row, ...(note ? [note] : []));
  });
}

function groupSubSingleRow(service: Offering, data: Status, routing: boolean) {
  const kind = effectiveKind(service);
  const label = labelFor(service.id, data);
  const { ips, overlapped, fwds, singleFwd, badge, httpTag, note, result } = probeVisual(service, data, routing);
  const origEndpoint = endpoint(service.rules.ips, service.rules.ports);
  const address = singleFwd ? `127.0.0.1:${singleFwd.local_port}` : endpoint([...ips.original, ...ips.virtual], service.rules.ports);
  const rawName = label?.remark || service.name;
  const ip = singleIp(service);
  const os = resolveHostOs([service], [result?.hostOs]) as HostOs | null;
  const displayName = ip ? meaningfulHostName(rawName, ip, os) : rawName;
  const alias = label?.alias && data.aliases[label.alias] ? label.alias : null;

  const metaParts: (HTMLElement | string)[] = [];
  if (displayName) metaParts.push(el("span", "service-name", displayName));
  if (singleFwd) {
    if (metaParts.length) metaParts.push(el("span", "meta-sep", "·"));
    metaParts.push(el("span", "mono", `← ${origEndpoint}`));
  }
  if (alias && routing) {
    if (metaParts.length) metaParts.push(el("span", "meta-sep", "·"));
    metaParts.push(el("span", "mono", alias));
  }

  const hostOsPill = targetOsPill(os);
  const scopeEl = remoteScopeBadge(service.scope, service.member, data.member);
  const coreTags: HTMLElement[] = [];
  if (hostOsPill) coreTags.push(hostOsPill);
  if (kind !== "tcp") coreTags.push(el("span", "proto-tag", kindBadgeText(kind)));
  if (httpTag) coreTags.push(httpTag);
  const tags: HTMLElement[] = coreTags.length ? [el("span", "inline-tags", ...coreTags)] : [];
  if (scopeEl) tags.push(scopeEl);
  if (singleFwd?.error === "conflict") {
    tags.push(portConflictIcon(singleFwd));
  } else if (!singleFwd && overlapped) {
    const ov = el("span", "tag-ico is-warn", icon("swap"));
    ov.title = t("local_overlap");
    ov.setAttribute("aria-label", t("local_overlap"));
    tags.push(ov);
  }

  const row = el(
    "div",
    "device-sub-row",
    el(
      "div",
      "service-main",
      el("div", "host-title-line", el("p", "endpoint", address), ...tags),
      ...(metaParts.length ? [el("div", "service-meta", ...metaParts)] : []),
    ),
    el("div", "service-actions", badge, rowActions(service, rawName, service.owner, routing, () => customize(service, label, routing))),
  );
  const notes: HTMLElement[] = [];
  if (!singleFwd && overlapped) notes.push(el("p", "probe-note", `${t("original_ip")} ${ranges(service.rules.ips)}`));
  if (!singleFwd && fwds.length) {
    for (const f of fwds) {
      if (f.error === "conflict") notes.push(el("div", "probe-note", portConflictPill(f)));
      else notes.push(el("p", "probe-note mono", `127.0.0.1:${f.local_port} ← ${f.target_ip}:${f.target_port}`));
    }
  }
  if (note) notes.push(note);
  return el("div", "device-sub-wrap", row, ...notes);
}

function groupSubHostBlock(owner: string, ip: string, items: Offering[], data: Status, routing: boolean, forceExpand = false) {
  const key = `rhost:${owner}:${ip}`;
  const expanded = forceExpand || !isCollapsed(key);
  const firstAccess = accessIpFor(items[0]!.id, ip, data);
  const overlapped = items.some((s) => accessIpFor(s.id, ip, data) !== ip);
  const labels = items.map((s) => labelFor(s.id, data));
  const rawHostName = labels.find((l) => l?.remark)?.remark || items[0]!.name;
  const alias = labels.map((l) => l?.alias).find((a): a is string => !!a && !!data.aliases[a]) ?? null;
  const probed = items.map((s) => probes.get(serviceKey(s)));
  const hostOs = resolveHostOs(items, probed.map((p) => p?.result?.hostOs)) as HostOs | null;
  const cleanName = meaningfulHostName(rawHostName, ip, hostOs);
  const sharedScope = commonScope(items) as ShareScope | null;
  const hostScopeEl = sharedScope ? remoteScopeBadge(sharedScope, items[0]!.member, data.member) : null;

  const probeAll = hostProbeBadge(items, data, routing);

  const hostOsPill = targetOsPill(hostOs);
  const hasHealth = probeAll?.dataset.hasHealth === "1";
  const titleParts: HTMLElement[] = [
    el("p", "endpoint", firstAccess),
    ...(hostOsPill ? [hostOsPill] : []),
    ...(hostScopeEl ? [hostScopeEl] : []),
    ...(!hasHealth ? [el("span", "count", String(items.length))] : []),
  ];
  if (overlapped) {
    const ov = el("span", "tag-ico is-warn", icon("swap"));
    ov.title = t("local_overlap");
    ov.setAttribute("aria-label", t("local_overlap"));
    titleParts.push(ov);
  }
  const metaParts: (HTMLElement | string)[] = [];
  if (cleanName) metaParts.push(el("span", "service-name", cleanName));
  if (alias && routing) {
    if (metaParts.length) metaParts.push(el("span", "meta-sep", "·"));
    metaParts.push(el("span", "mono", alias));
  }
  if (overlapped) {
    if (metaParts.length) metaParts.push(el("span", "meta-sep", "·"));
    metaParts.push(el("span", "mono", `${t("original_ip")} ${ip}`));
  }

  const info = el(
    "div",
    "host-info",
    el("div", "host-title-line", ...titleParts),
    ...(metaParts.length ? [el("div", "service-meta", ...metaParts)] : []),
  );
  const head = el(
    "div",
    "host-sub-head",
    collapseToggle(key, expanded, "", toggleCollapsed, info),
    ...(probeAll ? [el("div", "host-controls", probeAll)] : []),
  );
  const portsWrap = el("div", "host-sub-ports", ...buildRemotePortRows(ip, items, data, routing, firstAccess, hostOs, rawHostName, labels, !sharedScope));
  portsWrap.dataset.ports = String(items.length);
  if (items.length >= 9) portsWrap.dataset.many = "1";
  portsWrap.hidden = !expanded;
  return el("div", "host-sub", head, portsWrap);
}

export function buildRemoteAccounts(services: Offering[], data: Status): AccountGroup[] {
  const byOwner = new Map<string, Offering[]>();
  for (const s of services) {
    const arr = byOwner.get(s.owner);
    if (arr) arr.push(s);
    else byOwner.set(s.owner, [s]);
  }
  const byMember = new Map<string, DeviceBucket[]>();
  for (const [owner, items] of byOwner) {
    const src = sourceText(items[0]!, data.member, true);
    const entries = (groupByHost(items, (s: Offering) => singleIp(s)) as HostEntry[]).sort((a, b) => {
      if (a.grouped !== b.grouped) return a.grouped ? -1 : 1;
      if (a.grouped && b.grouped) return toInt(a.ip) - toInt(b.ip);
      const ia = !a.grouped ? toInt(a.item.rules.ips[0]?.start ?? "0.0.0.0") : 0;
      const ib = !b.grouped ? toInt(b.item.rules.ips[0]?.start ?? "0.0.0.0") : 0;
      return ia - ib;
    });
    const bucket: DeviceBucket = { owner, src, items, entries };
    const arr = byMember.get(src.memberKey);
    if (arr) arr.push(bucket);
    else byMember.set(src.memberKey, [bucket]);
  }
  const accounts: AccountGroup[] = [];
  for (const [memberKey, buckets] of byMember) {
    buckets.sort((a, b) => a.src.deviceLabel.localeCompare(b.src.deviceLabel) || a.owner.localeCompare(b.owner));
    accounts.push({
      memberKey,
      memberLabel: buckets[0]!.src.memberLabel,
      self: buckets[0]!.src.self,
      buckets,
      totalServices: buckets.reduce((sum, b) => sum + b.items.length, 0),
    });
  }
  accounts.sort((a, b) => {
    if (a.self !== b.self) return a.self ? -1 : 1;
    return a.memberKey.localeCompare(b.memberKey);
  });
  return accounts;
}

export function renderDeviceBucket(
  bucket: DeviceBucket,
  data: Status,
  routing: boolean,
  includeMember: boolean,
  forceExpand = false,
): HTMLElement {
  const key = `dev:${bucket.owner}`;
  const expanded = forceExpand || !isCollapsed(key);
  const probeAll = bucket.entries.length > 1 ? hostProbeBadge(bucket.items, data, routing) : null;

  const label = includeMember ? bucket.src.text : bucket.src.deviceLabel;
  const devOsEl = osBadge(bucket.src.osType, { fallback: "device" });
  const hasHealth = probeAll?.dataset.hasHealth === "1";
  const titleLine = el(
    "div",
    "host-title-line",
    ...(devOsEl ? [devOsEl] : []),
    el("span", bucket.src.self && includeMember ? "device-card-title self" : "device-card-title", label),
    ...(!hasHealth ? [el("span", "count", String(bucket.items.length))] : []),
  );
  const head = el(
    "div",
    "host-head",
    collapseToggle(key, expanded, "", toggleCollapsed, el("div", "host-info", titleLine)),
    ...(probeAll ? [el("div", "host-controls", probeAll)] : []),
  );
  const hostsWrap = el("div", "device-hosts", ...bucket.entries.map((entry) => {
    if (!entry.grouped || entry.items.length === 1) {
      const item = entry.grouped ? entry.items[0]! : entry.item;
      return groupSubSingleRow(item, data, routing);
    }
    return groupSubHostBlock(bucket.owner, entry.ip, entry.items, data, routing, forceExpand);
  }));
  hostsWrap.hidden = !expanded;
  return el("article", expanded ? "host-card device-card collapsible" : "host-card device-card collapsible is-collapsed", head, hostsWrap);
}

export function flatRemoteRow(
  service: Offering,
  data: Status,
  routing: boolean,
  remoteIpOs?: Map<string, HostOs | null>,
): HTMLElement {
  const kind = effectiveKind(service);
  const label = labelFor(service.id, data);
  const { ips, overlapped, fwds, singleFwd, badge, httpTag, note, result } = probeVisual(service, data, routing);
  const origEndpoint = endpoint(service.rules.ips, service.rules.ports);
  const address = singleFwd ? `127.0.0.1:${singleFwd.local_port}` : endpoint([...ips.original, ...ips.virtual], service.rules.ports);
  const rawName = label?.remark || service.name;
  const ip = singleIp(service);
  const os = ((ip ? remoteIpOs?.get(`${service.owner}:${ip}`) : null) ?? resolveHostOs([service], [result?.hostOs])) as HostOs | null;
  const displayName = ip ? meaningfulHostName(rawName, ip, os) : rawName;
  const src = sourceText(service, data.member, true);
  const srcLabel = src.self ? src.deviceLabel : src.text;

  const subParts: (HTMLElement | string)[] = [];
  if (displayName) subParts.push(el("span", "flat-sub-name", displayName));
  if (subParts.length) subParts.push(el("span", "meta-sep", "·"));
  subParts.push(el("span", src.self ? "source-tag self flat-sub-src" : "flat-sub-src", srcLabel));
  if (singleFwd) {
    subParts.push(el("span", "meta-sep", "·"));
    subParts.push(el("span", "mono flat-sub-text", `← ${origEndpoint}`));
  }

  const tags: HTMLElement[] = [];
  const hostOsPill = targetOsPill(os);
  if (hostOsPill) tags.push(hostOsPill);
  const protoTags: HTMLElement[] = [];
  if (kind !== "tcp") protoTags.push(el("span", "proto-tag", kindBadgeText(kind)));
  if (httpTag) protoTags.push(httpTag);
  if (protoTags.length) tags.push(el("span", "inline-tags", ...protoTags));
  const scopeEl = remoteScopeBadge(service.scope, service.member, data.member);
  if (scopeEl) tags.push(scopeEl);
  if (singleFwd?.error === "conflict") {
    tags.push(portConflictIcon(singleFwd));
  } else if (!singleFwd && overlapped) {
    const ov = el("span", "tag-ico is-warn", icon("swap"));
    ov.title = t("local_overlap");
    ov.setAttribute("aria-label", t("local_overlap"));
    tags.push(ov);
  }

  const row = el(
    "div",
    "flat-row",
    el(
      "div",
      "flat-main",
      el("span", "flat-addr", address),
      ...tags,
      ...(subParts.length ? [el("span", "flat-sub", ...subParts)] : []),
    ),
    el("div", "service-actions", badge, rowActions(service, rawName, service.owner, routing, () => customize(service, label, routing))),
  );

  const notes: HTMLElement[] = [];
  if (singleFwd?.error === "conflict") notes.push(el("div", "probe-note", portConflictPill(singleFwd)));
  else if (!singleFwd && overlapped) notes.push(el("p", "probe-note", `${t("original_ip")} ${ranges(service.rules.ips)}`));
  if (!singleFwd && fwds.length) {
    for (const f of fwds) {
      if (f.error === "conflict") notes.push(el("div", "probe-note", portConflictPill(f)));
      else notes.push(el("p", "probe-note mono", `127.0.0.1:${f.local_port} ← ${f.target_ip}:${f.target_port}`));
    }
  }
  if (note) notes.push(note);
  return el("div", "flat-row-wrap", row, ...notes);
}
