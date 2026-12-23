import { buildTree, cleanHex, proofFor, verifyInclusion, type BatchManifest, type BatchManifestV2 } from "./merkle.js";

export interface AnchoredTraceBatch {
  agent: string;
  root: string;
  leafCount: number;
  manifestCid: string;
}

export interface BatchMembership {
  index: number;
  proof: string[];
}

/**
 * Validate the complete v2 batch manifest against the on-chain batch record,
 * then derive and locally verify the trace's inclusion proof.
 */
export function batchManifestMembership(input: {
  manifest: unknown;
  batch: AnchoredTraceBatch;
  agent: string;
  traceHash: string;
  cid: string;
  network: string;
  registry: string;
}): BatchMembership | undefined {
  if (!input.manifest || typeof input.manifest !== "object") throw new Error("batch manifest is not an object");
  const raw = input.manifest as BatchManifest | BatchManifestV2;
  const isV2 = raw.version === "oracledesk.batch.manifest.v2";
  const manifest = raw as BatchManifestV2;
  const common = raw as BatchManifest;
  if (
    (raw.version !== "oracledesk.batch.manifest.v1" && !isV2) ||
    (isV2 && (
      manifest.agent !== input.agent || manifest.agent !== input.batch.agent ||
      cleanHex(manifest.network) !== cleanHex(input.network) ||
      manifest.registry !== input.registry ||
      manifest.leafEncoding !== "sha256(0x00||trace_hash)" ||
      manifest.nodeEncoding !== "sha256(0x01||l||r)" ||
      manifest.oddNode !== "promote"
    )) ||
    cleanHex(common.root) !== cleanHex(input.batch.root) ||
    common.leafCount !== input.batch.leafCount ||
    !Array.isArray(common.traces) ||
    common.leafCount < 1 || common.leafCount > 4096
  ) {
    throw new Error("batch manifest does not match the on-chain batch record");
  }

  const seen = new Set<string>();
  const hashes = common.traces.map((entry, index) => {
    if (!entry || entry.index !== index || typeof entry.traceHash !== "string" || typeof entry.cid !== "string") {
      throw new Error("batch manifest entries are malformed or out of order");
    }
    const hash = cleanHex(entry.traceHash);
    if (!/^[0-9a-f]{64}$/.test(hash) || seen.has(hash)) throw new Error("batch manifest has an invalid or duplicate trace hash");
    seen.add(hash);
    return hash;
  });
  const tree = buildTree(hashes);
  if (cleanHex(tree.root) !== cleanHex(input.batch.root)) throw new Error("batch manifest Merkle root is invalid");

  const targetHash = cleanHex(input.traceHash);
  const matches = common.traces.filter((entry) => cleanHex(entry.traceHash) === targetHash);
  if (matches.length === 0) return undefined;
  if (matches.length !== 1 || matches[0]!.cid !== input.cid) {
    throw new Error("batch manifest trace locator does not match the registry trace");
  }
  const index = matches[0]!.index;
  const proof = proofFor(tree, index);
  if (!verifyInclusion(input.batch.root, input.batch.leafCount, targetHash, index, proof)) {
    throw new Error("derived Merkle inclusion proof failed local verification");
  }
  return { index, proof };
}
