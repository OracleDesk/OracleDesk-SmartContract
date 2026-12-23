import assert from "node:assert/strict";
import test from "node:test";
import { reconcileDecodedEvents } from "./audit-events.js";
import type { OracleDeskEvent } from "./events/decode.js";
import type { AuditEntry } from "../bin/audit.js";

const meta = { ledger: 20, closedAt: 1_800_000_000, contract: "market_core" as const, contractId: "C", txHash: "tx-1" };
const trace: OracleDeskEvent = { ...meta, id: "20-1-0", kind: "TracePublished", traceId: 1n, marketId: 7n, agent: "GABC", action: "buy", traceHash: "aa", ipfsCid: "ipfs://cid" };
const authorized: OracleDeskEvent = { ...meta, contract: "treasury", contractId: "T", id: "20-2-0", kind: "TradeAuthorized", marketId: 7n, agent: "GABC", amount: 100n, marketTotal: 100n, dailyTotal: 100n };
const trade: OracleDeskEvent = { ...meta, id: "20-3-0", kind: "Trade", marketId: 7n, trader: "T", outcome: "Yes", isBuy: true, collateral: 100n, shares: 95n, fee: 1n, reserveYes: 1n, reserveNo: 1n };
const auditEntry = {
  traceId: "1", recordedDecision: { action: "buy", amount: "100", minSharesOut: "90" },
  reDerivedDecision: { action: "", amount: "", minSharesOut: "" },
  onChainEffect: { txHash: "", amount: "", shares: "" },
  traceContent: { hash: "aa", inputs: { order: { outcome: "yes", collateralIn: "100", minSharesOut: "90" } }, strategyVersion: "", timestamp: 1 },
  verdict: "unverifiable", timestamp: 1,
} as AuditEntry;

test("attributes treasury-authorized market-core trades and reconciles their trace", () => {
  const result = reconcileDecodedEvents([trace, authorized, trade], [auditEntry]);
  assert.equal(result.results.length, 1);
  assert.equal(result.results[0]?.status, "ok");
  assert.deepEqual(result.unattributedEventIds, []);
});
test("does not guess the agent for a trade without a treasury authorization envelope", () => {
  const result = reconcileDecodedEvents([trace, trade], [auditEntry]);
  assert.deepEqual(result.unattributedEventIds, ["20-3-0"]);
  assert.equal(result.results.length, 0);
});
