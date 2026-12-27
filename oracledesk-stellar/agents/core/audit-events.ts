import type { OracleDeskEvent } from "./events/decode.js";
import type { AuditEntry } from "../bin/audit.js";
import { reconcileAuditEvents, type AuditDecision, type AuditAction, type ReconciliationResult } from "./audit-reconciliation.js";

export interface AuditTransactionCall {
  kind: "TransactionCall";
  txHash: string;
  callIndex: number;
  functionName: string;
  agent: string;
  marketIds: string[];
  action: "buy" | "sell" | "redeem" | "claim_remainder";
  side?: string;
  amount?: bigint;
}

export interface AuditEventEvidence {
  txHash: string;
  callIndex: number;
  side?: string;
  amount?: string;
  output?: string;
  ledger: number;
  eventIndex: number;
}
export interface AuditEventReconciliation {
  results: Array<ReconciliationResult & { evidence?: AuditEventEvidence }>;
  unattributedEventIds: string[];
}
const eventIndex = (id: string): number => {
  const tail = id.split("-").at(-1);
  const parsed = Number(tail);
  return Number.isSafeInteger(parsed) && parsed >= 0 ? parsed : 0;
};
const bigintValue = (value: unknown): bigint | undefined => {
  try {
    if (typeof value === "bigint") return value;
    if (typeof value === "string" && /^-?\d+$/.test(value)) return BigInt(value);
    if (typeof value === "number" && Number.isSafeInteger(value)) return BigInt(value);
  } catch { /* invalid fixture */ }
  return undefined;
};
const lowerSide = (value: string | undefined): string | undefined =>
  value === undefined ? undefined : value.toLowerCase();

/**
 * Reconcile decoded JSONL events with the verified registry trace entries.
 * Buy attribution comes from TradeAuthorized (which carries the agent) joined
 * to the market-core Trade in the same transaction. A Trade without that
 * treasury envelope attribution is surfaced as a gap, never guessed.
 */
