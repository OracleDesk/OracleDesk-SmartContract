import assert from "node:assert/strict";
import test from "node:test";
import { verifyManifestBinding } from "./verify-client.js";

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
