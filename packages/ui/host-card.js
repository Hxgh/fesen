import { icon } from "./icons.js";

/**
 * Shared single-IP multi-port aggregation, OS/protocol formatting & share scope helpers.
 */
export const singleSpan = (spans) =>
  Array.isArray(spans) && spans.length === 1 && spans[0].start === spans[0].end;

export const singleIp = (s) => (singleSpan(s?.rules?.ips) ? s.rules.ips[0].start : null);
export const singlePort = (s) => (singleSpan(s?.rules?.ports) ? s.rules.ports[0].start : null);
export const effectiveKind = (s) => s?.kind ?? (s?.http ? "http" : "tcp");
export const osLabel = (os) => (os === "windows" ? "Windows" : os === "linux" ? "Linux" : "");
export const deviceOsLabel = (os) =>
  os === "macos" ? "macOS"
    : os === "windows" ? "Windows"
    : os === "android" ? "Android"
    : os === "linux" ? "Linux"
    : "";

export function formatRanges(spans, zh = false) {
  return (spans || [])
    .map(({ start, end }) => (start === end ? String(start) : `${start}–${end}`))
    .join(zh ? "、" : ", ");
}

export function formatEndpoint(rules, zh = false) {
  if (!rules) return "-";
  const ips = formatRanges(rules.ips, zh);
  const ports = formatRanges(rules.ports, zh);
  return `${ips || "*"}${singleSpan(rules.ips) && singleSpan(rules.ports) ? ":" : " · "}${ports || "*"}`;
}

export function groupByHost(items, keyOf) {
  const entries = [];
  const buckets = new Map();
  for (const item of items) {
    const ip = singleIp(item);
    const key = ip ? keyOf(item) : null;
    if (!ip || !key) {
      entries.push({ grouped: false, item });
      continue;
    }
    let bucket = buckets.get(key);
    if (!bucket) {
      bucket = { grouped: true, ip, items: [] };
      buckets.set(key, bucket);
      entries.push(bucket);
    }
    bucket.items.push(item);
  }
  for (const entry of entries) {
    if (entry.grouped && entry.items.length > 1) {
      entry.items.sort((a, b) => (a.rules?.ports?.[0]?.start ?? 0) - (b.rules?.ports?.[0]?.start ?? 0));
    }
  }
  return entries;
}

export function resolveHostOs(items, probedOs = []) {
  const hasOsCapable = items.some((s) => {
    const k = effectiveKind(s);
    return k === "ssh" || k === "rdp";
  });
  if (!hasOsCapable) return null;
  for (const s of items) if (s.host_os === "windows") return "windows";
  for (const os of probedOs) if (os === "windows") return "windows";
  for (const s of items) if (effectiveKind(s) === "rdp") return "windows";
  for (const s of items) if (s.host_os === "linux") return "linux";
  for (const os of probedOs) if (os === "linux") return "linux";
  return null;
}

export function meaningfulHostName(name, ip, os) {
  const trimmed = String(name || "").trim();
  if (!trimmed || trimmed === ip) return "";
  const tag = osLabel(os);
  if (tag && trimmed === `${tag} · ${ip}`) return "";
  return trimmed;
}

/**
 * Normalize a ShareScope wire object into a canonical form.
 * Defaults gracefully to `{ mode: "group" }` for missing or invalid inputs.
 */
export function normalizeScope(scope) {
  if (scope && typeof scope === "object") {
    if (scope.mode === "self") return { mode: "self" };
    if (scope.mode === "members") {
      const members = Array.isArray(scope.members)
        ? [...new Set(scope.members.map((m) => String(m || "").trim()).filter(Boolean))].sort()
        : [];
      if (members.length > 0) return { mode: "members", members };
    }
  }
  return { mode: "group" };
}

/**
 * Canonical string key for comparing whether scopes are identical.
 */
export function scopeKey(scope) {
  const norm = normalizeScope(scope);
  return norm.mode === "members" ? `members:${norm.members.join(",")}` : norm.mode;
}

/**
 * Return the shared normalized scope when all items share the exact same scope, else null.
 */
export function commonScope(items) {
  if (!Array.isArray(items) || items.length === 0) return null;
  const first = normalizeScope(items[0]?.scope);
  const firstKey = scopeKey(first);
  for (let i = 1; i < items.length; i += 1) {
    if (scopeKey(items[i]?.scope) !== firstKey) return null;
  }
  return first;
}

/**
 * Localized display metadata for a ShareScope badge.
 */
export function scopeLabel(scope, { zh = false, redacted = false } = {}) {
  const norm = normalizeScope(scope);
  if (norm.mode === "self") {
    const text = zh ? "仅自己" : "Only me";
    const desc = zh
      ? "仅本账号下的其他设备可见与直连"
      : "Visible and reachable only by your own devices";
    return {
      text,
      tipTitle: text,
      desc,
      title: zh ? `${text}：${desc}` : `${text}: ${desc}`,
      iconName: "lock",
      mode: "self",
    };
  }
  if (norm.mode === "members") {
    if (redacted) {
      const tipTitle = zh ? "定向共享" : "Direct share";
      const desc = zh ? "定向共享给你的服务" : "Shared specifically with you";
      return {
        text: zh ? "定向" : "Direct",
        tipTitle,
        desc,
        title: desc,
        iconName: "users",
        mode: "members",
      };
    }
    if (norm.members.length === 1) {
      const target = norm.members[0];
      const tipTitle = zh ? "指定成员" : "Selected members";
      const desc = zh ? `仅自己与 ${target}` : `You and ${target}`;
      return {
        text: target,
        tipTitle,
        desc,
        title: desc,
        iconName: "users",
        mode: "members",
      };
    }
    const tipTitle = zh
      ? `指定成员（${norm.members.length} 人）`
      : `Selected members (${norm.members.length})`;
    const desc = norm.members.join(zh ? "、" : ", ");
    return {
      text: zh ? `${norm.members.length} 人` : `${norm.members.length} members`,
      tipTitle,
      desc,
      title: zh ? `指定成员：${desc}` : `Selected members: ${desc}`,
      iconName: "users",
      mode: "members",
    };
  }
  const text = zh ? "全组" : "Group";
  const desc = zh
    ? "组内所有成员可见与直连"
    : "Visible and reachable by everyone in the group";
  return {
    text,
    tipTitle: text,
    desc,
    title: zh ? `${text}：${desc}` : `${text}: ${desc}`,
    iconName: "globe",
    mode: "group",
  };
}

/**
 * Render a compact monochrome icon-only ShareScope badge element with hover/tap details.
 * Returns null when scope is `group` and `showGroup` is false.
 */
export function scopeBadge(scope, { zh = false, redacted = false, showGroup = true, interactive = false } = {}) {
  const norm = normalizeScope(scope);
  if (norm.mode === "group" && !showGroup) return null;
  const { tipTitle, desc, title, iconName, mode } = scopeLabel(norm, { zh, redacted });
  const node = document.createElement(interactive ? "button" : "span");
  if (interactive) node.type = "button";
  node.className = interactive ? `scope-tag is-${mode} is-btn` : `scope-tag is-${mode}`;
  node.dataset.tipTitle = tipTitle;
  node.dataset.tipDesc = desc;
  if (!interactive) node.dataset.tipTap = "1";
  node.setAttribute("aria-label", title);
  node.append(icon(iconName));
  return node;
}
