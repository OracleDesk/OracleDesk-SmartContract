import assert from "node:assert/strict";
import test from "node:test";
import { reconcileTraceEvents } from "./reconcile.js";
import type { OracleDeskEvent } from "./decode.js";

const meta = { id: "0001-0001", ledger: 10, closedAt: 1, txHash: "tx1", contract: "treasury" as const, contractId: "CTREASURY" };
const registryMeta = { ...meta, id: "0001-0000", contract: "reasoning_registry" as const, contractId: "CREGISTRY" };
const tradeMeta = { ...meta, contract: "market_core" as const, contractId: "CCORE" };

function events(traceLedger = 9, traceId = "0001-0000"): OracleDeskEvent[] {
  return [
    { ...registryMeta, id: traceId, ledger: traceLedger, kind: "TracePublished", traceId: 7n, marketId: 4n, agent: "GAGENT", action: "buy", traceHash: "ab".repeat(32), ipfsCid: "bafy" },
    { ...meta, kind: "TradeAuthorized", marketId: 4n, agent: "GAGENT", amount: 100n, marketTotal: 100n, dailyTotal: 100n },
    { ...tradeMeta, kind: "Trade", marketId: 4n, trader: "GTREASURY", outcome: "Yes", isBuy: true, collateral: 100n, shares: 200n, fee: 1n, reserveYes: 500n, reserveNo: 500n },
  ];
}

test("reconciles a clean buy with trace before action", () => {
  const result = reconcileTraceEvents(events(), new Map([["7", { order: { outcome: "yes", collateralIn: "100", minSharesOut: "190" } }]]));
  assert.equal(result.length, 1);
  assert.equal(result[0]?.status, "ok");
});

test("reports wrong side, collateral and minimum shares as mismatches", () => {
  const result = reconcileTraceEvents(events(), new Map([["7", { order: { outcome: "no", collateralIn: "101", minSharesOut: "201" } }]]));
  assert.equal(result[0]?.status, "mismatch");
  assert.equal(result[0]?.evidence.length, 3);
});

test("reports action without trace and trace without action", () => {
  const onlyAction = events().filter((e) => e.kind !== "TracePublished");
  assert.equal(reconcileTraceEvents(onlyAction)[0]?.status, "action_without_trace");
  const onlyTrace = events().filter((e) => e.kind === "TracePublished");
  assert.equal(reconcileTraceEvents(onlyTrace)[0]?.status, "trace_without_action");
});

test("reports same-ledger trace published after the action as order violation", () => {
  const result = reconcileTraceEvents(events(10, "0001-0002"));
  assert.equal(result[0]?.status, "order_violation");
});
