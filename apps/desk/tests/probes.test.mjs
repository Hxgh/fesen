import { strict as assert } from "node:assert";
import { test } from "node:test";
import { invalidateProbes, probes, syncProbeScope } from "../src/model/probes.ts";

const online = { online: true, server: "https://example.com", member: "reader", network_generation: 12 };

test("ordinary polls keep probes; fast reconnects, account and access changes discard them", () => {
  syncProbeScope(online);
  probes.set("peer:svc", { result: { error: "direct_failed" } });
  syncProbeScope({ ...online, version: 13, active_flows: 2 });
  assert.equal(probes.size, 1);
  for (const change of [{ network_generation: 13 }, { member: "other" }, { system_routing: false }, { online: false }]) {
    syncProbeScope(online);
    const batch = probes;
    syncProbeScope({ ...online, ...change });
    assert.notEqual(probes, batch);
    assert.equal(probes.size, 0);
  }
});

test("permission changes detach in-flight batches and stale preview results", () => {
  syncProbeScope(online);
  const old = probes;
  invalidateProbes();
  old.set("peer:svc", { result: { visible: true } });
  syncProbeScope(online);
  assert.equal(probes.size, 0);
});
