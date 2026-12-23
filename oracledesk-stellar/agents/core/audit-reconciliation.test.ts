import assert from "node:assert/strict";
import test from "node:test";
import { reconcileAuditEvents, type AuditAction, type AuditDecision } from "./audit-reconciliation.js";

const decision = (overrides: Partial<AuditDecision> = {}): AuditDecision => ({
  traceId: "trace-1", agent: "agent-a", marketId: "7", action: "buy",
  ledger: 10, eventIndex: 1, side: "yes", amount: 100n, minOutput: 90n, ...overrides,
});
const action = (overrides: Partial<AuditAction> = {}): AuditAction => ({
  actionId: "tx-1", agent: "agent-a", marketId: "7", action: "buy",
  ledger: 10, eventIndex: 2, side: "yes", amount: 100n, output: 95n, ...overrides,
});

test("matches a trace published before its corresponding action in the same ledger", () => {
  assert.equal(reconcileAuditEvents([decision()], [action()])[0]?.status, "ok");
});
test("reports an action that precedes its trace even when a later action exists", () => {
  const result = reconcileAuditEvents(
    [decision({ ledger: 11, eventIndex: 1 })],
    [action({ actionId: "early", ledger: 10, eventIndex: 9 }), action({ actionId: "later", ledger: 12 })],
  );
  assert.equal(result[0]?.status, "order_violation");
  assert.equal(result[0]?.actionId, "early");
  assert.equal(result[1]?.status, "action_without_trace");
});
test("reports actions without a matching trace", () => {
  assert.equal(reconcileAuditEvents([], [action()])[0]?.status, "action_without_trace");
});
test("reports traces without an action", () => {
  assert.equal(reconcileAuditEvents([decision()], [])[0]?.status, "trace_without_action");
});
test("checks action kind, side, amount tolerance, and minimum output", () => {
  assert.equal(reconcileAuditEvents([decision()], [action({ action: "sell" })])[0]?.status, "mismatch");
  assert.equal(reconcileAuditEvents([decision()], [action({ side: "no" })])[0]?.status, "mismatch");
  assert.equal(reconcileAuditEvents([decision()], [action({ amount: 110n })])[0]?.status, "mismatch");
  assert.equal(reconcileAuditEvents([decision()], [action({ output: 89n })])[0]?.status, "mismatch");
  assert.equal(reconcileAuditEvents([decision()], [action({ amount: 110n })], { amountToleranceBps: 1_000 })[0]?.status, "ok");
});
test("does not match an action beyond the configured ledger lag", () => {
  assert.equal(reconcileAuditEvents([decision()], [action({ ledger: 111 })], { maxLagLedgers: 100 })[0]?.status, "trace_without_action");
});
test("skip decisions do not require an on-chain action", () => {
  assert.deepEqual(reconcileAuditEvents([decision({ action: "skip" })], []), []);
});
test("rejects invalid matching bounds", () => {
  assert.throws(() => reconcileAuditEvents([], [], { maxLagLedgers: -1 }), RangeError);
  assert.throws(() => reconcileAuditEvents([], [], { amountToleranceBps: 10_001 }), RangeError);
});
