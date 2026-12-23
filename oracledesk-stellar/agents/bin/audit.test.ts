import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { canonicalize } from "../core/trace.js";
import { parseEventLog, signAuditReport, validationClass, verifyAuditReport, verifyTraceHash } from "./audit.js";
import { Keypair } from "@stellar/stellar-sdk";

test("audit verifies the canonical trace hash independent of JSON whitespace and key order", async () => {
  const first = JSON.stringify({ agent: "G...", action: "buy", timestamp: 10, inputs: { amount: "42" } });
  const second = '{\n  "inputs": { "amount": "42" }, "timestamp": 10, "action": "buy", "agent": "G..."\n}';
  const expected = createHash("sha256").update(canonicalize(JSON.parse(first))).digest("hex");
  assert.equal(await verifyTraceHash(first, expected), true);
  assert.equal(await verifyTraceHash(second, expected), true);
});

test("audit rejects tampered trace content and malformed JSON", async () => {
  const original = '{"agent":"G...","action":"buy","timestamp":10,"inputs":{}}';
  const expected = createHash("sha256").update(canonicalize(JSON.parse(original))).digest("hex");
  assert.equal(await verifyTraceHash('{"agent":"G...","action":"sell","timestamp":10,"inputs":{}}', expected), false);
  assert.equal(await verifyTraceHash("{not-json", expected), false);
});

test("audit accepts 0x-prefixed registry hashes", async () => {
  const content = '{"action":"skip","agent":"G...","inputs":{},"timestamp":1}';
  const expected = createHash("sha256").update(canonicalize(JSON.parse(content))).digest("hex");
  assert.equal(await verifyTraceHash(content, `0x${expected}`), true);
});

test("audit event logs retain transaction-envelope attribution separately from contract events", () => {
  const dir = mkdtempSync(join(tmpdir(), "oracledesk-audit-"));
  const path = join(dir, "events.jsonl");
  try {
    writeFileSync(path, [
      JSON.stringify({ kind: "TransactionCall", txHash: "tx-1", callIndex: 0, functionName: "agent_sell_v2", agent: "GAGENT", marketIds: ["7"], action: "sell", side: "yes", amount: "250" }),
      JSON.stringify({ kind: "Trade", id: "1-2", ledger: 10, closedAt: 100, txHash: "tx-1", contract: "market_core", contractId: "C...", marketId: "7", trader: "CTREASURY", outcome: "Yes", isBuy: false, collateral: "200", shares: "250", fee: "1", reserveYes: "900", reserveNo: "1100" }),
    ].join("\n") + "\n");
    const parsed = parseEventLog(path);
    assert.equal(parsed.events.length, 1);
    assert.equal(parsed.events[0]?.marketId, 7n);
    assert.equal(parsed.transactionCalls.length, 1);
    assert.equal(parsed.transactionCalls[0]?.agent, "GAGENT");
    assert.equal(parsed.transactionCalls[0]?.amount, 250n);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("exported event logs preserve RPC retention gaps for offline audits", () => {
  const dir = mkdtempSync(join(tmpdir(), "oracledesk-audit-gap-"));
  const path = join(dir, "events.jsonl");
  try {
    writeFileSync(path, JSON.stringify({ kind: "EventSourceGap", message: "RPC retention begins at ledger 50; requested from 10" }) + "\n");
    const parsed = parseEventLog(path);
    assert.equal(parsed.retentionGap, "RPC retention begins at ledger 50; requested from 10");
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("audit preserves every non-valid registry verdict instead of treating it as Valid", () => {
  assert.equal(validationClass({ tag: "Valid" }), "ok");
  assert.equal(validationClass({ tag: "Late" }), "late");
  assert.equal(validationClass({ tag: "HashMismatch" }), "rejected");
  assert.equal(validationClass({ tag: "Flagged" }), "rejected");
  assert.equal(validationClass({ tag: "AgentRevokedAfter" }), "rejected");
  assert.equal(validationClass({ tag: "KeyCompromised" }), "rejected");
  assert.equal(validationClass(undefined), "legacy-unchecked");
});

test("audit report signatures cover the canonical report and reject tampering", () => {
  const report = {
    version: 1 as const,
    reportId: "0123456789abcdef",
    generatedAt: 1,
    agent: "GAGENT",
    entries: [],
    manifestVersions: [],
    exitCode: 0 as const,
    summary: { totalTraces: 0, matchedCount: 0, deviationCount: 0, mismatchCount: 0, unverifiableCount: 0 },
  };
  const signed = signAuditReport(report, Keypair.random().secret());
  assert.equal(verifyAuditReport(signed), true);
  assert.equal(verifyAuditReport({ ...signed, reportId: "fedcba9876543210" }), false);
});
