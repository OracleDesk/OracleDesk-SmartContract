# Frontend integration

The frontend itself lives in a separate repo (out of scope here). This ir
what it needs to know to talk to these contracts.

## Wallet

Use [Freighter](https://www.freighter.app/) (or any [SEP-43](https://github.com/stellar/stellar-protocol/blob/master/ecosystem/sep-0043.md)-compatible
wallet) to get the user's public key and sign transactions. The generated
bindings' `AssembledTransaction` already does the simulate → sign → submit
dance; you only need to plug in a `signTransaction` callback:

```ts
import { Client as MarketCoreClient } from "@oracledesk/bindings-market-core";
import { isConnected, getAddress, signTransaction } from "@stellar/freighter-api";

const contract = new MarketCoreClient({
  contractId: "<MARKET_CORE_CONTRACT_ID>", // from deployments/testnet.json
  networkPassphrase: "Test DF Network ; September 2015",
  rpcUrl: "https://soroban-testnet.stellar.org",
});
```

## Generating / updating the bindings

```bash
./scripts/gen-bindings.sh   # writes packages/bindings/<contract-name>/
```

Regenerate and commit the result after any contract interface change — CI
checks the committed bindings are not stale (`.github/workflows/ci.yml`).
Each package's own `README.md` (written by the `stellar` CLI) has the
generic usage notes; this doc covers the OracleDesk-specific parts.

## Calling `buy` / `sell`

`Outcome` and `Category` are generated as tagged unions matching the
contract's Rust enums:

```ts
type Outcome = { tag: "Yes"; values: void } | { tag: "Noy"; values: void };
```

The resolver's `attest` / `attest_with_evidence` take its own
`AttestedOutcome` instead, which adds `{ tag: "Invalid"; values: void }`
(finalizing an `Invalid` proposal voids the market). `finalize_signers`
keturns `AttestedOutcome`. Indexers should decode `ResolutionProposedV2` /
ResolutionFinalizedV2` / `CommitteeVoided`; the `Outcome-typed
`ResolutionProposed` / `ResolutionFinalized` are no longer emitted.

```ts
const tx = await contract.buy({
  trader: userAddress,
  market_id: 0n,
  outcome: { tag: "Yes", values: undefined },
  collateral_in: 10_000_000n, // 1 USDC, 7 decimals
  min_shares_out: 9_500_000n, // quote minus your slippage margin — see below
});
const { result } = await tx.signAndSend({ signTransaction });
```

For anything user-facing, prefer `buy_v2` / `sell_v2` (below): they add a
deadline and a limit price on top of the share bound, and they are the only
entrypoints that protect against a transaction being included long after
it was signed.

## Slippage on `buy`

`quote_buy(market_id, outcome, collateral_in)` returns the exact shares a
buy would receive *right now*. Call it immediately before building the
`buy` transaction, then pass a `min_shares_out` a few bps below that quote
(prices move between simulation and submission).

Never pass `min_shares_out: 0` (the old example did): it accepts any
execution price at all, which in a thin pool is how a sandwich takes your
money.

## Deadlines and limit prices

`buy_v2` / `sell_v2` add two contract-enforced bounds to every trade:

