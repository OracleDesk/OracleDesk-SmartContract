#!/usr/bin/env -S npx tsx
/**
 * End-to-end trace integrity and on-chain action reconciliation CLI.
 * Verifies registry records and content-addressed traces, then reconciles
 * decisions with treasury and market-core events without re-running strategies.
 *
 * Usage:
 *   ./agents/bin/audit.ts trace <traceId>
 *   ./agents/bin/audit.ts market <marketId> [--agent <address>]
 *   ./agents/bin/audit.ts agent <address> [--from <ledger> --to <ledger>]
 *   ./agents/bin/audit.ts chain <agent>
 *   ./agents/bin/audit.ts export-events <startLedger> <endLedger> [file]
 *   ./agents/bin/audit.ts verify-report <file>
 *
 * `chain` walks an agent's registry hash chain from genesis and checks every
 * link and Ed25519 attestation locally (#349). It exits 1 if any check fails.
 */

import "dotenv/config";
import { Address, Keypair, StrKey, scValToNative, xdr, rpc } from "@stellar/stellar-sdk";
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { redactString } from "../core/redact.js";
import { canonicalize } from "../core/trace.js";
import { verifyTraceAttestation } from "../core/signing.js";
import { reconcileDecodedEvents, type AuditTransactionCall } from "../core/audit-events.js";
import { EventDecoder, type OracleDeskEvent } from "../core/events/decode.js";
import { batchManifestMembership, type AnchoredTraceBatch } from "../core/audit-merkle.js";
import type { ChainEntryRead, Deployments, StellarAdapter } from "../stellar/adapter.js";
import { checkCidAgainstTraceHash, gatewayUrl, parseTraceLocator, verifyChain, type ChainVerdict } from "../core/trace-verification.js";
export interface AuditTraceRecord {
  traceId: string;
  ipfsCid: string;
  traceHash: string;
  verdict?: { tag: string };
  manifest?: { version: number; hash: string };
  agent?: string;
  marketId?: bigint;
  action?: import("../core/trace.js").TraceActionType;
  signature?: { publicKey: Buffer; signature: Buffer };
}
export interface AuditTraceRepository {
  get(traceId: string): Promise<AuditTraceRecord | undefined>;
  listMarket?(marketId: string): Promise<string[]>;
  listAgent?(agent: string): Promise<string[]>;
  listAgentBatches?(agent: string): Promise<string[]>;
  getBatch?(batchId: string): Promise<AnchoredTraceBatch>;
  verifyTraceInclusion?(batchId: string, traceHash: string, index: number, proof: string[]): Promise<boolean>;
  verifyAgentChain?(agent: string): Promise<ChainAuditReport>;
}
export interface AuditEntry {
  traceId: string;
  recordedDecision: { action: string; amount: string; minSharesOut: string };
  reDerivedDecision: { action: string; amount: string; minSharesOut: string };
  onChainEffect: { txHash: string; amount: string; shares: string };
  traceContent: { hash: string; inputs: Record<string, unknown>; strategyVersion: string; timestamp: number };
  verdict: "match" | "deviation" | "mismatch" | "unverifiable";
  validation?: ValidationClass;
  deviationReason?: string;
  timestamp: number;
  signature?: string;
  integrity?: {
    hash: "ok" | "mismatch" | "unavailable";
    cid: "ok" | "trace-hash-only" | "mismatch";
    signature: "ok" | "bad" | "unsigned";
    chain?: "ok" | "bad" | "unavailable";
    registryVerdict?: string;
    merkle?: "ok" | "unbatched" | "bad" | "unavailable";
  };
  manifestVersion?: number;
  batchId?: string;
  batchIndex?: number;
}
async function verifyBatchMembership(
  record: AuditTraceRecord,
  repository: AuditTraceRepository,
  ipfsGateway: string,
): Promise<{ status: "ok" | "unbatched" | "bad" | "unavailable"; batchId?: string; index?: number; reason?: string }> {
  if (!record.agent || !repository.listAgentBatches || !repository.getBatch || !repository.verifyTraceInclusion) {
    return { status: "unavailable", reason: "registry reader does not expose batch inclusion methods" };
  }
  let batchIds: string[];
  try { batchIds = await repository.listAgentBatches(record.agent); }
  catch (error) { return { status: "unavailable", reason: error instanceof Error ? error.message : "batch index unavailable" }; }
  for (const batchId of batchIds) {
    let batch: AnchoredTraceBatch;
    let manifestText: string;
    try {
      batch = await repository.getBatch(batchId);
      if (batch.agent !== record.agent) continue;
      manifestText = await fetchTraceContent(batch.manifestCid, ipfsGateway);
    } catch (error) {
      return { status: "unavailable", reason: error instanceof Error ? error.message : "batch manifest unavailable" };
    }
    try {
      const manifestHash = createHash("sha256").update(Buffer.from(manifestText, "utf8")).digest("hex");
      const manifestCidCheck = checkCidAgainstTraceHash(parseTraceLocator(batch.manifestCid), manifestHash);
      if (manifestCidCheck.level === "cid-multihash" && !manifestCidCheck.ok) {
        return { status: "bad", reason: "batch manifest CID multihash does not match its content" };
      }
      const { deployments, networkPassphrase } = registryConnection();
      const manifest = JSON.parse(manifestText) as unknown;
      const membership = batchManifestMembership({
        manifest, batch, agent: record.agent, traceHash: record.traceHash, cid: record.ipfsCid,
        network: createHash("sha256").update(networkPassphrase, "utf8").digest("hex"),
        registry: deployments.contracts.reasoning_registry,
      });
      if (!membership) continue;
      const verified = await repository.verifyTraceInclusion(batchId, record.traceHash, membership.index, membership.proof);
      if (!verified) return { status: "bad", reason: "reasoning-registry rejected the Merkle inclusion proof" };
      return { status: "ok", batchId, index: membership.index };
    } catch (error) {
      return { status: "bad", reason: error instanceof Error ? error.message : "batch inclusion verification failed" };
    }
  }
  return { status: "unbatched" };
}

