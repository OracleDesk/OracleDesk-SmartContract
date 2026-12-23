import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";
import { canonicalize } from "../core/trace.js";
import { verifyTraceHash } from "./audit.js";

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