export function reconcileDecodedEvents(
  events: readonly OracleDeskEvent[],
  traces: readonly AuditEntry[],
  transactionCalls: readonly AuditTransactionCall[] = [],
): AuditEventReconciliation {
  const entriesByTrace = new Map(traces.map((entry) => [entry.traceId, entry]));
  const decisions: AuditDecision[] = [];
  const actions: AuditAction[] = [];
  const unattributedEventIds: string[] = [];
  const trades = events.filter((event) => event.kind === "Trade");
  const authorized = events.filter((event) => event.kind === "TradeAuthorized");
  const usedTradeIds = new Set<string>();
  const usedPositionClosedIds = new Set<string>();

  for (const event of events) {
    if (event.kind !== "TracePublished") continue;
    const entry = entriesByTrace.get(event.traceId.toString());
    if (!entry) continue;
    const inputs = entry.traceContent.inputs;
    const order = inputs.order && typeof inputs.order === "object" ? inputs.order as Record<string, unknown> : {};
    const amount = bigintValue(order.collateralIn ?? order.sharesIn);
    const minOutput = bigintValue(order.minSharesOut ?? order.minCollateralOut);
    decisions.push({
      traceId: event.traceId.toString(), agent: event.agent, marketId: event.marketId.toString(),
      action: event.action.toLowerCase(), ledger: event.ledger, eventIndex: eventIndex(event.id),
      ...(lowerSide(typeof order.outcome === "string" ? order.outcome : undefined) ? { side: lowerSide(order.outcome as string) } : {}),
      ...(amount === undefined ? {} : { amount }),
      ...(minOutput === undefined ? {} : { minOutput }),
    });
  }


  for (const call of transactionCalls) {
    for (const marketId of call.marketIds) {
      const market = BigInt(marketId);
      const matchingTrade = call.action === "buy" || call.action === "sell"
        ? trades.find((event) => event.kind === "Trade" && event.txHash === call.txHash && event.marketId === market && !usedTradeIds.has(event.id))
        : undefined;
      const matchingClose = call.action === "redeem" || call.action === "claim_remainder"
        ? events.find((event) => event.kind === "PositionClosed" && event.txHash === call.txHash && event.marketId === market && !usedPositionClosedIds.has(event.id))
        : undefined;
      const matched = matchingTrade ?? matchingClose;
      if (!matched) continue;
      if (matchingTrade) usedTradeIds.add(matchingTrade.id);
      if (matchingClose) usedPositionClosedIds.add(matchingClose.id);
      actions.push({
        actionId: `${call.txHash}:${call.callIndex}:${marketId}`,
        agent: call.agent,
        marketId,
        action: call.action,
        ledger: matched.ledger,
        eventIndex: eventIndex(matched.id),
        ...(call.side ? { side: call.side } : matchingTrade?.kind === "Trade" ? { side: matchingTrade.outcome.toLowerCase() } : {}),
        ...(matchingTrade?.kind === "Trade" && !matchingTrade.isBuy
          ? { amount: matchingTrade.shares }
          : call.amount !== undefined
            ? { amount: call.amount }
            : matchingTrade?.kind === "Trade"
              ? { amount: matchingTrade.collateral }
              : matchingClose?.kind === "PositionClosed" ? { amount: matchingClose.amount } : {}),
        ...(matchingTrade?.kind === "Trade" ? { output: matchingTrade.isBuy ? matchingTrade.shares : matchingTrade.collateral } : {}),
      });
    }
  }

  for (const auth of authorized) {
    if (auth.kind !== "TradeAuthorized") continue;
    const envelopeAttributed = transactionCalls.some((call) => call.txHash === auth.txHash && call.marketIds.includes(auth.marketId.toString()) && (call.action === "buy" || call.action === "sell"));
    if (envelopeAttributed) {
      if (!trades.some((candidate) => candidate.kind === "Trade" && candidate.txHash === auth.txHash && candidate.marketId === auth.marketId)) {
        unattributedEventIds.push(auth.id);
      }
      continue;
    }
    const trade = trades.find((candidate) =>
      candidate.kind === "Trade" && !usedTradeIds.has(candidate.id) && candidate.txHash === auth.txHash && candidate.marketId === auth.marketId,
    );
    if (!trade || trade.kind !== "Trade") {
      // Authorization is not proof that a trade executed.
      unattributedEventIds.push(auth.id);
      continue;
    }
    usedTradeIds.add(trade.id);
    actions.push({
      actionId: auth.txHash, agent: auth.agent, marketId: auth.marketId.toString(),
      action: trade.isBuy ? "buy" : "sell", ledger: trade.ledger, eventIndex: eventIndex(trade.id),
      side: trade.outcome.toLowerCase(), amount: trade.isBuy ? trade.collateral : trade.shares,
      output: trade.isBuy ? trade.shares : trade.collateral,
    });
  }

  for (const trade of trades) {
    if (trade.kind === "Trade" && !usedTradeIds.has(trade.id)) unattributedEventIds.push(trade.id);
  }
  for (const event of events) {
    if (event.kind === "PositionClosed" && !usedPositionClosedIds.has(event.id)) unattributedEventIds.push(event.id);
  }
  const results = reconcileAuditEvents(decisions, actions).map((result) => {
    if (!result.actionId) return result;
    const action = actions.find((candidate) => candidate.actionId === result.actionId);
    if (!action) return result;
    const [txHash, callIndexRaw] = action.actionId.split(":");
    const callIndex = Number(callIndexRaw);
    if (!txHash || !Number.isSafeInteger(callIndex)) return result;
    return {
      ...result,
      evidence: {
        txHash, callIndex,
        ...(action.side ? { side: action.side } : {}),
        ...(action.amount === undefined ? {} : { amount: action.amount.toString() }),
        ...(action.output === undefined ? {} : { output: action.output.toString() }),
        ledger: action.ledger, eventIndex: action.eventIndex,
      },
    };
  });
  return { results, unattributedEventIds: unattributedEventIds.sort() };
}