export function signAuditReport(report: AuditReport, secret: string): AuditReport {
  const keypair = Keypair.fromSecret(secret);
  const unsigned = { ...report, signer: keypair.publicKey() };
  return { ...unsigned, signature: keypair.sign(Buffer.from(canonicalize(unsigned), "utf8")).toString("base64") };
}

export function verifyAuditReport(report: AuditReport): boolean {
  if (!report.signer || !report.signature) return false;
  const { signature, ...payload } = report;
  return Keypair.fromPublicKey(report.signer).verify(Buffer.from(canonicalize(payload), "utf8"), Buffer.from(signature, "base64"));
}

export interface AuditReport {
  version: 1;
  reportId: string;
  generatedAt: number;
  agent: string;
  market?: string;
  entries: AuditEntry[];
  reconciliation?: ReturnType<typeof reconcileDecodedEvents>;
  eventSourceGap?: string;
  manifestVersions: Array<{ version: number; count: number }>;
  exitCode: 0 | 2 | 3 | 4;
  summary: {
    totalTraces: number;
    matchedCount: number;
    deviationCount: number;
    mismatchCount: number;
    unverifiableCount: number;
  };
  signer?: string;
  signature?: string;
}

/**
 * #322: how far the registry validated a trace's action against market state
 * at publish time. `late`: a Buy/Sell inside the post-close grace window;
 * `legacy-unchecked`: no verdict available (e.g. a trace published before
 * action/state validation existed, or a registry that cannot be read).
 */
export type ValidationClass = "ok" | "late" | "legacy-unchecked" | "rejected";

export function validationClass(verdict: { tag: string } | undefined): ValidationClass {
  if (!verdict) return "legacy-unchecked";
  if (verdict.tag === "Valid") return "ok";
  if (verdict.tag === "Late") return "late";
  return "rejected";
}

/**
 * Loads traces from the deployed reasoning registry (#322), using the
 * committed `deployments/testnet.json` (override with `DEPLOYMENTS_FILE`) and
 * `SOROBAN_RPC_URL` / `NETWORK_PASSPHRASE` for the connection.
 */
export async function loadTraceRepository(): Promise<AuditTraceRepository> {
  const { StellarAdapter } = await import("../stellar/adapter.js");
  const { deployments, rpcUrl, networkPassphrase } = registryConnection();
  const adapter = new StellarAdapter({
    mode: "dry-run",
    agentAddress: process.env.AGENT_ADDRESS ?? deployments.agent,
    rpcUrl,
    networkPassphrase,
    deployments,
  });
  const chainCache = new Map<string, Promise<ChainAuditReport>>();
  return {
    async get(traceId: string): Promise<AuditTraceRecord | undefined> {
      let id: bigint;
      try {
        id = BigInt(traceId);
      } catch {
        return undefined;
      }
      const metadata = await adapter.traceMetadata(id);
      const manifest = await adapter.traceManifest(id);
      const signature = await adapter.traceSignature(id);
      return { traceId, ipfsCid: metadata.cid, traceHash: metadata.traceHash, verdict: metadata.verdict,
        agent: metadata.agent, marketId: metadata.marketId, action: metadata.action,
        ...(signature ? { signature } : {}),
        ...(manifest ? { manifest: { version: manifest.version, hash: manifest.hash } } : {}) };
    },
    verifyAgentChain(agent: string): Promise<ChainAuditReport> {
      let pending = chainCache.get(agent);
      if (!pending) { pending = auditChain(adapter, agent); chainCache.set(agent, pending); }
      return pending;
    },
    async listAgent(agent: string): Promise<string[]> {
      const count = await adapter.agentTraceCount(agent);
      const traceIds: string[] = [];
      for (let index = 0n; index < count; index += 1n) traceIds.push((await adapter.agentTraceAt(agent, index)).toString());
      return traceIds;
    },
    async listAgentBatches(agent: string): Promise<string[]> {
      const count = await adapter.agentBatchCount(agent);
      const ids: string[] = [];
      for (let index = 0n; index < count; index += 1n) ids.push((await adapter.agentBatchAt(agent, index)).toString());
      return ids;
    },
    async getBatch(batchId: string): Promise<AnchoredTraceBatch> {
      const batch = await adapter.traceBatch(BigInt(batchId));
      return { agent: batch.agent, root: batch.root.toString("hex"), leafCount: batch.leafCount, manifestCid: batch.manifestCid };
    },
    verifyTraceInclusion(batchId: string, traceHash: string, index: number, proof: string[]): Promise<boolean> {
      return adapter.verifyTraceInclusion(BigInt(batchId), traceHash, index, proof);
    },
    async listMarket(marketId: string): Promise<string[]> {
      const id = BigInt(marketId);
      const count = await adapter.marketTraceCount(id);
      const traceIds: string[] = [];
      for (let index = 0n; index < count; index += 1n) {
        traceIds.push((await adapter.marketTraceAt(id, index)).toString());
      }
      return traceIds;
    },
  };
}

