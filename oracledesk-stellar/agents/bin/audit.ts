#!/usr/bin/env -S npx tsx
/**
 * Decision replay and audit CLI that re-derives agent actions from published traces.
 *
 * Given a trace id or market, fetches the on-chain record and trace content,
 * verifies the hash, and re-executes the recorded strategy on recorded inputs.
 * Compares the re-derived decision with both the recorded decision and the
 * actual on-chain effect, emitting a signed, machine-readable audit report.
 *
 * Usage:
 *   ./agents/bin/audit.ts trace <traceId>
 *   ./agents/bin/audit.ts market <marketId> [--agent <address>]
 *   ./agents/bin/audit.ts chain <agent>
 *
 * `chain` walks an agent's registry hash chain from genesis and checks every
 * link and Ed25519 attestation locally (#349). It exits 1 if any check fails.
 */

import "dotenv/config";
import { createHash } from "node:crypto";
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { redactString } from "../core/redact.js";
import { canonicalize } from "../core/trace.js";
import { verifyTraceAttestation } from "../core/signing.js";
import { reconcileDecodedEvents, type AuditTransactionCall } from "../core/audit-events.js";
import { EventDecoder, type OracleDeskEvent } from "../core/events/decode.js";
import type { OracleDeskEvent } from "../core/events/decode.js";
import type { ChainEntryRead, Deployments, StellarAdapter } from "../stellar/adapter.js";
import { checkCidAgainstTraceHash, gatewayUrl, parseTraceLocator, verifyChain, type ChainVerdict } from "../core/trace-verification.js";
export interface AuditTraceRecord {
  traceId: string;
  ipfsCid: string;
  traceHash: string;
  verdict?: { tag: string };
  manifest?: { version: number; hash: string };
}
export interface AuditTraceRepository {
  get(traceId: string): Promise<AuditTraceRecord | undefined>;
  listMarket?(marketId: string): Promise<string[]>;
}

export interface AuditEntry {
  traceId: string;
  recordedDecision: {
    action: string;
    amount: string;
    minSharesOut: string;
  };
  reDerivedDecision: {
    action: string;
    amount: string;
    minSharesOut: string;
  };
  onChainEffect: {
    txHash: string;
    amount: string;
    shares: string;
  };
  traceContent: {
    hash: string;
    inputs: Record<string, unknown>;
    strategyVersion: string;
    timestamp: number;
  };
  verdict: "match" | "deviation" | "mismatch" | "unverifiable";
  /** #322: publish-time action/state validation of the trace. */
  validation?: ValidationClass;
  deviationReason?: string;
  timestamp: number;
  signature?: string;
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
export type ValidationClass = "ok" | "late" | "legacy-unchecked";

export function validationClass(verdict: { tag: string } | undefined): ValidationClass {
  if (!verdict) return "legacy-unchecked";
  return verdict.tag === "Late" ? "late" : "ok";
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
      return { traceId, ipfsCid: metadata.cid, traceHash: metadata.traceHash, verdict: metadata.verdict,
        ...(manifest ? { manifest: { version: manifest.version, hash: manifest.hash } } : {}) };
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
        deviationReason: "CID multihash does not match the on-chain trace hash",
        timestamp: Date.now(),
        validation,
      };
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
        deviationReason: "hash mismatch",
        timestamp: Date.now(),
        validation,
      };
    }

    const traceData = JSON.parse(content);

    // v1 and v2 trace envelopes do not contain strategyVersion,
    // decision, or onChainEffect. Never manufacture a replay result from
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
        deviationReason: "unsupported or invalid trace schema",
        timestamp: Date.now(),
        validation,
      };
    }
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
      verdict: "unverifiable",
      deviationReason: "trace integrity verified; on-chain event reconciliation is not available from the registry-only reader",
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
          : "unknown error during re-execution",
      timestamp: Date.now(),
        validation,
    };
  }
}



interface RpcEventRange {
  events: OracleDeskEvent[];
  transactionCalls: AuditTransactionCall[];
  retentionGap?: string;
}
interface ParsedEventLog { events: OracleDeskEvent[]; transactionCalls: AuditTransactionCall[]; }

