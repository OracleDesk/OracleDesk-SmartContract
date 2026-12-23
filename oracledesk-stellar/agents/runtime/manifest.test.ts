import assert from "node:assert/strict";
import test from "node:test";
import { ensureAgentManifest, ManifestMismatchError, type ManifestRegistry } from "./manifest.js";
import { buildAgentManifest } from "../core/manifest.js";
import type { TraceStore } from "../core/trace.js";

const manifest = buildAgentManifest({
  strategy: { name: "trader", version: "1.0.0", gitCommit: "abcdef0123456789abcdef0123456789abcdef01" },
  config: { tunables: { maxExposureBps: 500 } }, nodeVersion: "v22.12.0", lockfile: "lock",
});
function fixture(initial?: { version: number; hash: string }) {
  let head = initial;
  const commits: Array<{ hash: string; uri: string }> = [];
  const registry: ManifestRegistry = {
    async manifestHead() { return head; },
    async commitManifest(_agent, hash, uri) {
      const version = (head?.version ?? 0) + 1;
      head = { version, hash: hash.toString("hex") };
      commits.push({ hash: hash.toString("hex"), uri });
      return version;
    },
  };
  const traceStore: TraceStore = { async put(hash) { return { cid: `local://${hash}.json` }; } };
  return { registry, traceStore, commits, get head() { return head; } };
}
test("accepts an identical committed manifest without another commit", async () => {
  const f = fixture({ version: 4, hash: (await import("../core/manifest.js")).manifestHash(manifest).toString("hex") });
  assert.deepEqual(await ensureAgentManifest({ agent: "GABC", manifest, registry: f.registry, traceStore: f.traceStore }), {
    version: 4, hash: f.head!.hash, committed: false,
  });
  assert.equal(f.commits.length, 0);
});
test("refuses a missing or changed manifest unless auto-commit is enabled", async () => {
  const f = fixture();
  await assert.rejects(ensureAgentManifest({ agent: "GABC", manifest, registry: f.registry, traceStore: f.traceStore }), ManifestMismatchError);
});
test("uploads, commits and confirms a changed manifest in auto-commit mode", async () => {
  const f = fixture();
  const result = await ensureAgentManifest({ agent: "GABC", manifest, registry: f.registry, traceStore: f.traceStore, autoCommit: true });
  assert.equal(result.version, 1);
  assert.equal(result.committed, true);
  assert.equal(f.commits.length, 1);
});
