import { createHash } from "node:crypto";
import { canonicalize } from "@oracledesk/core/canonical";

/** Stable, non-secret identity of the decision engine that produced traces. */
export interface AgentManifestV1 {
  schema: "oracledesk.agent-manifest.v1";
  strategy: { name: string; version: string; gitCommit: string };
  model: { provider: string; id: string } | null;
  promptTemplateSha256: string | null;
  configSha256: string;
  runtime: { node: string; lockfileSha256: string };
}

export interface AgentManifestInput {
  strategy: AgentManifestV1["strategy"];
  model?: AgentManifestV1["model"];
  promptTemplate?: string | Uint8Array | null;
  /** Already parsed agent config; only the allow-listed decision sections are committed. */
  config: Record<string, unknown>;
  nodeVersion: string;
  lockfile: string | Uint8Array;
}

/**
 * Deliberately narrow: operational settings, credentials, endpoints and paths
 * must not change the identity of a decision engine. Add a key here only when
 * it can change the action selected by the agent.
 */
export const DECISION_CONFIG_ALLOWLIST = [
  "strategy",
  "tunables",
  "risk",
  "sizing",
  "fairValue",
  "fee",
  "trading",
  "maker",
  "inventory",
  "arb",
  "watcher",
  "restore",
  "execution",
] as const;

const SECRET_KEY = /(?:secret|private|password|token|mnemonic|seed|rpc|url|endpoint|path|credential)/i;

function sanitize(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sanitize);
  if (value && typeof value === "object") {
    const out: Record<string, unknown> = {};
    for (const [key, child] of Object.entries(value as Record<string, unknown>).sort(([a], [b]) => a.localeCompare(b))) {
      if (!SECRET_KEY.test(key)) out[key] = sanitize(child);
    }
    return out;
  }
  if (typeof value === "bigint") return value.toString();
  if (value === null || ["string", "number", "boolean"].includes(typeof value)) return value;
  throw new TypeError("manifest config must contain only JSON-compatible values");
}

/** Returns a canonical, secret-free subset of decision-affecting config. */
export function redactedDecisionConfig(config: Record<string, unknown>): Record<string, unknown> {
  const selected: Record<string, unknown> = {};
  for (const key of DECISION_CONFIG_ALLOWLIST) {
    if (Object.prototype.hasOwnProperty.call(config, key)) selected[key] = sanitize(config[key]);
  }
  return selected;
}

function sha256(value: string | Uint8Array): string {
  return createHash("sha256").update(value).digest("hex");
}

export function buildAgentManifest(input: AgentManifestInput): AgentManifestV1 {
  const promptTemplateSha256 = input.promptTemplate == null ? null : sha256(input.promptTemplate);
  const lockfileSha256 = sha256(input.lockfile);
  const configSha256 = sha256(canonicalize(redactedDecisionConfig(input.config)));
  if (!input.strategy.name || !input.strategy.version || !/^[0-9a-f]{7,40}$/i.test(input.strategy.gitCommit)) {
    throw new TypeError("manifest strategy requires a name, version and git commit");
  }
  return {
    schema: "oracledesk.agent-manifest.v1",
    strategy: { ...input.strategy },
    model: input.model ? { ...input.model } : null,
    promptTemplateSha256,
    configSha256,
    runtime: { node: input.nodeVersion, lockfileSha256 },
  };
}

/** Domain-separated hash: sha256("oracledesk.manifest.v1" || canonical JSON). */
export function manifestHash(manifest: AgentManifestV1): Buffer {
  if (manifest.schema !== "oracledesk.agent-manifest.v1") throw new TypeError("unsupported manifest schema");
  return createHash("sha256")
    .update("oracledesk.manifest.v1")
    .update(canonicalize(manifest))
    .digest();
}