function nativeAddress(value: unknown): string | undefined {
  if (typeof value === "string") return value;
  if (value instanceof Address) return value.toString();
  return undefined;
}
function nativeSide(value: unknown): string | undefined {
  if (typeof value === "string") return value.toLowerCase();
  if (value && typeof value === "object") return Object.keys(value)[0]?.toLowerCase();
  return undefined;
}
function decodeTreasuryCalls(envelopeXdr: string, txHash: string, treasuryId: string): AuditTransactionCall[] {
  const envelope = xdr.TransactionEnvelope.fromXDR(envelopeXdr, "base64");
  const tx = (() => {
    try { return envelope.v1().tx(); }
    catch { try { return envelope.feeBump().tx().innerTx().v1().tx(); } catch { return undefined; } }
  })();
  if (!tx) return [];
  const calls: AuditTransactionCall[] = [];
  for (const [callIndex, operation] of tx.operations().entries()) {
    let invokeHost;
    try { invokeHost = operation.body().invokeHostFunctionOp(); } catch { continue; }
    if (!invokeHost) continue;
    let invoke;
    try { invoke = invokeHost.hostFunction().invokeContract(); } catch { continue; }
    if (!invoke) continue;
    const invokedContract = Buffer.from(invoke.contractAddress().contractId());
    if (!invokedContract.equals(StrKey.decodeContract(treasuryId))) continue;
    const functionName = invoke.functionName().toString();
    const args = invoke.args().map((value) => scValToNative(value));
    const agent = nativeAddress(args[0]);
    if (!agent) continue;
    const marketIds: string[] = [];
    let action: AuditTransactionCall["action"] | undefined;
    let side: string | undefined;
    let amount: bigint | undefined;
    if (["agent_buy", "agent_buy_v2", "agent_sell", "agent_sell_v2"].includes(functionName)) {
      if (args[1] === undefined) continue;
      marketIds.push(BigInt(String(args[1])).toString());
      action = functionName.includes("buy") ? "buy" : "sell";
      side = nativeSide(args[2]);
      const amountIndex = action === "buy" ? 3 : 4;
      if (args[amountIndex] !== undefined) amount = BigInt(String(args[amountIndex]));
    } else if (functionName === "redeem") {
      if (args[1] === undefined) continue;
      marketIds.push(BigInt(String(args[1])).toString()); action = "redeem";
    } else if (functionName === "redeem_many" || functionName === "claim_pool_remainders") {
      if (!Array.isArray(args[1])) continue;
      marketIds.push(...args[1].map((id) => BigInt(String(id)).toString()));
      action = functionName === "redeem_many" ? "redeem" : "claim_remainder";
    } else if (functionName === "legacy_redeem") {
      if (args[2] === undefined) continue;
      marketIds.push(BigInt(String(args[2])).toString()); action = "redeem";
    } else if (functionName === "claim_pool_remainder") {
      if (args[1] === undefined) continue;
      marketIds.push(BigInt(String(args[1])).toString()); action = "claim_remainder";
    }
    if (action && marketIds.length) calls.push({
      kind: "TransactionCall", txHash, callIndex, functionName, agent, marketIds, action,
      ...(side ? { side } : {}), ...(amount === undefined ? {} : { amount }),
    });
  }
  return calls;
}

async function fetchRpcEvents(startLedger: number, endLedger: number): Promise<RpcEventRange> {
  if (!Number.isSafeInteger(startLedger) || !Number.isSafeInteger(endLedger) || startLedger < 1 || endLedger <= startLedger) {
    throw new RangeError("event range requires positive startLedger and endLedger greater than startLedger");
  }
  const { deployments, rpcUrl } = registryConnection();
  const contractIds = [
    deployments.contracts.market_core,
    deployments.contracts.resolver,
    deployments.contracts.treasury,
    deployments.contracts.reasoning_registry,
  ];
  const decoder = await EventDecoder.fromBindings({
    market_core: contractIds[0]!,
    resolver: contractIds[1]!,
    treasury: contractIds[2]!,
    reasoning_registry: contractIds[3]!,
  });
  const server = new rpc.Server(rpcUrl);
  let response;
  try {
    response = await server.getEvents({
      startLedger,
      endLedger,
      filters: [{ type: "contract", contractIds }],
      limit: 10_000,
    });
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    if (/oldest|retention|history|ledger range/i.test(message)) {
      return { events: [], transactionCalls: [], retentionGap: `RPC retention gap for requested range [${startLedger}, ${endLedger}): ${message}` };
    }
    throw new Error(`RPC could not serve event range [${startLedger}, ${endLedger}): ${message}`);
  }
  const gaps: string[] = [];
  if (startLedger < response.oldestLedger) gaps.push(`requested start ${startLedger} predates retained ledger ${response.oldestLedger}`);
  if (endLedger - 1 > response.latestLedger) gaps.push(`requested end ${endLedger - 1} exceeds latest ledger ${response.latestLedger}`);
  if (response.events.length >= 10_000) gaps.push("RPC event page reached 10,000 events; narrow the requested ledger range");
  const events = response.events.flatMap((raw) => {
    const decoded = decoder.decode(raw);
    return decoded ? [decoded] : [];
  });
  const transactionCalls: AuditTransactionCall[] = [];
  const txHashes = [...new Set(events.map((event) => event.txHash))];
  for (const txHash of txHashes) {
    try {
      const transaction = await server.getTransaction(txHash);
      if (transaction.status !== "SUCCESS" || !transaction.envelopeXdr) {
        gaps.push(`transaction envelope unavailable for ${txHash} (status ${transaction.status})`);
        continue;
      }
      transactionCalls.push(...decodeTreasuryCalls(transaction.envelopeXdr, txHash, deployments.contracts.treasury));
    } catch (err) {
      gaps.push(`transaction envelope unavailable for ${txHash}: ${err instanceof Error ? err.message : String(err)}`);
    }
  }
  return { events, transactionCalls, ...(gaps.length ? { retentionGap: gaps.join("; ") } : {}) };
}

