/**
 * Deterministic trace-to-action reconciliation primitives for audit tooling.
 *
 * This module deliberately has no RPC, filesystem, strategy-runtime, or x402
 * dependencies. Callers provide already-decoded registry decisions and chain
 * actions, keeping the matching rules testable and reusable.
 */

export type ReconciliationStatus =
  | "ok"
  | "action_without_trace"
  | "trace_without_action"
  | "mismatch"
  | "order_violation";

export interface AuditDecision {
  traceId: string;
  agent: string;
  marketId: string;
  action: string;
  ledger: number;
  eventIndex: number;
  /** Optional expected side and input bounds recorded in the trace. */
  side?: string;
  amount?: bigint;
  minOutput?: bigint;
  maxSlippageBps?: number;
}

export interface AuditAction {
  actionId: string;
  agent: string;
  marketId: string;
  action: string;
  ledger: number;
  eventIndex: number;
  side?: string;
  amount?: bigint;
  output?: bigint;
}

export interface ReconciliationResult {
  status: ReconciliationStatus;
  agent: string;
  marketId: string;
  action: string;
  traceId?: string;
  actionId?: string;
  traceLedger?: number;
  actionLedger?: number;
  reason?: string;
}

export interface ReconciliationOptions {
  maxLagLedgers?: number;
  /** Relative tolerance in basis points for amount comparisons. */
  amountToleranceBps?: number;
}

const keyOf = (value: { agent: string; marketId: string; action: string }): string =>
  [value.agent, value.marketId, value.action.toLowerCase()].join("\u0000");

const comparePosition = (
  a: { ledger: number; eventIndex: number },
  b: { ledger: number; eventIndex: number },
): number => a.ledger - b.ledger || a.eventIndex - b.eventIndex;

function mismatchReason(decision: AuditDecision, action: AuditAction, toleranceBps: number): string | undefined {
  if (decision.side !== undefined && action.side !== undefined && decision.side !== action.side) {
    return `side differs: trace=${decision.side}, action=${action.side}`;
  }
  if (decision.amount !== undefined && action.amount !== undefined) {
    const expected = decision.amount < 0n ? -decision.amount : decision.amount;
    const actual = action.amount < 0n ? -action.amount : action.amount;
    const delta = expected > actual ? expected - actual : actual - expected;
    if (expected === 0n ? actual !== 0n : delta * 10_000n > expected * BigInt(toleranceBps)) {
      return `amount outside tolerance: trace=${expected}, action=${actual}`;
    }
  }
  if (decision.minOutput !== undefined && action.output !== undefined && action.output < decision.minOutput) {
    return `output below minimum: expected>=${decision.minOutput}, actual=${action.output}`;
  }
  return undefined;
}

/**
 * Reconcile already-attributed decisions and actions.
 *
 * Matching is FIFO within (agent, market, action), but an action can only
 * satisfy a decision if its event position is strictly after the trace.
 * "skip" decisions are intentionally excluded from action matching.
 */
export function reconcileAuditEvents(
  decisions: readonly AuditDecision[],
  actions: readonly AuditAction[],
  options: ReconciliationOptions = {},
): ReconciliationResult[] {
  const maxLag = options.maxLagLedgers ?? 100;
  const tolerance = options.amountToleranceBps ?? 0;
  if (!Number.isSafeInteger(maxLag) || maxLag < 0) throw new RangeError("maxLagLedgers must be a non-negative safe integer");
  if (!Number.isSafeInteger(tolerance) || tolerance < 0 || tolerance > 10_000) {
    throw new RangeError("amountToleranceBps must be between 0 and 10000");
  }

  const groupedDecisions = new Map<string, AuditDecision[]>();
  const groupedActions = new Map<string, AuditAction[]>();
  for (const decision of decisions) {
    if (decision.action.toLowerCase() === "skip") continue;
    const key = keyOf(decision);
    groupedDecisions.set(key, [...(groupedDecisions.get(key) ?? []), decision]);
  }
  for (const action of actions) {
    const key = keyOf(action);
    groupedActions.set(key, [...(groupedActions.get(key) ?? []), action]);
  }

  const keys = [...new Set([...groupedDecisions.keys(), ...groupedActions.keys()])].sort();
  const results: ReconciliationResult[] = [];
  for (const key of keys) {
    const ds = [...(groupedDecisions.get(key) ?? [])].sort(comparePosition);
    const as = [...(groupedActions.get(key) ?? [])].sort(comparePosition);
    const used = new Set<string>();

    for (const decision of ds) {
      const candidate = as.find((action) => !used.has(action.actionId) && comparePosition(action, decision) > 0);
      if (!candidate) {
        const earlier = as.find((action) => !used.has(action.actionId));
        results.push(earlier
          ? {
              status: "order_violation", agent: decision.agent, marketId: decision.marketId,
              action: decision.action, traceId: decision.traceId, actionId: earlier.actionId,
              traceLedger: decision.ledger, actionLedger: earlier.ledger,
              reason: "action was observed before its trace",
            }
          : {
              status: "trace_without_action", agent: decision.agent, marketId: decision.marketId,
              action: decision.action, traceId: decision.traceId, traceLedger: decision.ledger,
              reason: "no corresponding on-chain action was found",
            });
        if (earlier) used.add(earlier.actionId);
        continue;
      }
      used.add(candidate.actionId);
      if (candidate.ledger - decision.ledger > maxLag) {
        results.push({
          status: "trace_without_action", agent: decision.agent, marketId: decision.marketId,
          action: decision.action, traceId: decision.traceId, actionId: candidate.actionId,
          traceLedger: decision.ledger, actionLedger: candidate.ledger,
          reason: `action exceeded maximum lag of ${maxLag} ledgers`,
        });
        continue;
      }
      const reason = mismatchReason(decision, candidate, tolerance);
      results.push({
        status: reason ? "mismatch" : "ok",
        agent: decision.agent, marketId: decision.marketId, action: decision.action,
        traceId: decision.traceId, actionId: candidate.actionId,
        traceLedger: decision.ledger, actionLedger: candidate.ledger, ...(reason ? { reason } : {}),
      });
    }

    for (const action of as) {
      if (!used.has(action.actionId)) {
        results.push({
          status: "action_without_trace", agent: action.agent, marketId: action.marketId,
          action: action.action, actionId: action.actionId, actionLedger: action.ledger,
          reason: "no preceding matching trace was found",
        });
      }
    }
  }

  const statusOrder: Record<ReconciliationStatus, number> = {
    ok: 0, mismatch: 1, order_violation: 2, trace_without_action: 3, action_without_trace: 4,
  };
  return results.sort((a, b) =>
    a.agent.localeCompare(b.agent) ||
    a.marketId.localeCompare(b.marketId) ||
    (a.traceLedger ?? a.actionLedger ?? 0) - (b.traceLedger ?? b.actionLedger ?? 0) ||
    statusOrder[a.status] - statusOrder[b.status] ||
    (a.traceId ?? a.actionId ?? "").localeCompare(b.traceId ?? b.actionId ?? ""),
  );
}
