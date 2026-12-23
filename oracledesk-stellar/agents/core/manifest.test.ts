import assert from "node:assert/strict";
import test from "node:test";
import { buildAgentManifest, manifestHash, redactedDecisionConfig } from "./manifest.js";

const base = {
  strategy: { name: "market-maker", version: "1.2.0", gitCommit: "0123456789abcdef0123456789abcdef01234567" },
  model: null, promptTemplate: null,
  config: { tunables: { maxExposureBps: 500, maxOrderStroops: "1000", signingSecret: "never-commit" }, rpcUrl: "https://private.example", unrelated: true },
  nodeVersion: "v22.12.0", lockfile: '{"lockfileVersion":3}',
};

test("manifest commits to decision config but excludes operational secrets and unrelated settings", () => {
  const a = buildAgentManifest(base);
  const b = buildAgentManifest({ ...base, config: { ...base.config, rpcUrl: "https://different.example", unrelated: false, tunables: { maxExposureBps: 500, maxOrderStroops: "1000", signingSecret: "rotated" } } });
  assert.equal(a.configSha256, b.configSha256);
  assert.deepEqual(redactedDecisionConfig(base.config), { tunables: { maxExposureBps: 500, maxOrderStroops: "1000" } });
});

test("manifest hash matches the checked-in v1 golden vector", () => {
  const manifest = buildAgentManifest(base);
  assert.equal(manifestHash(manifest).toString("hex"), "391286b2aa6ae96616b57be6963dfad3165880f099651416293b3e253d6c9f48");
});

test("manifest hash changes when decision identity changes", () => {
  const a = buildAgentManifest(base);
  const b = buildAgentManifest({ ...base, strategy: { ...base.strategy, version: "1.2.1" } });
  assert.notEqual(manifestHash(a).toString("hex"), manifestHash(b).toString("hex"));
  assert.equal(manifestHash(a).length, 32);
});

test("manifest rejects malformed source identity", () => {
  assert.throws(() => buildAgentManifest({ ...base, strategy: { ...base.strategy, gitCommit: "latest" } }), /git commit/);
});

test("manifest allow-list captures the runtime decision sections", () => {
  const input = {
    strategy: base.strategy,
    config: { trading: { minEdgeBps: 125 }, maker: { confidenceThresholdBps: 7000 }, fee: { maxDailyFees: { trade: "1000" } } },
    nodeVersion: base.nodeVersion,
    lockfile: base.lockfile,
  };
  const original = buildAgentManifest(input);
  const changed = buildAgentManifest({ ...input, config: { ...input.config, trading: { minEdgeBps: 126 } } });
  assert.notEqual(manifestHash(original).toString("hex"), manifestHash(changed).toString("hex"));
});
