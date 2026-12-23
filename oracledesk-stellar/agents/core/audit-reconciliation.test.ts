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
  const [result] = reconcileAuditEvents([decision()], [action()]);
  assert.equal(result?.status, "ok");
});

test("reports an action that precedes its trace", () => {
  const [result] = reconcileAuditEvents(
    [decision({ ledger: 11, eventIndex: 1 })],
    [action({ ledger: 10, eventIndex: 9 })],
  );
  assert.equal(result?.status, "order_violation");
});

test("reports actions without a matching trace", () => {
  const [result] = reconcileAuditEvents([], [action()]);
  assert.equal(result?.status, "action_without_trace");
});

test("reports traces without an action", () => {
  const [result] = reconcileAuditEvents([decision()], []);
  assert.equal(result?.status, "trace_without_action");
});

test("checks side, amount tolerance, and minimum output", () => {
  assert.equal(reconcileAuditEvents([decision()], [action({ side: "no" })])[0]?.status, "mismatch");
  assert.equal(reconcileAuditEvents([decision()], [action({ amount: 110n })])[0]?.status, "mismatch");
  assert.equal(reconcileAuditEvents([decision()], [action({ output: 89n })])[0]?.status, "mismatch");
  assert.equal(reconcileAuditEvents([decision()], [action({ amount: 110n })], { amountToleranceBps: 1_000 })[0]?.status, "ok");
});

test("does not match an action beyond the configured ledger lag", () => {
  const [result] = reconcileAuditEvents([decision()], [action({ ledger: 111 })], { maxLagLedgers: 100 });
  assert.equal(result?.status, "trace_without_action");
});

test("skip decisions do not require an on-chain action", () => {
  assert.deepEqual(reconcileAuditEvents([decision({ action: "skip" })], []), []);
});

test("rejects invalid matching bounds", () => {
  assert.throws(() => reconcileAuditEvents([], [], { maxLagLedgers: -1 }), RangeError);
  assert.throws(() => reconcileAuditEvents([], [], { amountToleranceBps: 10_001 }), RangeError);
});
