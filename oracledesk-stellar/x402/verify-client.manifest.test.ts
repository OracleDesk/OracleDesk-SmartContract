import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import test from "node:test";
import { verifyManifestBinding, verifyTraceResponse } from "./verify-client.js";

const hash = "ab".repeat(32);
test("accepts an exact v3 manifest registry binding", () => {
  assert.equal(verifyManifestBinding({ schemaVersion: 3, manifest: { version: 2, hash } }, { version: 2, hash }), true);
});
test("rejects mismatched versions, hashes and malformed envelopes", () => {
  assert.equal(verifyManifestBinding({ schemaVersion: 3, manifest: { version: 3, hash } }, { version: 2, hash }), false);
  assert.equal(verifyManifestBinding({ schemaVersion: 3, manifest: { version: 2, hash: "cd".repeat(32) } }, { version: 2, hash }), false);
  assert.equal(verifyManifestBinding({ schemaVersion: 2 }, { version: 2, hash }), false);
  assert.equal(verifyManifestBinding({ schemaVersion: 3, manifest: { version: 2, hash } }, undefined), false);
});
test("normalizes a 0x-prefixed registry hash", () => {
  assert.equal(verifyManifestBinding({ schemaVersion: 3, manifest: { version: 1, hash } }, { version: 1, hash: `0x${hash}` }), true);
});

test("client response verification fails closed for v3 without a registry record", async () => {
  const trace = { schemaVersion: 3, manifest: { version: 2, hash } };
  const bytes = new TextEncoder().encode(JSON.stringify(trace));
  const onChainHash = createHash("sha256").update(bytes).digest("hex");
  await assert.rejects(verifyTraceResponse(new Response(bytes), onChainHash), /manifest/);
  const verified = await verifyTraceResponse(new Response(bytes), onChainHash, { version: 2, hash });
  assert.equal(verified.verified, true);
});
