import { strict as assert } from "node:assert";
import { test } from "node:test";
import {
  commonScope,
  normalizeScope,
  scopeKey,
  scopeLabel,
} from "../../../packages/ui/host-card.js";

test("normalizeScope handles defaults, self, deduplication, and empty members", () => {
  assert.deepEqual(normalizeScope(undefined), { mode: "group" });
  assert.deepEqual(normalizeScope(null), { mode: "group" });
  assert.deepEqual(normalizeScope({ mode: "self" }), { mode: "self" });
  assert.deepEqual(normalizeScope({ mode: "members", members: [] }), { mode: "group" });
  assert.deepEqual(
    normalizeScope({ mode: "members", members: [" bob ", "alice", "bob", ""] }),
    { mode: "members", members: ["alice", "bob"] },
  );
});

test("scopeKey and commonScope distinguish uniform vs mixed host scopes", () => {
  assert.equal(scopeKey(undefined), "group");
  assert.equal(scopeKey({ mode: "self" }), "self");
  assert.equal(scopeKey({ mode: "members", members: ["carol", "bob"] }), "members:bob,carol");

  assert.equal(commonScope([]), null);
  assert.deepEqual(
    commonScope([{ scope: { mode: "self" } }, { scope: { mode: "self" } }]),
    { mode: "self" },
  );
  assert.deepEqual(
    commonScope([
      { scope: { mode: "members", members: ["bob", "alice"] } },
      { scope: { mode: "members", members: ["alice", "bob"] } },
    ]),
    { mode: "members", members: ["alice", "bob"] },
  );
  assert.equal(
    commonScope([{ scope: { mode: "group" } }, { scope: { mode: "self" } }]),
    null,
  );
});

test("scopeLabel formats zh/en text and redacted direct shares", () => {
  assert.equal(scopeLabel({ mode: "self" }, { zh: true }).text, "仅自己");
  assert.equal(scopeLabel({ mode: "self" }, { zh: false }).text, "Only me");
  assert.equal(scopeLabel({ mode: "group" }, { zh: true }).text, "全组");
  assert.equal(scopeLabel({ mode: "group" }, { zh: false }).text, "Group");

  assert.equal(
    scopeLabel({ mode: "members", members: ["alice"] }, { zh: true }).text,
    "alice",
  );
  assert.equal(
    scopeLabel({ mode: "members", members: ["alice", "bob"] }, { zh: true }).text,
    "2 人",
  );
  assert.equal(
    scopeLabel({ mode: "members", members: ["alice", "bob"] }, { zh: false }).text,
    "2 members",
  );
  assert.equal(
    scopeLabel({ mode: "members", members: ["bob"] }, { zh: true, redacted: true }).text,
    "定向",
  );
  assert.equal(
    scopeLabel({ mode: "members", members: ["bob"] }, { zh: false, redacted: true }).text,
    "Direct",
  );
});