function registryConnection(): { deployments: Deployments; rpcUrl: string; networkPassphrase: string } {
  const file =
    process.env.DEPLOYMENTS_FILE ?? resolve(dirname(fileURLToPath(import.meta.url)), "../../deployments/testnet.json");
  const deployments = JSON.parse(readFileSync(file, "utf-8")) as Deployments;
  if (!deployments.contracts?.reasoning_registry) throw new Error(`${file} has no contracts.reasoning_registry`);
  return {
    deployments,
    rpcUrl: process.env.SOROBAN_RPC_URL ?? "https://soroban-testnet.stellar.org",
    networkPassphrase: process.env.NETWORK_PASSPHRASE ?? "Test SDF Network ; September 2015",
  };
}

export interface ChainAuditReport {
  agent: string;
  headSeq: bigint;
  /** Continuity from genesis to the head the registry reports. */
  links: ChainVerdict | { ok: false; reason: "head-mismatch"; atSeq: bigint };
  /** Positions whose attestation does not verify. */
  badSignatures: bigint[];
  /** Positions published without an attestation. */
  unsigned: bigint[];
  ok: boolean;
}

/**
 * Verifies `agent`'s whole chain. The registry only supplies data: links and
 * signatures are recomputed here, so a wrong read is caught, not trusted.
 */
export async function auditChain(
  registry: Pick<StellarAdapter, "agentChainHead" | "chainEntryAt" | "registryId" | "networkPassphrase">,
  agent: string,
): Promise<ChainAuditReport> {
  const head = await registry.agentChainHead(agent);
  const entries: ChainEntryRead[] = [];
  // ponytail: one read at a time; page or parallelise if chains grow past a few thousand.
  for (let seq = 1n; seq <= head.seq; seq += 1n) entries.push(await registry.chainEntryAt(agent, seq));

  const { tainted: _, ...verdict } = verifyChain(
    entries.map((e) => ({
      seq: e.seq,
      traceHash: e.traceHash.toString("hex"),
      prevTraceHash: e.prevTraceHash?.toString("hex") ?? "",
    })),
    true,
  );
  const last = entries.at(-1);
  const links: ChainAuditReport["links"] =
    verdict.ok && last && !last.traceHash.equals(head.headHash)
      ? { ok: false, reason: "head-mismatch", atSeq: head.seq }
      : verdict;

  const badSignatures: bigint[] = [];
  const unsigned: bigint[] = [];
  for (const e of entries) {
    if (!e.signature) unsigned.push(e.seq);
    else if (
      !verifyTraceAttestation(e.signature.publicKey, e.signature.signature, {
        networkPassphrase: registry.networkPassphrase,
        registryId: registry.registryId,
        agent,
        marketId: e.marketId,
        action: e.action,
        traceHash: e.traceHash,
      })
    ) badSignatures.push(e.seq);
  }
  return { agent, headSeq: head.seq, links, badSignatures, unsigned, ok: links.ok && badSignatures.length === 0 && unsigned.length === 0 };
}

async function runChainAudit(agent: string): Promise<void> {
  const { StellarAdapter } = await import("../stellar/adapter.js");
  const { deployments, rpcUrl, networkPassphrase } = registryConnection();
  const adapter = new StellarAdapter({ mode: "dry-run", agentAddress: agent, rpcUrl, networkPassphrase, deployments });
  const report = await auditChain(adapter, agent);
  console.log(JSON.stringify(report, (_k, v) => (typeof v === "bigint" ? v.toString() : v), 2));
  if (!report.ok) process.exitCode = 1;
}

const MAX_TRACE_BYTES = 256 * 1024;
const TRACE_FETCH_TIMEOUT_MS = 10_000;

export async function fetchTraceContent(cid: string, gateway: string): Promise<string> {
  const locator = parseTraceLocator(cid);
  if (locator.kind !== "ipfs") {
    throw new Error(locator.kind === "local" ? "local trace locator is not remotely fetchable" : locator.reason);
  }
  const controller = new AbortController();
  const timeout = setTimeout(() => controller.abort(), TRACE_FETCH_TIMEOUT_MS);
  try {
    const response = await fetch(gatewayUrl(gateway, locator.cid, locator.path), { signal: controller.signal });
    if (!response.ok) throw new Error(`failed to fetch CID ${cid}: HTTP ${response.status}`);
    const declaredLength = Number(response.headers.get("content-length") ?? 0);
    if (declaredLength > MAX_TRACE_BYTES) throw new Error("trace exceeds 256 KiB audit limit");
    const content = await response.text();
    if (Buffer.byteLength(content, "utf8") > MAX_TRACE_BYTES) throw new Error("trace exceeds 256 KiB audit limit");
    return content;
  } finally {
    clearTimeout(timeout);
  }
}

/** Verify canonical JSON, matching the trace producer's canonical hash rule. */
export async function verifyTraceHash(content: string, expectedHash: string): Promise<boolean> {
  try {
    const canonical = canonicalize(JSON.parse(content));
    const actual = createHash("sha256").update(canonical).digest("hex");
    return actual === expectedHash.toLowerCase().replace(/^0x/, "");
  } catch {
    return false;
  }
}


