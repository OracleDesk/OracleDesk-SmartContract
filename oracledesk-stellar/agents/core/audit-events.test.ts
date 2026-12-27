import assert from "node:assert/strict";
import test from "node:test";
import { reconcileDecodedEvents, type AuditTransactionCall } from "./audit-events.js";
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
test("does not manufacture a buy when authorization has no executed Trade event", () => {
  const result = reconcileDecodedEvents([trace, authorized], [auditEntry]);
  assert.deepEqual(result.results, []);
  assert.deepEqual(result.unattributedEventIds, [authorized.id]);
});

test("does not guess the agent for a trade without a treasury authorization envelope", () => {
  const result = reconcileDecodedEvents([trace, trade], [auditEntry]);
  assert.deepEqual(result.unattributedEventIds, ["20-3-0"]);
  assert.equal(result.results.length, 0);
});

test("attributes sells from treasury transaction-envelope arguments", () => {
  const sellTrace: OracleDeskEvent = { ...trace, action: "sell" };
  const sellTrade: OracleDeskEvent = { ...trade, id: "20-3-1", isBuy: false, collateral: 45n, shares: 50n };
  const sellEntry = {
    ...auditEntry,
    recordedDecision: { action: "sell", amount: "50", minSharesOut: "40" },
    traceContent: { ...auditEntry.traceContent, inputs: { order: { outcome: "yes", sharesIn: "50", minCollateralOut: "40" } } },
  } as AuditEntry;
  const call: AuditTransactionCall = {
    kind: "TransactionCall", txHash: "tx-1", callIndex: 0, functionName: "agent_sell_v2",
    agent: "GABC", marketIds: ["7"], action: "sell", side: "yes", amount: 60n,
  };
  const result = reconcileDecodedEvents([sellTrace, sellTrade], [sellEntry], [call]);
  assert.equal(result.results[0]?.status, "ok");
  assert.deepEqual(result.results[0]?.evidence, {
    txHash: "tx-1", callIndex: 0, side: "yes", amount: "50", output: "45", ledger: 20, eventIndex: 1,
  });
  assert.deepEqual(result.unattributedEventIds, []);
});

test("attributes redemptions from treasury transaction-envelope arguments", () => {
  const redeemTrace: OracleDeskEvent = { ...trace, action: "redeem" };
  const closed: OracleDeskEvent = { ...meta, contract: "treasury", contractId: "T", id: "20-4-0", kind: "PositionClosed", marketId: 7n, amount: 25n };
  const redeemEntry = { ...auditEntry, recordedDecision: { action: "redeem", amount: "", minSharesOut: "" }, traceContent: { ...auditEntry.traceContent, inputs: {} } } as AuditEntry;
  const call: AuditTransactionCall = {
    kind: "TransactionCall", txHash: "tx-1", callIndex: 1, functionName: "redeem",
    agent: "GABC", marketIds: ["7"], action: "redeem",
  };
  const result = reconcileDecodedEvents([redeemTrace, closed], [redeemEntry], [call]);
  assert.equal(result.results[0]?.status, "ok");
  assert.deepEqual(result.unattributedEventIds, []);
});
