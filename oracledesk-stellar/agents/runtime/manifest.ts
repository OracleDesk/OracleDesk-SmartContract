import { canonicalize } from "@oracledesk/core/canonical";
import { manifestHash, type AgentManifestV1 } from "../core/manifest.js";
import type { TraceStore } from "../core/trace.js";

export interface ManifestHead {
  version: number;
  hash: string;
}
export interface ManifestRegistry {
  manifestHead(agent: string): Promise<ManifestHead | undefined>;
  commitManifest(agent: string, hash: Buffer, uri: string): Promise<number>;
}
export interface ManifestStartupOptions {
  agent: string;
  manifest: AgentManifestV1;
  registry: ManifestRegistry;
  traceStore: TraceStore;
  autoCommit?: boolean;
}
export class ManifestMismatchError extends Error {
  constructor(readonly expectedHash: string, readonly committedHash?: string) {
    super(committedHash ? `agent manifest differs from registry head (${committedHash} != ${expectedHash})` : "agent has no committed manifest");
    this.name = "ManifestMismatchError";
  }
}

/**
 * Verifies the runtime's engine identity against the registry before any task
 * is started. Auto-commit uploads the canonical manifest first, then commits
 * its digest; an upload/commit failure prevents startup.
 */
export async function ensureAgentManifest(options: ManifestStartupOptions): Promise<{ version: number; hash: string; committed: boolean }> {
  const hashBytes = manifestHash(options.manifest);
  const hash = hashBytes.toString("hex");
  const head = await options.registry.manifestHead(options.agent);
  if (head && head.hash.toLowerCase().replace(/^0x/, "") === hash) {
    if (!Number.isSafeInteger(head.version) || head.version < 1) throw new Error("registry returned an invalid manifest version");
    return { version: head.version, hash, committed: false };
  }
  if (!options.autoCommit) throw new ManifestMismatchError(hash, head?.hash);
  const json = canonicalize(options.manifest);
  const stored = await options.traceStore.put(hash, json);
  if (!stored.cid || stored.cid.length > 200) throw new Error("manifest trace store returned an invalid URI");
  const version = await options.registry.commitManifest(options.agent, hashBytes, stored.cid);
  if (!Number.isSafeInteger(version) || version < 1 || (head && version <= head.version)) {
    throw new Error("registry returned a non-monotonic manifest version");
  }
  const confirmed = await options.registry.manifestHead(options.agent);
  if (!confirmed || confirmed.version !== version || confirmed.hash.toLowerCase().replace(/^0x/, "") !== hash) {
    throw new Error("manifest commit could not be confirmed from the registry");
  }
  return { version, hash, committed: true };
}