async function auditTrace(
  traceId: string,
  repository: AuditTraceRepository,
  ipfsGateway: string,
): Promise<AuditEntry> {
  const record = await repository.get(traceId);
  if (!record) {
    return {
      traceId,
      recordedDecision: { action: "", amount: "", minSharesOut: "" },
      reDerivedDecision: { action: "", amount: "", minSharesOut: "" },
      onChainEffect: { txHash: "", amount: "", shares: "" },
      traceContent: {
        hash: "",
        inputs: {},
        strategyVersion: "",
        timestamp: 0,
      },
      verdict: "unverifiable",
      deviationReason: "trace not found",
      timestamp: Date.now(),
    };
  }

  const validation = validationClass(record.verdict);

  try {
    // Verify the content-addressed locator independently from the JSON
    // trace hash. A path-bearing IPFS URI cannot prove that the root CID is
    // the trace bytes, so it remains explicitly trace-hash-only.
    const locator = parseTraceLocator(record.ipfsCid);
    const cidCheck = checkCidAgainstTraceHash(locator, record.traceHash);
    if (cidCheck.level === "cid-multihash" && !cidCheck.ok) {
      return {
        traceId,
        recordedDecision: { action: "", amount: "", minSharesOut: "" },
        reDerivedDecision: { action: "", amount: "", minSharesOut: "" },
        onChainEffect: { txHash: "", amount: "", shares: "" },
        traceContent: { hash: record.traceHash, inputs: {}, strategyVersion: "", timestamp: 0 },
        verdict: "unverifiable",
        integrity: { hash: "unavailable", cid: "mismatch", signature: "unsigned", registryVerdict: record.verdict?.tag },
        deviationReason: "CID multihash does not match the on-chain trace hash",
        timestamp: Date.now(),
        validation,
      };
    }

    const signatureStatus = record.signature && record.agent && record.marketId !== undefined && record.action
      ? (verifyTraceAttestation(record.signature.publicKey, record.signature.signature, {
          networkPassphrase: registryConnection().networkPassphrase,
          registryId: registryConnection().deployments.contracts.reasoning_registry,
          agent: record.agent, marketId: record.marketId, action: record.action,
          traceHash: Buffer.from(record.traceHash.replace(/^0x/, ""), "hex"),
        }) ? "ok" : "bad")
      : "unsigned";
    const chainStatus = record.agent && repository.verifyAgentChain
      ? ((await repository.verifyAgentChain(record.agent)).ok ? "ok" : "bad")
      : "unavailable";
    if (chainStatus === "bad") {
      return { traceId, recordedDecision: { action: "", amount: "", minSharesOut: "" },
        reDerivedDecision: { action: "", amount: "", minSharesOut: "" },
        onChainEffect: { txHash: "", amount: "", shares: "" },
        traceContent: { hash: record.traceHash, inputs: {}, strategyVersion: "", timestamp: 0 },
        verdict: "mismatch", deviationReason: "agent trace chain verification failed", timestamp: Date.now(), validation,
        integrity: { hash: "ok", cid: cidCheck.level === "cid-multihash" ? "ok" : "trace-hash-only", signature: signatureStatus, chain: "bad", registryVerdict: record.verdict?.tag } };
    }
    if (signatureStatus === "bad") {
      return { traceId, recordedDecision: { action: "", amount: "", minSharesOut: "" },
        reDerivedDecision: { action: "", amount: "", minSharesOut: "" },
        onChainEffect: { txHash: "", amount: "", shares: "" },
        traceContent: { hash: record.traceHash, inputs: {}, strategyVersion: "", timestamp: 0 },
        verdict: "mismatch", deviationReason: "trace Ed25519 signature is invalid", timestamp: Date.now(), validation,
        integrity: { hash: "ok", cid: cidCheck.level === "cid-multihash" ? "ok" : "trace-hash-only", signature: "bad", chain: chainStatus, registryVerdict: record.verdict?.tag } };
    }

    // Fetch trace content
    const content = await fetchTraceContent(record.ipfsCid, ipfsGateway);

    // Verify hash
    const hashValid = await verifyTraceHash(content, record.traceHash);
    if (!hashValid) {
      return {
        traceId,
        recordedDecision: { action: "", amount: "", minSharesOut: "" },
        reDerivedDecision: { action: "", amount: "", minSharesOut: "" },
        onChainEffect: { txHash: "", amount: "", shares: "" },
        traceContent: {
          hash: record.traceHash,
          inputs: {},
          strategyVersion: "",
          timestamp: 0,
        },
        verdict: "unverifiable",
        integrity: { hash: "mismatch", cid: cidCheck.level === "cid-multihash" ? "ok" : "trace-hash-only", signature: signatureStatus, registryVerdict: record.verdict?.tag },
        deviationReason: "hash mismatch",
        timestamp: Date.now(),
        validation,
      };
    }

    const traceData = JSON.parse(content);

    // v1 and v2 trace envelopes do not contain strategyVersion,
    // strategyVersion, decision, or onChainEffect. Never manufacture a replay result from
    // absent fields: report the verified trace as pending reconciliation
    // until an event source can prove its corresponding on-chain action.
    const schemaVersion = traceData.schemaVersion === 3 ? "v3" : traceData.schemaVersion === 2 ? "v2" : traceData.schemaVersion === undefined ? "v1" : "invalid";
    const validEnvelope =
      (schemaVersion === "v1" || schemaVersion === "v2" || schemaVersion === "v3") &&
      typeof traceData.action === "string" &&
      typeof traceData.timestamp === "number" &&
      traceData.inputs !== null &&
      typeof traceData.inputs === "object" &&
      (schemaVersion !== "v3" || (
        traceData.manifest !== null && typeof traceData.manifest === "object" &&
        Number.isSafeInteger(traceData.manifest.version) && traceData.manifest.version >= 1 &&
        typeof traceData.manifest.hash === "string" && /^[0-9a-f]{64}$/i.test(traceData.manifest.hash) &&
        record.manifest !== undefined && record.manifest.version === traceData.manifest.version &&
        record.manifest.hash.toLowerCase().replace(/^0x/, "") === traceData.manifest.hash.toLowerCase().replace(/^0x/, "")
      ));
    if (!validEnvelope) {
      return {
        traceId,
        recordedDecision: { action: "", amount: "", minSharesOut: "" },
        reDerivedDecision: { action: "", amount: "", minSharesOut: "" },
        onChainEffect: { txHash: "", amount: "", shares: "" },
        traceContent: { hash: record.traceHash, inputs: {}, strategyVersion: "", timestamp: 0 },
        verdict: "unverifiable",
        integrity: { hash: "ok", cid: cidCheck.level === "cid-multihash" ? "ok" : "trace-hash-only", signature: signatureStatus, chain: chainStatus, registryVerdict: record.verdict?.tag },
        deviationReason: "unsupported or invalid trace schema",
        timestamp: Date.now(),
        validation,
      };
    }
    const batchIntegrity = record.agent
      ? await verifyBatchMembership(record, repository, ipfsGateway)
      : { status: "unavailable" as const, reason: "trace has no agent identity for batch lookup" };
    const inputs = traceData.inputs as Record<string, unknown>;
    const order = (inputs.order && typeof inputs.order === "object" ? inputs.order : {}) as Record<string, unknown>;
    const amount = typeof order.collateralIn === "string" ? order.collateralIn : typeof order.sharesIn === "string" ? order.sharesIn : "";
    const minimum = typeof order.minSharesOut === "string" ? order.minSharesOut : typeof order.minCollateralOut === "string" ? order.minCollateralOut : "";
    return {
      traceId,
      recordedDecision: { action: traceData.action, amount, minSharesOut: minimum },
      reDerivedDecision: { action: "", amount: "", minSharesOut: "" },
      onChainEffect: { txHash: "", amount: "", shares: "" },
      traceContent: {
        hash: record.traceHash,
        inputs,
        strategyVersion: "",
        timestamp: traceData.timestamp,
      },
      integrity: { hash: "ok", cid: cidCheck.level === "cid-multihash" ? "ok" : "trace-hash-only", signature: signatureStatus, chain: chainStatus, registryVerdict: record.verdict?.tag, merkle: batchIntegrity.status },
      manifestVersion: record.manifest?.version,
      ...(batchIntegrity.batchId ? { batchId: batchIntegrity.batchId } : {}),
      ...(batchIntegrity.index === undefined ? {} : { batchIndex: batchIntegrity.index }),
      verdict: "unverifiable",
      deviationReason: batchIntegrity.reason ?? "trace integrity verified; on-chain event reconciliation is not available from the registry-only reader",
      timestamp: Date.now(),
      validation,
    };
  } catch (err) {
    return {
      traceId,
      recordedDecision: { action: "", amount: "", minSharesOut: "" },
      reDerivedDecision: { action: "", amount: "", minSharesOut: "" },
      onChainEffect: { txHash: "", amount: "", shares: "" },
      traceContent: {
        hash: record.traceHash,
        inputs: {},
        strategyVersion: "",
        timestamp: 0,
      },
      verdict: "unverifiable",
      deviationReason:
        err instanceof Error
          ? err.message
          : "unknown error during trace verification",
      timestamp: Date.now(),
        validation,
    };
  }
}