function serializeEvent(event: OracleDeskEvent | AuditTransactionCall): string {
  return JSON.stringify(event, (_key, value) => typeof value === "bigint" ? value.toString() : value);
}

function parseEventLog(path: string): ParsedEventLog {
  const lines = readFileSync(path, "utf8").split(/\r?\n/).filter((line) => line.trim().length > 0);
  const events: OracleDeskEvent[] = [];
  const transactionCalls: AuditTransactionCall[] = [];
  lines.forEach((line, index) => {
    let value: unknown;
    try { value = JSON.parse(line); } catch { throw new Error(`invalid event JSON on line ${index + 1}`); }
    if (!value || typeof value !== "object" || typeof (value as { kind?: unknown }).kind !== "string") {
      throw new Error(`event log line ${index + 1} is not a decoded event`);
    }
    const record = value as Record<string, unknown>;
    if (record.kind === "TransactionCall") {
      if (typeof record.txHash !== "string" || typeof record.agent !== "string" || !Array.isArray(record.marketIds)) {
        throw new Error(`event log line ${index + 1} has an invalid transaction-call record`);
      }
      if (typeof record.amount === "string" && /^-?\d+$/.test(record.amount)) record.amount = BigInt(record.amount);
      transactionCalls.push(record as unknown as AuditTransactionCall);
      return;
    }
    for (const key of ["marketId", "traceId", "amount", "marketTotal", "dailyTotal", "netMarket", "netTotal", "redeemed", "lpClaimed", "timestamp", "priceTimestamp", "proposedAt", "finalizedAt"]) {
      if (typeof record[key] === "string" && /^-?\d+$/.test(record[key] as string)) record[key] = BigInt(record[key] as string);
    }
    events.push(record as unknown as OracleDeskEvent);
  });
  return { events, transactionCalls };
}

