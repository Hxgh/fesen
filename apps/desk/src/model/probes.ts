import type { Probe, Status } from "./types";

// A batch or a preview holds the map it started with. Replacing it also
// invalidates late results, even if the same service and address reappear.
export let probes = new Map<string, Probe>();
let scope = "";

export function invalidateProbes() {
  probes = new Map();
}

export function syncProbeScope(status?: Status) {
  const next = status?.online
    ? JSON.stringify([status.server, status.member, status.device_id, status.network_generation,
      status.local_ipv4, status.system_routing])
    : "";
  if (scope === next) return;
  scope = next;
  invalidateProbes();
}