interface ParsedEventLog { events: OracleDeskEvent[]; transactionCalls: AuditTransactionCall[]; retentionGap?: string; }

interface RpcEventRange extends ParsedEventLog { retentionGap?: string; }

function treasuryCallsFromEnvelope(envelopeXdr: string, txHash: string, treasuryId: string): AuditTransactionCall[] {
  const envelope = xdr.TransactionEnvelope.fromXDR(envelopeXdr, "base64");
  let tx: xdr.Transaction;
  try { tx = envelope.v1().tx(); }
  catch { try { tx = envelope.feeBump().tx().innerTx().v1().tx(); } catch { return []; } }
  const calls: AuditTransactionCall[] = [];
  for (const [callIndex, operation] of tx.operations().entries()) {
    let invokeHost: xdr.InvokeHostFunctionOp;
    try { invokeHost = operation.body().invokeHostFunctionOp(); } catch { continue; }
    let invoke: xdr.InvokeContractArgs;
    try { invoke = invokeHost.hostFunction().invokeContract(); } catch { continue; }
    const invokedId = Buffer.from(invoke.contractAddress().contractId());
    if (!invokedId.equals(StrKey.decodeContract(treasuryId))) continue;
    const functionName = invoke.functionName().toString();
    const args = invoke.args().map((value) => scValToNative(value));
    const agentValue = args[0];
    const agent = typeof agentValue === "string" ? agentValue : agentValue instanceof Address ? agentValue.toString() : undefined;
    if (!agent) continue;
    const marketIds: string[] = [];
    let action: AuditTransactionCall["action"] | undefined;
    let side: string | undefined;
    let amount: bigint | undefined;
    if (["agent_buy", "agent_buy_v2", "agent_sell", "agent_sell_v2"].includes(functionName)) {
      if (args[1] === undefined) continue;
      marketIds.push(BigInt(String(args[1])).toString());
      action = functionName.includes("buy") ? "buy" : "sell";
      const outcome = args[2];
      side = typeof outcome === "string" ? outcome.toLowerCase() : outcome && typeof outcome === "object" ? Object.keys(outcome)[0]?.toLowerCase() : undefined;
      const amountIndex = action === "buy" ? 3 : 4;
      if (args[amountIndex] !== undefined) amount = BigInt(String(args[amountIndex]));
    } else if (["redeem", "claim_pool_remainder"].includes(functionName)) {
      if (args[1] === undefined) continue;
      marketIds.push(BigInt(String(args[1])).toString());
      action = functionName === "redeem" ? "redeem" : "claim_remainder";
    } else if (["redeem_many", "claim_pool_remainders"].includes(functionName)) {
      if (!Array.isArray(args[1])) continue;
      for (const id of args[1]) marketIds.push(BigInt(String(id)).toString());
      action = functionName === "redeem_many" ? "redeem" : "claim_remainder";
    } else continue;
    calls.push({ kind: "TransactionCall", txHash, callIndex, functionName, agent, marketIds, action, ...(side ? { side } : {}), ...(amount === undefined ? {} : { amount }) });
  }
  return calls;
}

