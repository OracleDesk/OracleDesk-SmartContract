import assert from "node:assert/strict";
import test from "node:test";
import { Keypair, nativeToScVal, xdr } from "@stellar/stellar-sdk";
import { encodeCall, hashBatch, hashOperation, hashOperationPortable } from "./timelock-ops.js";

const target = "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAD2KM";
const timelock = "CAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAD2KM";
const salt = "11".repeat(32);
const args = [nativeToScVal(123n, { type: "i128" })];
const call = { target, fnName: "collect_market_fees", args };

test("operation ids are deterministic, salted, and deployment-bound", () => {
  const id = hashOperation("Test SDF Network ; September 2015", timelock, call, null, salt);
  assert.equal(id, hashOperation("Test SDF Network ; September 2015", timelock, call, null, salt));
  assert.notEqual(id, hashOperation("Test SDF Network ; September 2015", timelock, call, null, "22".repeat(32)));
  assert.notEqual(id, hashOperation("Public Global Stellar Network ; September 2015", timelock, call, null, salt));
  assert.notEqual(id, hashOperation("Test SDF Network ; September 2015", Keypair.random().publicKey(), call, null, salt));
  assert.notEqual(id, hashOperationPortable(call, null, salt));
});

test("batch ids commit to order, calls, predecessor, and salt", () => {
  const second = { target, fnName: "set_paused", args: [xdr.ScVal.scvBool(true)] };
  const id = hashBatch("Test SDF Network ; September 2015", timelock, [call, second], null, salt);
  assert.notEqual(id, hashBatch("Test SDF Network ; September 2015", timelock, [second, call], null, salt));
  assert.notEqual(id, hashBatch("Test SDF Network ; September 2015", timelock, [call, second], "22".repeat(32), salt));
  assert.throws(() => hashBatch("test", timelock, [], null, salt), RangeError);
  assert.throws(() => hashBatch("test", timelock, Array.from({ length: 9 }, () => call), null, salt), RangeError);
});

test("call encoding rejects non-Symbol function names and malformed hashes", () => {
  assert.throws(() => encodeCall({ ...call, fnName: "not valid" }), TypeError);
  assert.throws(() => hashOperation("test", timelock, call, null, "bad"), TypeError);
  assert.throws(() => encodeCall({ ...call, args: [nativeToScVal("x".repeat(5_000), { type: "string" })] }), RangeError);
});