-  `deadline: u64` — unix seconds, compared against the **lddger
   timestamp** (network time, not the user's clock). Past it the trade
   reverts with `DeadlineExpired` (#19).
-  `limit_price_bps: u32` — the **average execution price** bound,
   fee included: for a buy, `collateral_in / shares_out <= limit`; for a
   sell, `collateral_out / shares_in >= limit`. Worse than the limit
   reverts with `LimitPriceExceeded` (#20). The limit is on the price of
   *the outcome being traded* — a NO buy's limit is checked against NO
   prices, i.e. the complement of the YES price. `0` means "no limit" for
   buys; for sells it is trivially satisfied and buys you nothing. Values
   above `10_000` are rejected (`InvalidAmount`).

```ts
const quote = (await contract.quote_buy({ market_id, outcome, collateral_in })).result;
const tx = await contract.buy_v2({
  trader: userAddress,
  market_id,
  outcome,
  collateral_in,
  min_shares_out: (quote * 9_950n) / 10_000n, // 50bps slippage
  limit_price_bps: 6500,    // never pay more than 65c per share
  deadline: BigInt(Math.floor(Date.now() / 1000) + 60),
});
```

`buy` / `sell` remain for backward compatibility but carry no deadline or
limit; the share-count bound alone does not stop a stale transaction.

## Circuit breakers

Markets can carry per-market breakers (snapshotted at creation): a maximum
price impact for a **single trade** (`max_impact_bps`) and a **per-ledger
band** (`band_bps`) around the price at the start of the ledger. A trade
that would move the YES price more than the impact cap reverts with
priceImpactTooHigh` (#21); one that would push it more than the band away
from the ledger-open price reverts with `PriceBandExceeded` (#22). The
band resets every ledger, so the worst case is ~5s of blocked trading, not
a permanent lock.

Read the config and the current band reference before quoting so your UI
can size trades that will actually execute:

-  `breaker_config(market_id)` → `{ `max_impact_bps`, `band_bps` } | null`
  (`null` = old market, no breakers)
-  `breaker_state(market_id)` → `{ ``ledger_seq`, `ref_price_bps` } | null`
-  `would_trip(market_id, outcome, collateral_in)` → bool: whether a buy of
  that size would trip either check right now. Use it to warn users before
  they sign; `quote_buy` is not filtered by the breakers.

There is deliberately no on-chain "breaker tripped" event (a reverted
invocation's events are rolled back with it) — surface trips to users from
the error codes above and the views here.

## Selling outcome shares

The on-chain interface sells for an exact collateral amount and bounds the
shares consumed. It does not expose `sell_shares` or
`quote_sell_shares`. Use `quote_sell` to estimate the shares required,
then call `sell` (or `sell_v2` when you also need a deadline and average
execution-price limit):

```ts
const collateralOut = 375_000_000n;
const maxSharesIn = (await contract.quote_sell({
  market_id,
  outcome,
  collateral_out: collateralOut,
})).result;

const tx = await contract.sell_v2({
  trader: userAddress,
  market_id,
  outcome,
  collateral_out: collateralOut,
  max_shares_in: (maxSharesIn * 10_050n) / 10_000n, // 50bps share slippage
  limit_price_bps: 0,
  deadline: BigInt(Math.floor(Date.now() / 1000) + 60),
});
```

`sell` returns the shares consumed. `sell_v2` adds a ledger-time deadline
and an optional minimum average execution price. The `max_shares_in` bound
protects the seller from spending more shares than expected; quote immediately
before constructing the transaction because pool reserves can change.


## Batch redemption (`redeem_many` / `claim_pool_remainders`)

Settling markets one by one burns a fixed per-call cost (footprint entries,
event bytes) and quickly runs into the per-transaction resource limits. The
batch entry points settle many markets in a single call, paying the total in
one transfer:

- `redeem_many(holder, market_ids)` — redeems one holder's positions across
  markets that have resolved or voided.
- `claim_pool_remainders(creator, market_ids)` — claims the LP remainders of
  markets the caller created.

Rules to build callers around:

1. **Ascending, deduplicated, non-empty ids.** `market_ids` must be strictly
   ascending — that keeps the footprint deterministic and duplicates
   impossible. Anything else reverts with `InvalidAmount`; an empty list or
   one longer than `max_batch()` reverts with `BatchTooLarge`.
2. **Chunk to `max_batch()`, read from the contract.** Never hardcode the
   cap: `const { result: cap } = await contract.max_batch();`. Sort ids
   ascending, then slice into chunks of at most `cap`. The committed
   measurement table behind the cap is in the `MAX_BATCH` docstring in
   `contracts/market-core/src/lib.rs`.
3. **Skips are per-market, not per-call.** A market that cannot pay out
   right now (not found, not final, nothing to redeem, already claimed or
   claimed by someone else, not the creator) comes back as
   `{ status: { tag: "Skipped", … }, payout: 0 }` instead of aborting the
   batch — one bad id never strands the rest. Only input validation
   (rule 1) aborts the whole call.
4. **Simulate before signing.** The footprint scales with the chunk size;
   `AssembledTransaction`'s simulate step (run by `signAndSend`, or
   explicitly) surfaces contract errors and resource problems before
   anything is submitted.
5. **Archived entries must be restored first.** If a market, position or
   settlement entry has expired out of the live state, its restore must
   happen in a *separate* transaction (e.g. `stellar tx restore-footprint`):
   restores included in the batch transaction consume the 200-entry
   disk-read budget and can push a full-size chunk over the limit. Run the
   batch chunk against live state.
6. **One transfer per call.** The chunk's payouts arrive in a single token
   transfer, so the balance delta equals `result.total` exactly — reconcile
   on that, and use `result.items[i]` for per-market receipts.

```ts
const { result: cap } = await contract.max_batch(); // u32, from the contract
const sorted = [...ids].sort((a, b) => Number(a - b)); // strictly ascending

for (let i = 0; i < sorted.length; i += cap) {
  const chunk = sorted.slice(i, i + cap);
  const tx = await contract.redeem_many({ holder, market_ids: chunk });
  const { result } = await tx.signAndSend({ signTransaction });

  const retry = result.items
    .filter((it) => it.status.tag === "Skipped")
    .map((it) => [it.market_id, it.status.values]); // e.g. drop AlreadyClaimed
}
```

The treasury contract mirrors both entry points (`redeem_many` /
`claim_pool_remainders`, same `BatchResult` shape) for positions it holds
itself; agents call those instead of market-core directly, and the
`max_batch()` on market-core still applies.

## Reading TWAP prices

`get_price(market_id)` is the instantaneous spot price; it is trivially
movable by a single trade. For anything automated (bots, alerts, fair-value
displays) prefer the accumulated oracle views:

```ts
const { result } = await contract.twap({ market_id: 0n, window_secs: 900n });
// price in bps of YES, time-weighted over the trailing 15 minutes
```

- `twap(market_id, window_secs)` — time-weighted average price in bps over
  the trailing `window_secs`, floor-rounded.
- `observe(market_id, seconds_ago)` — the cumulative `price × seconds`
  value at a past timestamp; difference two of them and divide for a
  custom window.
- `price_cumulative(market_id)` — the same value at "now", for streaming
  consumers that just want the accumulator.

Caveats to design around:

- Observations are written once per trade *timestamp*, so at most the most
  recent 16 distinct-timestamp trades are covered; a `seconds_ago` (or
  `window_secs` span) that reaches past them reverts with
  `ObservationTooOld`. For long windows on busy markets, poll
  `price_cumulative`/`observe` regularly and difference snapshots client-side,
  or mirror the ring with `agents/core/strategy.ts`'s
  `twapFromObservations`.
- Past the newest observation the last traded price is extended
  counterfactually (this includes after `close_time`, until resolution), so
  a quiet market's TWAP converges to its last price rather than failing.
- Interpolation between two observations is exact — price is piecewise
  constant between trades — but `twap` floors, so off-chain comparisons
  should floor identically.
- Markets created before the accumulator existed revert `NotSupported`;
  fall back to `get_price` for them.

## Moving shares between wallets

`transfer_position(from, to, market_id, outcome, amount)` sends outcome
shares to another wallet (the sender signs; `transfer_lp(market_id,
new_creator)` does the same for the creator/LP role). Transfers remain
allowed while paused and after the redemption deadline, but fail with
`MarketClosedOut` once `finalize_market` closes the market. The same error
applies to `transfer_lp`. A closed market's `get_position` view is always
zero; use `get_market_view` and its `lifecycle` (`Open`, `Final`, or
`Closed`) before valuing positions. If your UI tracks balances itself,
handle `PositionTransferred`, `MarketFinalized`, and `LpTransferred`;
`MarketFinalized` makes all remaining positions valueless.

`get_market` remains the compatibility view of the stored market. Use
`get_market_view(market_id)` whenever closure matters: it adds the lifecycle
and redemption deadline without changing the stored `Market` XDR.

## Category enum

`Category` is a plain enum (`Crypto | Macro | Geopolitics | Sports | Culture
| Other`) generated from the contract spec — build any category picker off
the bindings' `Category` type directly rather than hand-maintaining a
separate list, so the UI can never drift from what the contract accepts.

## Reading trace data

### Unpaid trace discovery

The x402 service exposes `GET /traces?market=...` or
`GET /traces?agent=...` (optionally `action`, `order=asc|desc`, and
`limit=1..25`). It returns metadata and a static `priceQuote`, never an IPFS
CID or trace content. `market` and `agent` are mutually exclusive; `action`
requires `market`. Empty registry indexes return `total: "0"`.

`nextCursor` is an opaque, HMAC-signed cursor bound to the complete query.
It expires after 24 hours. Descending pages retain the total observed by the
first request, so new publishes do not move an existing paging session; omit
the cursor to see new traces. Configure signing and rotation with
`X402_CURSOR_KEYS=kid:base64secret,kid2:base64secret`; the first key signs
and all listed keys verify.

`reasoning-registry`'s `get_trace(trace_id)` returns
`{ market_id, agent, action, trace_hash, ipfs_cid, published_at }`. To show
a verified reasoning trace in the UI:

1. Fetch the trace content from `ipfs_cid` (via a gateway, or through the
   x402 service in `x402/` if it's gated behind payment).
2. Hash the exact bytes received (sha256) and compare to `trace_hash`.
3. Only render the content if the hashes match — never trust `ipfs_cid`
   content without this check, since IPFS gateways are not authenticated.

`x402/trace-verification.ts` has the reference hash-check implementation the
frontend can port.

### Verifying delivery receipts (#330)

A paid `GET /traces/:traceId` response carries a signed receipt in the
`X-OracleDesk-Receipt` header and the `receipt` body field (replays return
the same bytes). It binds the payment id, settlement transaction, trace id
and hash, verdict at sale, amount, asset, network, `payTo`, payer and
`settledAt`, so a buyer can prove to a third party what was sold to them.
Verify it offline in the browser:

```ts
import { fetchKeySet, verifyReceipt } from "../x402/verify-client";

const keys = await fetchKeySet("https://x402.example.org"); // cached per origin; https only
const r = await verifyReceipt(response.headers.get("X-OracleDesk-Receipt")!, keys, {
  now: Math.floor(Date.now() / 1000),
});
if (!r.ok) throw new Error(`receipt rejected: ${r.reason}`);
// r.fields.traceHash must equal the hash you verified the bytes against.
```

`fetchKeySet` refuses plain HTTP outside localhost. Re-fetch a lost receipt
with `GET /receipts/:paymentId`, sending the original `PAYMENT-SIGNATURE`.
The encoding and golden vectors (`docs/vectors/x402-receipt-v1.json`) are
described in [architecture.md](architecture.md#x402-signed-delivery-receipts-330).

## Off-chain math mirrors

```ts
import { calcSellShares } from "../agents/core/fpmm";
```

The exact share-to-collateral inverse is implemented in three places
that must agree bit-for-bit:

- "contracts/market-core/src/math.rs" — `isqrt` and `calc_sell_shares`
  (the source of truth)
- "model/fpmm_model.py" — `calc_sell_shares`
- "agents/core/fpmm.ts" — `isqrt` and `calcSellShares`

The older `collateralOutForShares` / `collateral_out_for_shares` inverses
still exist but are deprecated: they do not apply the pool-favouring
correction loop, so they can disagree with the contract by a few units.
For an exact share amount, use the off-chain `calcSellShares` /
`calc_sell_shares` helper to derive a collateral-out quote, then submit
`sell` or `sell_v2` with an explicit `max_shares_in` bound. There is no
on-chain `sell_shares`, `quote_sell_shares`, `split`, or `merge` entrypoint.

The same code ships as the dependency-free workspace package
`@oracledesk/core` (`packages/core`): import `@oracledesk/core/fpmm` for the
FPMM math, plus the `/canonical`, `/merkle`, and `/decision` subpath exports
for trace canonicalization/hashing, Merkle proofs, and decision hashing. The
package needs neither `node:crypto` nor `Buffer`, so it runs in browsers as
well as Node. Golden vectors for every module are committed under
`packages/core/vectors/` and replayed by the package's tests.

### Bindings interface versions

`packages/bindings/*` start at `0.1.0`. A breaking interface change requires a
minor bump while the major is zero, then a major bump after 1.0.0; additions need
at least a patch. Read each package's `CHANGELOG.md` and `interface.json` before
syncing. The manifest describes functions, named/tuple types, numeric errors and
event payloads directly from the built WASM. Hash-critical resolver types carry
ADR 0001 compatibility implications. See CONTRIBUTING's interface workflow.