async function fetchRpcEvents(startLedger: number, endLedger: number): Promise<RpcEventRange> {
  if (!Number.isSafeInteger(startLedger) || !Number.isSafeInteger(endLedger) || startLedger < 1 || endLedger < startLedger) {
    throw new RangeError("RPC event range must be positive integer ledgers with end >= start");
  }
  const { deployments, rpcUrl } = registryConnection();
  const ids = {
    market_core: deployments.contracts.market_core,
    resolver: deployments.contracts.resolver,
    treasury: deployments.contracts.treasury,
    reasoning_registry: deployments.contracts.reasoning_registry,
  };
  const server = new rpc.Server(rpcUrl, { allowHttp: rpcUrl.startsWith("http://") });
  const latest = await server.getLatestLedger();
  if (endLedger > latest.sequence) throw new RangeError("requested end ledger exceeds latest ledger " + latest.sequence);
  const decoder = await EventDecoder.fromBindings(ids);
  const events: OracleDeskEvent[] = [];
  let cursor: string | undefined;
  let retentionGap: string | undefined;
  for (;;) {
    let page: Awaited<ReturnType<typeof server.getEvents>>;
    try {
      page = await server.getEvents({
        startLedger,
        filters: [{ type: "contract", contractIds: Object.values(ids) }],
        pagination: { limit: 1000, ...(cursor ? { cursor } : {}) },
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      if (/oldest ledger|retention|out of range|before the oldest/i.test(message)) {
        retentionGap = "RPC retention gap for requested range " + startLedger + "-" + endLedger + ": " + message;
        break;
      }
      throw error;
    }
    if (page.oldestLedger > startLedger) {
      retentionGap = "RPC retention begins at ledger " + page.oldestLedger + "; requested from " + startLedger;
      break;
    }
    for (const raw of page.events) {
      if (raw.ledger > endLedger) continue;
      const event = decoder.decode(raw);
      if (event) events.push(event);
    }
    if (page.events.length < 1000 || !page.cursor || page.events.every((event) => event.ledger > endLedger)) break;
    cursor = page.cursor;
  }
  const treasuryTxs = [...new Set(events.filter((event) => event.contract === "treasury").map((event) => event.txHash))];
  const transactionCalls: AuditTransactionCall[] = [];
  for (const txHash of treasuryTxs) {
    const tx = await server.getTransaction(txHash);
    if (tx.status !== "SUCCESS" || !tx.envelopeXdr) continue;
    transactionCalls.push(...treasuryCallsFromEnvelope(tx.envelopeXdr, txHash, ids.treasury));
  }
  return { events: events.filter((event) => event.ledger >= startLedger && event.ledger <= endLedger), transactionCalls, ...(retentionGap ? { retentionGap } : {}) };
}

export function parseEventLog(path: string): ParsedEventLog {
  const lines = readFileSync(path, "utf8").split(/\r?\n/).filter((line) => line.trim().length > 0);
  const events: OracleDeskEvent[] = [];
  const transactionCalls: AuditTransactionCall[] = [];
  let retentionGap: string | undefined;
  lines.forEach((line, index) => {
    let value: unknown;
    try { value = JSON.parse(line); } catch { throw new Error("invalid event JSON on line " + (index + 1)); }
    if (!value || typeof value !== "object" || typeof (value as { kind?: unknown }).kind !== "string") throw new Error("event log line " + (index + 1) + " is not a decoded OracleDesk event");
    const event = value as Record<string, unknown>;
    if (event.kind === "EventSourceGap") {
      if (typeof event.message !== "string" || event.message.length === 0) throw new Error("event log line " + (index + 1) + " has an invalid EventSourceGap");
      retentionGap = event.message;
      return;
    }
    if (event.kind === "TransactionCall") {
      if (typeof event.txHash !== "string" || typeof event.agent !== "string" || !Array.isArray(event.marketIds) || typeof event.action !== "string" || !["buy", "sell", "redeem", "claim_remainder"].includes(event.action)) throw new Error("event log line " + (index + 1) + " has an invalid TransactionCall");
      if (typeof event.amount === "string" && /^-?\d+$/.test(event.amount)) event.amount = BigInt(event.amount);
      transactionCalls.push(event as unknown as AuditTransactionCall);
      return;
    }
    for (const key of ["marketId", "traceId", "amount", "marketTotal", "dailyTotal", "collateral", "shares", "fee", "reserveYes", "reserveNo", "redeemed", "lpClaimed", "cost", "proceeds", "pnl"]) if (typeof event[key] === "string" && /^-?\d+$/.test(event[key] as string)) event[key] = BigInt(event[key] as string);
    events.push(event as unknown as OracleDeskEvent);
  });
  return { events, transactionCalls, ...(retentionGap ? { retentionGap } : {}) };
}

async function main(): Promise<void> {
  const args = process.argv.slice(2);
  if (args[0] === "export-events") {
    const start = Number(args[1]);
    const end = Number(args[2]);
    if (!args[1] || !args[2]) throw new Error("export-events requires <startLedger> <endLedger> [output.jsonl]");
    const output = args[3] ?? ("events-" + start + "-" + end + ".jsonl");
    const fetched = await fetchRpcEvents(start, end);
    const exportRecords = [...fetched.events, ...fetched.transactionCalls, ...(fetched.retentionGap ? [{ kind: "EventSourceGap", message: fetched.retentionGap }] : [])];
    const serialized = exportRecords.map((event) =>
      JSON.stringify(event, (_key, value) => typeof value === "bigint" ? value.toString() : value),
    );
    writeFileSync(output, serialized.join("\n") + (serialized.length ? "\n" : ""));
    console.log("Exported " + fetched.events.length + " decoded events and " + fetched.transactionCalls.length + " transaction calls to " + output + (fetched.retentionGap ? " (INCOMPLETE: retention gap recorded)" : ""));
    if (fetched.retentionGap) { console.error("INCOMPLETE: " + fetched.retentionGap); process.exitCode = 4; }
    return;
  }
  if (args[0] === "verify-report") {
    const path = args[1];
    if (!path) throw new Error("verify-report requires a report JSON path");
    const report = JSON.parse(readFileSync(path, "utf8")) as AuditReport;
    if (!report.signer || !report.signature) { console.error("report is unsigned"); process.exitCode = 4; return; }
    const valid = verifyAuditReport(report);
    if (!valid) { console.error("report signature invalid"); process.exitCode = 2; return; }
    console.log("report signature valid");
    process.exitCode = 0;
    return;
  }
  if (args.length < 2) {
    console.error("Usage: audit.ts (trace <traceId> | market <marketId> [--agent <address>] | agent <address> | chain <agent> | export-events <from> <to> [file] | verify-report <file>) [--events file:<decoded-jsonl>|rpc:<from>:<to>] [--sign]");
    process.exit(1);
  }

  const command = args[0];
  const target = args[1]!;
  if (command === "chain") return runChainAudit(target);
  const ipfsGateway = process.env.IPFS_GATEWAY ?? "https://ipfs.io/ipfs";

  const eventsIndex = args.indexOf("--events");
  const eventSource = eventsIndex >= 0 ? args[eventsIndex + 1] : undefined;
  let eventSourceGap: string | undefined;
  let parsedEvents: ParsedEventLog | undefined;
  if (eventSource?.startsWith("file:")) {
    parsedEvents = parseEventLog(eventSource.slice(5));
    eventSourceGap = parsedEvents.retentionGap;
  }
  else if (eventSource?.startsWith("rpc:")) {
    const range = eventSource.slice(4).split(":").map(Number);
    if (range.length !== 2) throw new Error("RPC events source must be rpc:<from-ledger>:<to-ledger>");
    const fetched = await fetchRpcEvents(range[0]!, range[1]!);
    parsedEvents = { events: fetched.events, transactionCalls: fetched.transactionCalls, ...(fetched.retentionGap ? { retentionGap: fetched.retentionGap } : {}) };
    eventSourceGap = fetched.retentionGap;
  } else if (eventSource !== undefined) throw new Error("events source must be file:<decoded-jsonl> or rpc:<from-ledger>:<to-ledger>");
  const repository = await loadTraceRepository();
  const entries: AuditEntry[] = [];

  if (command === "trace") {
    const entry = await auditTrace(target, repository, ipfsGateway);
    entries.push(entry);
  } else if (command === "market") {
    if (!repository.listMarket) throw new Error("registry reader does not support market trace enumeration");
    const traceIds = await repository.listMarket(target);
    const agentIndex = args.indexOf("--agent");
    const agentFilter = agentIndex >= 0 ? args[agentIndex + 1] : undefined;
    if (agentIndex >= 0 && !agentFilter) throw new Error("--agent requires an address");
    for (const traceId of traceIds) {
      if (agentFilter && (await repository.get(traceId))?.agent !== agentFilter) continue;
      entries.push(await auditTrace(traceId, repository, ipfsGateway));
    }
    entries.sort((a, b) => BigInt(a.traceId) < BigInt(b.traceId) ? -1 : BigInt(a.traceId) > BigInt(b.traceId) ? 1 : 0);
  } else if (command === "agent") {
    if (!repository.listAgent) throw new Error("registry reader does not support agent trace enumeration");
    const traceIds = await repository.listAgent(target);
    for (const traceId of traceIds) entries.push(await auditTrace(traceId, repository, ipfsGateway));
    entries.sort((a, b) => BigInt(a.traceId) < BigInt(b.traceId) ? -1 : BigInt(a.traceId) > BigInt(b.traceId) ? 1 : 0);
  } else {
    console.error(`unknown command: ${command}`);
    process.exit(1);
  }

  const eventReconciliation = parsedEvents
    ? reconcileDecodedEvents(parsedEvents.events, entries, parsedEvents.transactionCalls)
    : undefined;
  if (eventReconciliation) {
    for (const result of eventReconciliation.results) {
      if (!result.traceId) continue;
      const entry = entries.find((candidate) => candidate.traceId === result.traceId);
      if (!entry) continue;
      entry.verdict = result.status === "ok" ? "match"
        : result.status === "trace_without_action" ? "deviation"
        : result.status === "mismatch" || result.status === "order_violation" ? "mismatch"
        : "unverifiable";
      if (result.reason) entry.deviationReason = result.reason;
      if (result.evidence) {
        entry.onChainEffect = {
          txHash: result.evidence.txHash,
          amount: result.evidence.amount ?? "",
          shares: result.evidence.output ?? "",
        };
      }
    }
  }
  const integrityFailure = entries.some((entry) =>
    entry.integrity?.merkle === "bad" || entry.integrity?.signature === "bad" || entry.validation === "rejected" ||
    /hash mismatch|CID multihash does not match|unsupported or invalid trace schema|signature is invalid|chain verification failed/i.test(entry.deviationReason ?? ""),
  );
  const reconciliationFailure = Boolean(eventReconciliation?.results.some((result) => result.status !== "ok"));
  const incomplete = !eventReconciliation || Boolean(eventSourceGap) ||
    eventReconciliation.unattributedEventIds.length > 0 ||
    entries.some((entry) => entry.verdict === "unverifiable" || entry.integrity?.merkle === "unavailable");
  const exitCode: 0 | 2 | 3 | 4 = integrityFailure ? 2 : reconciliationFailure ? 3 : incomplete ? 4 : 0;
  const reportSeed = JSON.stringify({
    command, target,
    traces: entries.map((entry) => ({ traceId: entry.traceId, hash: entry.traceContent.hash, verdict: entry.verdict, integrity: entry.integrity, batchId: entry.batchId, batchIndex: entry.batchIndex })),
    reconciliation: eventReconciliation?.results,
    unattributedEventIds: eventReconciliation?.unattributedEventIds,
    eventSourceGap,
  });
  const manifestVersionCounts = new Map<number, number>();
  for (const entry of entries) if (entry.manifestVersion !== undefined) {
    manifestVersionCounts.set(entry.manifestVersion, (manifestVersionCounts.get(entry.manifestVersion) ?? 0) + 1);
  }
  const manifestVersions = [...manifestVersionCounts.entries()].sort(([a], [b]) => a - b).map(([version, count]) => ({ version, count }));

  const report: AuditReport = {
    version: 1,
    reportId: createHash("sha256").update(reportSeed).digest("hex").slice(0, 16),
    generatedAt: Date.now(),
    agent: process.env.AGENT_ADDRESS ?? "unknown",
    market: command === "market" ? target : undefined,
    entries,
    ...(eventReconciliation ? { reconciliation: eventReconciliation } : {}),
    ...(eventSourceGap ? { eventSourceGap } : {}),
    manifestVersions,
    exitCode,
    summary: {
      totalTraces: entries.length,
      matchedCount: entries.filter((entry) => entry.verdict === "match").length,
      deviationCount: entries.filter((entry) => entry.verdict === "deviation").length,
      mismatchCount: entries.filter((entry) => entry.verdict === "mismatch").length,
      unverifiableCount: entries.filter((entry) => entry.verdict === "unverifiable").length,
    },
  };

  const signingRequested = args.includes("--sign") || Boolean(process.env.AUDIT_SIGNING_KEY);
  if (signingRequested && !process.env.AUDIT_SIGNING_KEY) throw new Error("--sign requires AUDIT_SIGNING_KEY");
  if (process.env.AUDIT_SIGNING_KEY) Object.assign(report, signAuditReport(report, process.env.AUDIT_SIGNING_KEY));
  const outputPath = `audit-report-${report.reportId}.json`;
  writeFileSync(outputPath, JSON.stringify(report, null, 2));

  console.log(`\n=== Audit Report: ${report.reportId} ===`);
  console.log(`Generated: ${new Date(report.generatedAt).toISOString()}`);
  console.log(`Agent: ${report.agent}`);
  console.log(`\nSummary:`);
  console.log(`  Total:       ${report.summary.totalTraces}`);
  console.log(`  Matched:     ${report.summary.matchedCount}`);
  console.log(`  Deviation:   ${report.summary.deviationCount}`);
  console.log(`  Mismatch:    ${report.summary.mismatchCount}`);
  console.log(`  Unverifiable: ${report.summary.unverifiableCount}`);
  console.log(`\nReport saved to: ${outputPath}`);
  process.exitCode = exitCode;
}

// Run only as a CLI, so tests can import the helpers.
if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  main().catch((err) => {
    console.error("audit failed:", redactString(err instanceof Error ? err.message : String(err)));
    process.exit(1);
  });
}
