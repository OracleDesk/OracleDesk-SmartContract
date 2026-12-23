import assert from "node:assert/strict";
import test from "node:test";
import { buildManifestV2 } from "./merkle.js";
import { batchManifestMembership } from "./audit-merkle.js";

const network = "11".repeat(32);
const registry = "C" + "A".repeat(55);
const agent = "G" + "A".repeat(55);
const traces = [
  { traceHash: "01".repeat(32), cid: "bafy-trace-1", marketId: "1", action: "buy" },
  { traceHash: "02".repeat(32), cid: "bafy-trace-2", marketId: "2", action: "sell" },
  { traceHash: "03".repeat(32), cid: "bafy-trace-3", marketId: "3", action: "redeem" },
];

test("audit verifies v2 batch membership, including odd-node promotion", () => {
  const built = buildManifestV2({ network, registry, agent, createdAtLedger: 100, traces });
  const batch = { agent, root: built.tree.root, leafCount: built.tree.leafCount, manifestCid: "bafy-manifest" };
  const membership = batchManifestMembership({
    manifest: built.manifest, batch, agent, traceHash: traces[2]!.traceHash,
    cid: traces[2]!.cid, network, registry,
  });
  assert.ok(membership);
  assert.equal(membership.index, 2);
  assert.equal(membership.proof.length, 1);
});

test("audit supports legacy v1 manifests while still verifying their anchored root", () => {
  const built = buildManifestV2({ network, registry, agent, createdAtLedger: 100, traces });
  const manifestV1 = {
    version: "oracledesk.batch.manifest.v1",
    root: built.tree.root,
    leafCount: built.tree.leafCount,
    publishedAt: 100,
    traces: built.manifest.traces,
  };
  const batch = { agent, root: built.tree.root, leafCount: built.tree.leafCount, manifestCid: "bafy-v1-manifest" };
  const membership = batchManifestMembership({
    manifest: manifestV1, batch, agent, traceHash: traces[0]!.traceHash,
    cid: traces[0]!.cid, network, registry,
  });
  assert.equal(membership?.index, 0);
});

test("audit rejects a manifest with a mismatched deployment, root, or trace locator", () => {
  const built = buildManifestV2({ network, registry, agent, createdAtLedger: 100, traces });
  const batch = { agent, root: built.tree.root, leafCount: built.tree.leafCount, manifestCid: "bafy-manifest" };
  const base = { manifest: built.manifest, batch, agent, traceHash: traces[1]!.traceHash, cid: traces[1]!.cid, network, registry };
  assert.throws(() => batchManifestMembership({ ...base, network: "22".repeat(32) }), /does not match/);
  assert.throws(() => batchManifestMembership({ ...base, batch: { ...batch, root: "ff".repeat(32) } }), /does not match/);
  assert.throws(() => batchManifestMembership({ ...base, cid: "bafy-other" }), /locator/);
});

test("audit distinguishes an individually published trace from a batch member", () => {
  const built = buildManifestV2({ network, registry, agent, createdAtLedger: 100, traces });
  const batch = { agent, root: built.tree.root, leafCount: built.tree.leafCount, manifestCid: "bafy-manifest" };
  assert.equal(batchManifestMembership({
    manifest: built.manifest, batch, agent, traceHash: "04".repeat(32),
    cid: "bafy-unbatched", network, registry,
  }), undefined);
});