async function main(): Promise<void> {
  const args = process.argv.slice(2);
  if (args[0] === "export-events") {
    const start = Number(args[1]);
    const end = Number(args[2]);
    if (!args[1] || !args[2]) throw new Error("export-events requires <startLedger> <endLedger> [output.jsonl]");
    const output = args[3] ?? `events-${start}-${end}.jsonl`;
    const fetched = await fetchRpcEvents(start, end);
    writeFileSync(output, [...fetched.events.map(serializeEvent), ...fetched.transactionCalls.map(serializeEvent)].join("\n") + (fetched.events.length || fetched.transactionCalls.length ? "\n" : ""));
    console.log(`Exported ${fetched.events.length} decoded events and ${fetched.transactionCalls.length} transaction calls to ${output}`);
    if (fetched.retentionGap) { console.error(`INCOMPLETE: ${fetched.retentionGap}`); process.exitCode = 4; }
    return;
  }
  if (args[0] === "verify-report") {
    const path = args[1];
    if (!path) throw new Error("verify-report requires a report JSON path");
    const report = JSON.parse(readFileSync(path, "utf8")) as AuditReport;
    if (!report.signer || !report.signature) { console.error("report is unsigned"); process.exitCode = 4; return; }
    const { signer, signature, ...payload } = report;
    const valid = Keypair.fromPublicKey(signer).verify(Buffer.from(canonicalize(payload), "utf8"), Buffer.from(signature, "base64"));
    if (!valid) { console.error("report signature invalid"); process.exitCode = 2; return; }
    console.log("report signature valid");
    process.exitCode = 0;
    return;
  }
  if (args.length < 2) {
    console.error("Usage: audit.ts (trace <traceId> | market <marketId> | chain <agent> | export-events <start> <end> [file] | verify-report <file>) [--events file:<jsonl>|rpc:<start>:<end>]");
    process.exit(1);
  }

  const command = args[0];
  const target = args[1]!;
  if (command === "chain") return runChainAudit(target);
  const ipfsGateway = process.env.IPFS_GATEWAY ?? "https://ipfs.io/ipfs";

  const eventsIndex = args.indexOf("--events");
  const eventSource = eventsIndex >= 0 ? args[eventsIndex + 1] : undefined;
  let eventSourceGap: string | undefined;
  let decodedEvents: OracleDeskEvent[] | undefined;
  let transactionCalls: AuditTransactionCall[] = [];
  if (eventSource?.startsWith("file:")) { const parsed = parseEventLog(eventSource.slice(5)); decodedEvents = parsed.events; transactionCalls = parsed.transactionCalls; }
  else if (eventSource?.startsWith("rpc:")) {
    const [startText, endText] = eventSource.slice(4).split(":");
    const fetched = await fetchRpcEvents(Number(startText), Number(endText));
    decodedEvents = fetched.events;
    transactionCalls = fetched.transactionCalls;
    eventSourceGap = fetched.retentionGap;
  } else if (eventSource !== undefined) {
    throw new Error("events source must be file:<decoded-jsonl> or rpc:<startLedger>:<endLedger>");
  }
  const repository = await loadTraceRepository();
  const entries: AuditEntry[] = [];

  if (command === "trace") {
    const entry = await auditTrace(target, repository, ipfsGateway);
    entries.push(entry);
  } else if (command === "market") {
    if (!repository.listMarket) throw new Error("registry reader does not support market trace enumeration");
    const traceIds = await repository.listMarket(target);
    for (const traceId of traceIds) entries.push(await auditTrace(traceId, repository, ipfsGateway));
    entries.sort((a, b) => BigInt(a.traceId) < BigInt(b.traceId) ? -1 : BigInt(a.traceId) > BigInt(b.traceId) ? 1 : 0);
  } else {
    console.error(`unknown command: ${command}`);
    process.exit(1);
  }

  const eventReconciliation = decodedEvents ? reconcileDecodedEvents(decodedEvents, entries, transactionCalls) : undefined;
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
    }
  }
  const integrityFailure = entries.some((entry) =>
    /hash mismatch|CID multihash does not match|unsupported or invalid trace schema/i.test(entry.deviationReason ?? ""),
  );
  const reconciliationFailure = Boolean(eventReconciliation?.results.some((result) => result.status !== "ok"));
  const incomplete = !eventReconciliation || Boolean(eventSourceGap) ||
    eventReconciliation.unattributedEventIds.length > 0 ||
    entries.some((entry) => entry.verdict === "unverifiable");
  const exitCode: 0 | 2 | 3 | 4 = integrityFailure ? 2 : reconciliationFailure ? 3 : incomplete ? 4 : 0;
  const reportSeed = JSON.stringify({
    command, target,
    traces: entries.map((entry) => ({ traceId: entry.traceId, hash: entry.traceContent.hash, verdict: entry.verdict })),
    reconciliation: eventReconciliation?.results,
    unattributedEventIds: eventReconciliation?.unattributedEventIds,
    eventSourceGap,
  });
  const report: AuditReport = {
    version: 1,
    reportId: createHash("sha256").update(reportSeed).digest("hex").slice(0, 16),
    generatedAt: Date.now(),
    agent: process.env.AGENT_ADDRESS ?? "unknown",
    market: command === "market" ? target : undefined,
    entries,
    ...(eventReconciliation ? { reconciliation: eventReconciliation } : {}),
    ...(eventSourceGap ? { eventSourceGap } : {}),
    exitCode,
    summary: {
      totalTraces: entries.length,
      matchedCount: entries.filter((entry) => entry.verdict === "match").length,
      deviationCount: entries.filter((entry) => entry.verdict === "deviation").length,
      mismatchCount: entries.filter((entry) => entry.verdict === "mismatch").length,
      unverifiableCount: entries.filter((entry) => entry.verdict === "unverifiable").length,
    },
  };

  const signingSecret = process.env.AUDIT_REPORT_SIGNING_SECRET;
  if (signingSecret) {
    const keypair = Keypair.fromSecret(signingSecret);
    report.signer = keypair.publicKey();
    report.signature = keypair.sign(Buffer.from(canonicalize(report), "utf8")).toString("base64");
  }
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
