/**
 * Deterministic trace-to-action reconciliation primitives for audit tooling.
 * No RPC, filesystem, strategy-runtime, or x402 dependencies.
 */
export type ReconciliationStatus =
  | "ok" | "action_without_trace" | "trace_without_action" | "mismatch" | "order_violation";

export interface AuditDecision {
  traceId: string; agent: string; marketId: string; action: string;
  ledger: number; eventIndex: number; side?: string; amount?: bigint;
  minOutput?: bigint; maxSlippageBps?: number;
}
export interface AuditAction {
  actionId: string; agent: string; marketId: string; action: string;
  ledger: number; eventIndex: number; side?: string; amount?: bigint; output?: bigint;
}
export interface ReconciliationResult {
  status: ReconciliationStatus; agent: string; marketId: string; action: string;
  traceId?: string; actionId?: string; traceLedger?: number; actionLedger?: number; reason?: string;
}
export interface ReconciliationOptions { maxLagLedgers?: number; amountToleranceBps?: number; }

const groupKey = (v: { agent: string; marketId: string }): string => `${v.agent}\u0000${v.marketId}`;
const comparePosition = (a: { ledger: number; eventIndex: number }, b: { ledger: number; eventIndex: number }): number =>
  a.ledger - b.ledger || a.eventIndex - b.eventIndex;

function mismatchReason(d: AuditDecision, a: AuditAction, toleranceBps: number): string | undefined {
  if (d.action.toLowerCase() !== a.action.toLowerCase()) return `action differs: trace=${d.action}, chain=${a.action}`;
  if (d.side !== undefined && a.side !== undefined && d.side !== a.side) return `side differs: trace=${d.side}, action=${a.side}`;
  if (d.amount !== undefined && a.amount !== undefined) {
    const expected = d.amount < 0n ? -d.amount : d.amount;
    const actual = a.amount < 0n ? -a.amount : a.amount;
    const delta = expected > actual ? expected - actual : actual - expected;
    if (expected === 0n ? actual !== 0n : delta * 10_000n > expected * BigInt(toleranceBps))
      return `amount outside tolerance: trace=${expected}, action=${actual}`;
  }
  if (d.minOutput !== undefined && a.output !== undefined && a.output < d.minOutput)
    return `output below minimum: expected>=${d.minOutput}, actual=${a.output}`;
  return undefined;
}

/**
 * FIFO reconciliation per agent/market. The earliest unmatched chain action is
 * paired with the earliest trace, so an action preceding its trace cannot be
 * hidden by a later action. A wrong action kind is reported as mismatch.
 */
export function reconcileAuditEvents(
  decisions: readonly AuditDecision[], actions: readonly AuditAction[], options: ReconciliationOptions = {},
): ReconciliationResult[] {
  const maxLag = options.maxLagLedgers ?? 100;
  const tolerance = options.amountToleranceBps ?? 0;
  if (!Number.isSafeInteger(maxLag) || maxLag < 0) throw new RangeError("maxLagLedgers must be a non-negative safe integer");
  if (!Number.isSafeInteger(tolerance) || tolerance < 0 || tolerance > 10_000)
    throw new RangeError("amountToleranceBps must be between 0 and 10000");

  const ds = new Map<string, AuditDecision[]>(), as = new Map<string, AuditAction[]>();
  for (const d of decisions) {
    if (d.action.toLowerCase() === "skip") continue;
    const k = groupKey(d); ds.set(k, [...(ds.get(k) ?? []), d]);
  }
  for (const a of actions) {
    const k = groupKey(a); as.set(k, [...(as.get(k) ?? []), a]);
  }

  const results: ReconciliationResult[] = [];
  for (const k of [...new Set([...ds.keys(), ...as.keys()])].sort()) {
    const traces = [...(ds.get(k) ?? [])].sort(comparePosition);
    const chain = [...(as.get(k) ?? [])].sort(comparePosition);
    const count = Math.min(traces.length, chain.length);
    for (let i = 0; i < count; i++) {
      const d = traces[i]!, a = chain[i]!;
      const base = { agent: d.agent, marketId: d.marketId, action: d.action, traceId: d.traceId,
        actionId: a.actionId, traceLedger: d.ledger, actionLedger: a.ledger };
      if (comparePosition(a, d) < 0) {
        results.push({ ...base, status: "order_violation", reason: "on-chain action precedes its published trace" });
      } else if (a.ledger - d.ledger > maxLag) {
        results.push({ ...base, status: "trace_without_action", reason: `action exceeded maximum lag of ${maxLag} ledgers` });
      } else {
        const reason = mismatchReason(d, a, tolerance);
        results.push({ ...base, status: reason ? "mismatch" : "ok", ...(reason ? { reason } : {}) });
      }
    }
    for (const d of traces.slice(count)) results.push({
      status: "trace_without_action", agent: d.agent, marketId: d.marketId, action: d.action,
      traceId: d.traceId, traceLedger: d.ledger, reason: "no corresponding on-chain action was found",
    });
    for (const a of chain.slice(count)) results.push({
      status: "action_without_trace", agent: a.agent, marketId: a.marketId, action: a.action,
      actionId: a.actionId, actionLedger: a.ledger, reason: "no preceding matching trace was found",
    });
  }
  const rank: Record<ReconciliationStatus, number> = {
    ok: 0, mismatch: 1, order_violation: 2, trace_without_action: 3, action_without_trace: 4,
  };
  return results.sort((a, b) => a.agent.localeCompare(b.agent) || a.marketId.localeCompare(b.marketId) ||
    (a.traceLedger ?? a.actionLedger ?? 0) - (b.traceLedger ?? b.actionLedger ?? 0) ||
    rank[a.status] - rank[b.status] || (a.traceId ?? a.actionId ?? "").localeCompare(b.traceId ?? b.actionId ?? ""));
}
