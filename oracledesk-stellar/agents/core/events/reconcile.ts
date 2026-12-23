import type { OracleDeskEvent } from "./decode.js";

export type ReconciliationStatus =
  | "ok"
  | "action_without_trace"
  | "trace_without_action"
  | "mismatch"
  | "order_violation";

export interface ReconciliationItem {
  status: ReconciliationStatus;
  agent: string;
  marketId: string;
  action: string;
  traceId?: string;
  txHash?: string;
  ledger: number;
  evidence: string[];
}

interface Decision {
  traceId: string;
  agent: string;
  marketId: bigint;
  action: string;
  ledger: number;
  eventId: string;
  inputs: Record<string, unknown>;
}

interface ObservedBuy {
  agent: string;
  marketId: bigint;
  action: "buy";
  ledger: number;
  eventId: string;
  txHash: string;
  outcome?: string;
  collateral: bigint;
  shares?: bigint;
}

/** Build buy actions from the treasury authorization and nested market-core Trade in one tx. */
function observedBuys(events: readonly OracleDeskEvent[]): ObservedBuy[] {
  const trades = new Map<string, Extract<OracleDeskEvent, { kind: "Trade" }>>();
  for (const event of events) {
    if (event.kind === "Trade") trades.set(event.txHash, event);
  }
  const actions: ObservedBuy[] = [];
  for (const event of events) {
    if (event.kind !== "TradeAuthorized") continue;
    const trade = trades.get(event.txHash);
    if (trade && trade.marketId !== event.marketId) continue;
    actions.push({
      agent: event.agent,
      marketId: event.marketId,
      action: "buy",
      ledger: event.ledger,
      eventId: event.id,
      txHash: event.txHash,
      outcome: trade?.outcome.toLowerCase(),
      collateral: event.amount,
      shares: trade?.shares,
    });
  }
  return actions;
}

function precedes(ledgerA: number, idA: string, ledgerB: number, idB: string): boolean {
  return ledgerA < ledgerB || (ledgerA === ledgerB && idA.localeCompare(idB) < 0);
}

/**
 * Reconcile published buy decisions against treasury-authorized buys.
 * A same-ledger trace/action pair is ordered by RPC event id, not ledger alone.
 * Sell/redeem attribution needs transaction-envelope decoding and is not
 * guessed from treasury events that do not carry an agent address.
 */
export function reconcileTraceEvents(
  events: readonly OracleDeskEvent[],
  traceInputs: ReadonlyMap<string, Record<string, unknown>> = new Map(),
): ReconciliationItem[] {
  const decisions: Decision[] = events
    .filter((event): event is Extract<OracleDeskEvent, { kind: "TracePublished" }> => event.kind === "TracePublished")
    .filter((event) => event.action === "buy")
    .map((event) => ({
      traceId: event.traceId.toString(),
      agent: event.agent,
      marketId: event.marketId,
      action: event.action,
      ledger: event.ledger,
      eventId: event.id,
      inputs: traceInputs.get(event.traceId.toString()) ?? {},
    }))
    .sort((a, b) => a.ledger - b.ledger || a.eventId.localeCompare(b.eventId));

  const actions = observedBuys(events).sort((a, b) => a.ledger - b.ledger || a.eventId.localeCompare(b.eventId));
  const used = new Set<string>();
  const report: ReconciliationItem[] = [];

  for (const action of actions) {
    const sameMarketAgent = decisions.filter(
      (decision) => decision.agent === action.agent && decision.marketId === action.marketId,
    );
    const preceding = sameMarketAgent.find(
      (decision) => decision.action === action.action && !used.has(decision.traceId) &&
        precedes(decision.ledger, decision.eventId, action.ledger, action.eventId),
    );
    if (!preceding) {
      const later = sameMarketAgent.find(
        (decision) => decision.action === action.action && !used.has(decision.traceId),
      );
      if (later) {
        used.add(later.traceId);
        report.push({
          status: "order_violation",
          agent: action.agent,
          marketId: action.marketId.toString(),
          action: action.action,
          traceId: later.traceId,
          txHash: action.txHash,
          ledger: action.ledger,
          evidence: [`trace event ${later.eventId} follows action event ${action.eventId}`],
        });
      } else {
        report.push({
          status: "action_without_trace",
          agent: action.agent,
          marketId: action.marketId.toString(),
          action: action.action,
          txHash: action.txHash,
          ledger: action.ledger,
          evidence: [`TradeAuthorized amount=${action.collateral}`],
        });
      }
      continue;
    }

    used.add(preceding.traceId);
    const order = preceding.inputs.order && typeof preceding.inputs.order === "object"
      ? preceding.inputs.order as Record<string, unknown>
      : {};
    const mismatches: string[] = [];
    if (typeof order.outcome === "string" && action.outcome && order.outcome.toLowerCase() !== action.outcome) {
      mismatches.push(`side: trace=${order.outcome}, chain=${action.outcome}`);
    }
    if (typeof order.collateralIn === "string") {
      if (!/^-?\\d+$/.test(order.collateralIn)) mismatches.push("collateral: trace value is not an integer");
      else if (BigInt(order.collateralIn) !== action.collateral) mismatches.push(`collateral: trace=${order.collateralIn}, chain=${action.collateral}`);
    }
    if (typeof order.minSharesOut === "string" && action.shares !== undefined) {
      if (!/^\\d+$/.test(order.minSharesOut)) mismatches.push("minimum shares: trace value is not an unsigned integer");
      else if (action.shares < BigInt(order.minSharesOut)) mismatches.push(`shares: chain=${action.shares}, minimum=${order.minSharesOut}`);
    }
    report.push({
      status: mismatches.length ? "mismatch" : "ok",
      agent: action.agent,
      marketId: action.marketId.toString(),
      action: action.action,
      traceId: preceding.traceId,
      txHash: action.txHash,
      ledger: action.ledger,
      evidence: mismatches.length ? mismatches : [`trace ${preceding.traceId} precedes treasury action in ledger/event order`],
    });
  }

  for (const decision of decisions) {
    if (used.has(decision.traceId)) continue;
    report.push({
      status: "trace_without_action",
      agent: decision.agent,
      marketId: decision.marketId.toString(),
      action: decision.action,
      traceId: decision.traceId,
      ledger: decision.ledger,
      evidence: ["no matching treasury-authorized buy found in supplied event range"],
    });
  }

  return report.sort((a, b) => {
    const agentOrder = a.agent.localeCompare(b.agent);
    if (agentOrder !== 0) return agentOrder;
    const marketA = BigInt(a.marketId);
    const marketB = BigInt(b.marketId);
    if (marketA !== marketB) return marketA < marketB ? -1 : 1;
    return a.ledger - b.ledger || (a.traceId ?? "").localeCompare(b.traceId ?? "");
  });
}
