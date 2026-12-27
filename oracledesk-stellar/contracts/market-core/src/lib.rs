#![no_std]

/// Host-side arithmetic API for the differential oracle, fuzz targets and
/// Kani proofs. This is not a contract interface: only `#[contractimpl]`
/// methods become wasm exports, so exposing the module does not change the
/// spec or the wasm ABI, and LTO strips unused functions from the binary.
#[doc(hidden)]
pub mod math;
#[cfg(kani)]
mod math_proofs;
pub mod ttl;

use math::{MathError, SettleLedger, Settlement, BPS, MAX_SETS};
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, panic_with_error, token,
    Address, Bytes, BytesN, Env, String, Vec,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const DAY_IN_LEDGERS: u32 = 17_280;
const BUMP_THRESHOLD: u32 = 30 * DAY_IN_LEDGERS;
const BUMP_TO: u32 = 60 * DAY_IN_LEDGERS;

/// Fee ceiling: 10%.
const MAX_FEE_BPS: u32 = 1_000;
/// Minimum seed liquidity: 100 USDC (7 decimals). Stops spam markets.
const MIN_SEED: i128 = 100 * 10_000_000;
/// Hard cap on one page of a directory view (`open_markets`,
/// `markets_by_category`, `markets_of`), so a read cannot be forced to
/// return an unbounded vector. Clients page with `start += MAX_PAGE`.
const MAX_PAGE: u32 = 50;
/// Markets a single `rebuild_open_index` call may scan (admin backfill of
/// pre-upgrade markets, run in bounded batches).
const MAX_BACKFILL_BATCH: u64 = 200;

/// Redemption-window bounds, in seconds. A holder cannot be forced to redeem
/// within weeks of resolution (180-day floor), and a market cannot sit
/// waitable-forever (5-year ceiling). The 365-day default is snapshotted
/// into each market at creation, so an admin change never moves an
/// existing deadline.
#[cfg(not(feature = "local-short-windows"))]
const DEFAULT_REDEEM_HORIZON_SECS: u64 = 365 * ttl::DAY_SECS;
#[cfg(feature = "local-short-windows")]
const DEFAULT_REDEEM_HORIZON_SECS: u64 = 30;
#[cfg(not(feature = "local-short-windows"))]
const MIN_REDEEM_HORIZON_SECS: u64 = 180 * ttl::DAY_SECS;
#[cfg(feature = "local-short-windows")]
const MIN_REDEEM_HORIZON_SECS: u64 = 30;
const MAX_REDEEM_HORIZON_SECS: u64 = 1_825 * ttl::DAY_SECS;

/// Observations kept per market for the legacy TWAP ring buffer (closed
/// #11), read only for migrating a market to `OracleStateV2` (issue #374).
/// A consumer asking for a time older than the oldest surviving observation
/// gets `ObservationTooOld` instead of a wrong answer.
const ORACLE_RING: u32 = 16;

/// Largest `OracleStateV2::cardinality` a market may grow to (issue #374).
/// Binary-searching this many ring slots (a follow-up to this change; today
/// `observe_at` still scans linearly) stays well under the per-transaction
/// read-entry limit alongside a trade; see `docs/wave-issues` for the
/// budget work this is deferred to.
const MAX_CARDINALITY: u32 = 256;

/// New slots `grow_oracle` may pre-initialise per call, so growing all the
/// way to `MAX_CARDINALITY` costs the grower several calls rather than one
/// footprint-busting one.
const MAX_GROW_PER_CALL: u32 = 32;

/// Default `OracleStateV2::bucket_secs`: at most one new observation slot
/// per market per minute, however busy trading is.
const DEFAULT_BUCKET_SECS: u32 = 60;
const MIN_BUCKET_SECS: u32 = 5;
const MAX_BUCKET_SECS: u32 = 3_600;

/// Markets one `redeem_many` / `claim_pool_remainders` call may settle.
///
/// Measured with `measure_redeem_many_resources` (see the tests; run it
/// explicitly with `--ignored --nocapture` to regenerate) and checked
/// against the network per-transaction limits below, keeping every figure
/// under 75% of its limit for headroom. Each market adds 3 read entries
/// (Market, Position, Settle) and 2 write entries (Position removed, Settle
/// updated); the aggregated transfer and the instance entries are shared
/// across the batch.
///
/// LIMITS (mainnet snapshot 2026-07-10, enforced by the test env — see
/// `InvocationResourceLimits::mainnet()` in the SDK):
///   instructions 400,000,000 | memory 41,943,040 B | disk read entries 200
///   | write entries 200 | ledger entries 400 (footprint total) | read bytes
///   200,000 | write bytes 132,096 | contract events 16,384 B
/// MEASURED, batch of N (direct market-core call, one holder, every
/// position redeemable; live entries, so `footprint` = reads + writes):
///    N |    insns |    mem B | reads | writes | footprint | write B | events B
///    1 |  409,515 |   55,861 |    10 |      5 |        15 |     840 |      404
///    5 |1,258,619 |  163,347 |    22 |     13 |        35 |   2,120 |    1,076
///   10 |2,586,602 |  355,282 |    37 |     23 |        60 |   3,720 |    1,916
///   20 |6,133,201 |  931,077 |    67 |     43 |       110 |   6,920 |    3,596
///   30 |10,687,968|1,762,772 |    97 |     63 |       160 |  10,120 |    5,276
///   40 |16,308,578|2,850,367 |   127 |     83 |       210 |  13,320 |    6,956
///   45 |19,448,071|3,490,127 |   142 |     93 |       235 |  14,920 |    7,796
///   46 |20,093,044|3,625,756 |   145 |     95 |       240 |  15,240 |    7,964
/// Rows are the direct market-core call; the treasury wrappers add a
/// constant two read entries (their own config and instance entries) and no
/// extra writes — measured at this cap by
/// `measure_treasury_redeem_many_resources` in `contracts/treasury`:
/// N=46 treasury path = 147 reads, 95 writes, 242 footprint, 33.1M insns,
/// 15,240 write B, 7,964 event B.
/// At N=46 the live-state binding axis (footprint, 5N+10) sits at 240/400 =
/// 60% of the ledger-entry limit; the other entry axes are write entries
/// 95/200 = 47.5% and events 7,964/16,384 = 49%, while instructions (5-8%),
/// memory (9-13%) and write bytes (12%) stay far below.
/// Worst case, if the touched entries had to be restored from disk (archived
/// state), the 3N+7 reads would hit the 200-entry disk-read limit at
/// 147/200 = 73.5% on the treasury path (145/200 = 72.5% direct) — under
/// the 75% headroom line with room left for the transaction overhead this
/// harness cannot see (auth entries, source account). N=47 would measure
/// exactly 150/200 = 75.0% with zero margin, so 46 is the largest
/// defensible cap.
const MAX_BATCH: u32 = 46;

/// Holders one `extend_market_ttl` call may list (issue #371). Unlike
/// `MAX_BATCH` this is not yet measured against `contracts/budget-tests`
/// (that measurement is tracked as follow-up work); 40 is a conservative
/// bound chosen to sit well under `MAX_BATCH`'s measured footprint, since
/// each extended position costs strictly less (one read, plus a write only
/// when its TTL is below threshold) than a full redemption.
const MAX_TTL_BATCH: u32 = 40;

/// A proposed admin handover must be accepted (or cancelled) within this many
/// seconds, so a proposal forgotten by the outgoing admin cannot be used to
/// seize control months later. 7 days.
const ADMIN_PROPOSAL_TTL_SECS: u64 = 7 * 86_400;

/// How far a `halt_trading` effective time may be backdated (issue #22).
///
/// Seven days, deliberately the *same* window the resolver already grants its
/// signers (`resolver::SIGNER_GRACE_SECS`: attestations are accepted until
/// `close_time + 7 days`). A halt may therefore reach back no further than the
/// period in which post-close trading is already tolerated today, which keeps
/// the earliest possible `effective_at` inside the window whose trades the
/// agreed late-trade policy discloses. Anything longer would rewrite history
/// beyond the evidence a signer set can credibly attest to.
const MAX_BACKDATE_SECS: u64 = 7 * 86_400;
/// #17: maximum byte length of `create_market`'s `meta_uri`. The `Market`
/// record is read and rewritten on every `buy`/`sell`, so an unbounded URI
/// makes every later trade on that market proportionally more expensive —
/// the caller picks the price of all future trading, forever. 256 bytes
/// covers an IPFS gateway URL (`ipfs://<cidv1>`, a ~70-char subdomain link,
/// or a DNSLink URL) with generous headroom.
const MAX_META_URI_LEN: u32 = 256;

/// Delay before a proposed resolver migration may be accepted.
const MARKET_RESOLVER_DELAY_SECS: u64 = 2 * 86_400;
const MARKET_RESOLVER_PROPOSAL_TTL_SECS: u64 = 7 * 86_400;

/// A market is considered stalled after 45 days. This is strictly longer
/// than the resolver's 30-day resolution grace plus 7-day signer grace.
pub const RESOLVER_STALL_SECS: u64 = 45 * 86_400;
const _: () = assert!(RESOLVER_STALL_SECS > 30 * 86_400 + 7 * 86_400);

#[cfg(feature = "local-short-windows")]
soroban_sdk::contractmeta!(key = "oracledesk_build", val = "local-short-windows");

// ---------------------------------------------------------------------------
// Types shared with the frontend/backend
// ---------------------------------------------------------------------------
// The canonical definitions live in `oracledesk-types` and are re-exported
// here so every consumer (contracts, generated bindings, off-chain tooling)
// sees one Rust type. `#[contracttype]` still exports them into this
// contract's spec, so generated TypeScript bindings are unchanged.
pub use oracledesk_types::{Category, MarketStatus, Outcome};

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Market {
    pub creator: Address,
    /// sha256 of the canonical question JSON stored off-chain (IPFS), so a
    /// client can prove the text it shows is the text that was committed.
    pub question_hash: BytesN<32>,
    /// Commitment to how this market will be resolved, fixed at creation so
    /// the creator cannot pick favorable resolution rules after seeing
    /// trading activity. The resolver contract verifies a revealed spec
    /// against this hash before configuring itself for the market. See
    /// `docs/adr/0001-resolution-commitment.md`.
    pub resolution_hash: BytesN<32>,
    /// IPFS CID / URI of the question metadata.
    pub meta_uri: String,
    pub category: Category,
    /// Unix seconds (ledger timestamp). Trading stops at this time.
    pub close_time: u64,
    /// Snapshot of the fee at creation so later config changes never move it.
    pub fee_bps: u32,
    pub status: MarketStatus,
    pub reserve_yes: i128,
    pub reserve_no: i128,
    /// Complete sets in existence == collateral locked for this market.
    pub sets_minted: i128,
    /// Trading fees waiting for `sweep_fees`.
    pub fees_accrued: i128,
    /// Creator has withdrawn the pool remainder after finality.
    pub lp_claimed: bool,
}

/// #19: the frequently-mutated half of `Market` — everything the trade,
/// resolution and settlement paths read and rewrite. Stored under
/// `DataKey::MarketHot(id)`. It excludes the variable-size metadata
/// (`meta_uri`) and the two creation-time hashes, so every `buy`/`sell`
/// reads and writes a strictly smaller record than the flat `Market`
/// it replaces. The full `Market` shape survives as the read model:
/// `get_market` assembles it from the hot and cold entries, so the
/// exported view signature and returned struct are unchanged.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarketHot {
    pub creator: Address,
    /// Unix seconds (ledger timestamp). Trading stops at this time.
    pub close_time: u64,
    /// Snapshot of the fee at creation so later config changes never move it.
    pub fee_bps: u32,
    pub status: MarketStatus,
    pub reserve_yes: i128,
    pub reserve_no: i128,
    /// Complete sets in existence == collateral locked for this market.
    pub sets_minted: i128,
    /// Trading fees waiting for `sweep_fees`.
    pub fees_accrued: i128,
    /// Creator has withdrawn the pool remainder after finality.
    pub lp_claimed: bool,
}

/// #19: the immutable-after-creation half of `Market` — metadata that only
/// `get_market` (and creation) needs. Stored under `DataKey::MarketCold(id)`;
/// no trade path ever reads or writes it.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarketCold {
    /// sha256 of the canonical question JSON stored off-chain (IPFS).
    pub question_hash: BytesN<32>,
    /// Commitment to the resolution rules, fixed at creation (ADR 0001).
    pub resolution_hash: BytesN<32>,
    /// IPFS CID / URI of the question metadata (bounded by #17's
    /// `MAX_META_URI_LEN`).
    pub meta_uri: String,
    pub category: Category,
}

// #19: plain (non-`contractimpl`) conversions between the flat `Market`
// view and the split entries; nothing here is an exported entrypoint.
impl From<&Market> for MarketHot {
    fn from(m: &Market) -> Self {
        MarketHot {
            creator: m.creator.clone(),
            close_time: m.close_time,
            fee_bps: m.fee_bps,
            status: m.status,
            reserve_yes: m.reserve_yes,
            reserve_no: m.reserve_no,
            sets_minted: m.sets_minted,
            fees_accrued: m.fees_accrued,
            lp_claimed: m.lp_claimed,
        }
    }
}

impl From<&Market> for MarketCold {
    fn from(m: &Market) -> Self {
        MarketCold {
            question_hash: m.question_hash.clone(),
            resolution_hash: m.resolution_hash.clone(),
            meta_uri: m.meta_uri.clone(),
            category: m.category,
        }
    }
}

impl Market {
    fn assembled(hot: &MarketHot, cold: &MarketCold) -> Market {
        Market {
            creator: hot.creator.clone(),
            question_hash: cold.question_hash.clone(),
            resolution_hash: cold.resolution_hash.clone(),
            meta_uri: cold.meta_uri.clone(),
            category: cold.category,
            close_time: hot.close_time,
            fee_bps: hot.fee_bps,
            status: hot.status,
            reserve_yes: hot.reserve_yes,
            reserve_no: hot.reserve_no,
            sets_minted: hot.sets_minted,
            fees_accrued: hot.fees_accrued,
            lp_claimed: hot.lp_claimed,
        }
    }
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Position {
    pub yes: i128,
    pub no: i128,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lifecycle {
    Open,
    Final,
    Closed,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarketView {
    pub market: Market,
    pub lifecycle: Lifecycle,
    pub redeem_deadline: Option<u64>,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingMarketResolver {
    pub new_resolver: Address,
    pub eta: u64,
    pub expires_at: u64,
}

/// Per-market settlement bookkeeping (issue #14). Lives in its own entry so
/// the `Market` XDR stays unchanged.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettleState {
    /// Outcome shares held outside the pool (user positions), still
    /// redeemable. `redeem` decrements the redeeming holder's shares on both
    /// sides, so a losing-side redemption (payout 0) still clears here.
    pub outstanding_yes: i128,
    pub outstanding_no: i128,
    /// Timestamp of `resolve` / `void_market`; 0 while the market is Open.
    pub finalized_at: u64,
    /// Redemption window, snapshotted at creation from the admin default.
    /// `redeem_deadline = finalized_at + horizon_secs`.
    pub horizon_secs: u64,
    /// Share/pool collateral already paid to holders and the LP (`redeem`
    /// payouts + the pool value of `claim_pool_remainder`); tracks what of
    /// `sets_minted` has left the market. LP fees paid alongside the pool
    /// remainder are **not** counted here: they never entered `sets_minted`
    /// (issue #276, see docs/formal-verification.md "Settlement").
    pub paid_out: i128,
    /// `finalize_market` has swept the market's remaining balance; no
    /// redemption or claim can ever pay out again.
    pub closed: bool,
}

/// Per-market TWAP accumulator (issue #11). Lives in its own entry so the
/// `Market` XDR stays unchanged.
///
/// Semantics: at the start of every trade the price that held since the last
/// trade is folded into `price_cumulative` over the elapsed interval; the
/// post-trade price then becomes `last_price_bps` until the next trade. That
/// is the Uniswap-v2 model, and it is what makes manipulation expensive —
/// moving the average requires holding the price away from fair value across
/// one or more ledger boundaries, not just within a single transaction.
///
/// Overflow analysis: `last_price_bps <= 10_000` and each interval adds
/// `price * dt` seconds. A 100-year market lifetime accumulates at most
/// `10_000 * 3.2e9 ~ 3.2e13`; even a pathological `dt = u64::MAX` gives
/// `1.8e19 * 1e4 = 1.8e23`. `i128::MAX` is ~1.7e38, so there is no feasible
/// lifetime that overflows — and every step is `checked_*` anyway, so a
/// violation rejects the transaction instead of corrupting the accumulator.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OracleState {
    /// Running sum of `last_price_bps * seconds_elapsed` since creation.
    pub price_cumulative: i128,
    /// Timestamp the accumulator was last advanced to (the timestamp of the
    /// most recent trade). The last traded price holds from here onward.
    pub last_ts: u64,
    /// YES price in bps as of the most recent trade.
    pub last_price_bps: u32,
    /// Ring slot of the newest observation, in `0..ORACLE_RING`.
    pub obs_index: u32,
    /// Observations written so far, capped at `ORACLE_RING`.
    pub obs_count: u32,
}

/// One point in the TWAP ring buffer. At most one per distinct timestamp,
/// except a placeholder pre-initialised by `grow_oracle` (`ts: 0`): it
/// sits outside the active `[oldest, oldest + obs_count)` range until a
/// real trade advances into it, so `observe_at`'s scan never reads it as
/// if it were a genuine observation.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Observation {
    pub ts: u64,
    /// `OracleState::price_cumulative` as of `ts`.
    pub cumulative: i128,
}

/// Replaces `OracleState` (issue #374): at most one *new* observation slot
/// per `bucket_secs`, so busy trading no longer erases history by cycling
/// through all `ORACLE_RING = 16` slots in under two minutes. `Obs(u64,
/// u32)` slots are reused; growing or shrinking `ORACLE_RING` only ever
/// meant growing the *fixed* ring before, where V2's `cardinality` is a
/// runtime, per-market, growable size up to `MAX_CARDINALITY`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OracleStateV2 {
    pub price_cumulative: i128,
    pub last_ts: u64,
    pub last_price_bps: u32,
    /// Ring slot of the newest observation, in `0..cardinality`.
    pub obs_index: u32,
    /// Observations written so far, capped at `cardinality`.
    pub obs_count: u32,
    /// Slots currently in rotation. Grows to `cardinality_next` only when
    /// `obs_index` wraps back to the start of the ring (Uniswap v3
    /// semantics): growing mid-ring would break the sorted order
    /// `observe_at` relies on.
    pub cardinality: u32,
    /// Grown-to size requested via `grow_oracle`, applied at the next wrap.
    pub cardinality_next: u32,
    /// Seconds per bucket: at most one new slot is written per bucket per
    /// market. Snapshotted at creation from `DefaultOracleBucket`.
    pub bucket_secs: u32,
}

/// Why a market in a batch call did not settle. `Duplicate` is reserved:
/// ids are validated strictly ascending first, so a duplicate is rejected
/// as `InvalidAmount` before the batch runs and never reaches a skip.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipReason {
    NotFound,
    NotFinal,
    NothingToRedeem,
    AlreadyClaimed,
    NotCreator,
    Duplicate,
    Closed,
}

/// Per-market result of a batch settlement.
///
/// This union stands in for the `Option<SkipReason>` sketched in the issue:
/// a `#[contracttype]` struct field of type `Option<CustomType>` does not
/// compile under the `testutils` feature (on for every `cargo test` build).
/// The derive emits an xdr conversion gated on `CustomType: Into<ScVal>`,
/// but `#[contracttype]` enums only derive `TryFrom`, and the missing impls
/// cannot be supplied from this crate: `From<Enum> for ScVal` collides with
/// the derive's own `TryFrom` through core's blanket impl (E0119), and
/// `TryFrom<&Option<Enum>> for ScVal` violates the orphan rule (E0117).
/// The union carries the same information and surfaces as a discriminated
/// union in the generated TS bindings.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BatchStatus {
    /// The market settled and paid `BatchItem::payout`.
    Settled,
    /// The market was skipped; `BatchItem::payout` is 0.
    Skipped(SkipReason),
}

/// One market's outcome inside a `BatchResult`, in request order.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchItem {
    pub market_id: u64,
    pub payout: i128,
    pub status: BatchStatus,
}

/// Result of `redeem_many` / `claim_pool_remainders`: `total` is the single
/// aggregated transfer, `items` has one entry per requested market in the
/// same order.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BatchResult {
    pub total: i128,
    pub items: Vec<BatchItem>,
}

/// What `finalize_market` does with the LP-owned parts of its sweep (the
/// unclaimed pool remainder and unclaimed LP fees) once the deadline has
/// passed without the LP claiming them (issue #372).
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LpExpiryPolicy {
    /// Pay `Market::creator` at finalization time.
    PayLp,
    /// Sweep to `SweepTerms::residual_recipient` instead.
    SweepToResidual,
}

/// Per-market `finalize_market` destinations, snapshotted at creation as a
/// side entry (`DataKey::SweepTerms`) so `FeeTerms`'s XDR (and anything
/// already reading it) stays unchanged.
///
/// Protocol fees are never part of this: they always go to
/// `FeeTerms.recipient` (or the live treasury for a legacy market with no
/// `FeeTerms`), matching `sweep_fees`. Markets created before this entry
/// existed have none; `finalize_market` falls back to
/// `residual_recipient = FeeTerms.recipient` (or the live treasury) and
/// `lp_expiry = SweepToResidual`, which reproduces the pre-#372 behaviour
/// exactly, so no deployed market's payout changes retroactively.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SweepTerms {
    /// Where expired user claims and void rounding dust go.
    pub residual_recipient: Address,
    pub lp_expiry: LpExpiryPolicy,
}

/// The computed destination of each part of a `finalize_market` sweep,
/// without executing it (issue #372). `finalize_preview` returns this so a
/// keeper or UI can show who gets what before calling.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FinalizePreview {
    pub swept: i128,
    pub protocol_fees: i128,
    pub protocol_recipient: Address,
    pub residual: i128,
    pub residual_recipient: Address,
    pub lp_amount: i128,
    pub lp_recipient: Address,
}

/// What `finalize_market` actually paid, and to whom (issue #351). Stored so a
/// holder that is itself a contract (the treasury) can book its share after
/// the fact: positions read as zero once the market is closed and events are
/// not readable on-chain.
/// `protocol_fees + unclaimed_user + dust + lp_claim + lp_fees == swept`.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FinalizeReceipt {
    /// How the market resolved, so shares can be valued from this alone.
    pub status: MarketStatus,
    pub swept: i128,
    pub protocol_fees: i128,
    pub protocol_recipient: Address,
    /// Reserved for shares never redeemed; paid to `residual_recipient`.
    pub unclaimed_user: i128,
    /// Void rounding residue; paid to `residual_recipient`.
    pub dust: i128,
    pub residual_recipient: Address,
    /// The unclaimed LP pool remainder; paid to `lp_recipient`.
    pub lp_claim: i128,
    /// Unclaimed LP fees; paid to `lp_recipient`.
    pub lp_fees: i128,
    pub lp_recipient: Address,
}

/// Fee destination and split, snapshotted per market at creation as a side
/// entry (`DataKey::FeeTerms`) so `Market`'s XDR shape never changes.
///
/// Markets created before this entry existed have no `FeeTerms` and keep the
/// legacy behaviour: `sweep_fees` pays whatever `DataKey::Treasury` holds at
/// sweep time, with the protocol keeping 100% of the fee. That fallback is
/// documented in `sweep_fees` and makes the upgrade migration-free.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeeTerms {
    /// Where the protocol's fee share is swept. Frozen at creation: later
    /// `set_treasury` calls never redirect fees already earned.
    pub recipient: Address,
    /// Protocol's share of each trade fee in bps; the rest is the LP's.
    /// 0..=BPS. At BPS (the default) the split is exactly today's behaviour.
    pub protocol_share_bps: u32,
}

/// Per-market circuit breakers, snapshotted at creation from
/// `DataKey::DefaultBreaker`. 0 disables each check. A market without a
/// `Breaker` entry (created before breakers existed) is never checked.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BreakerConfig {
    /// Maximum |post-price - pre-price| a single trade may move in bps.
    pub max_impact_bps: u32,
    /// Maximum |post-price - ledger-open price| cumulative movement in bps.
    pub band_bps: u32,
}

/// Temporary (one ledger) band reference for a market.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BandState {
    pub ledger_seq: u32,
    pub ref_price_bps: u32,
}

/// What the band's reference price tracks (issue #373). `LedgerOpen` is the
/// original, single-ledger-only anchor (see `BreakerConfig`); `Twap(w)`
/// anchors to the market's own `w`-second time-weighted average instead, so
/// walking the price over many ledgers (each individually under
/// `max_impact_bps`) is bounded by `band_bps` from the average rather than
/// resetting every ledger.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BandAnchor {
    LedgerOpen,
    /// Window in seconds, fed to `twap`.
    Twap(u64),
}

/// Per-market circuit breakers, snapshotted at creation from
/// `DataKey::DefaultBreakerV2` (issue #373). Supersedes `BreakerConfig` for
/// markets that have one; `breaker_config_v2` synthesises `anchor =
/// LedgerOpen` for a market with only the legacy `BreakerConfig`.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BreakerConfigV2 {
    pub max_impact_bps: u32,
    pub band_bps: u32,
    pub anchor: BandAnchor,
    /// Under `Twap`, the minimum ring observation count before the TWAP
    /// anchor is trusted; below it, `LedgerOpen` is used instead (a fresh
    /// market's only "observation" is its seed price, which is not yet a
    /// time-weighted average of anything).
    pub min_twap_obs: u32,
}

/// Which source actually produced a `BreakerVerdict`'s anchor.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnchorSource {
    LedgerOpen,
    Twap,
}

/// A trade's side and size, for `breaker_check` (issue #373): mirrors
/// `do_buy`/`do_sell`'s own inputs so a preview matches the real call.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TradeSide {
    Buy(i128),
    Sell(i128),
}

/// Structured reason a `breaker_check` would or would not trip, for any
/// side (issue #373). Since a revert cannot itself emit an event, this is
/// the observability path for *why*, not just whether.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BreakerVerdict {
    pub trips: bool,
    /// The error the real call would fail with, when `trips`.
    pub reason: Option<u32>,
    pub pre_bps: u32,
    pub post_bps: u32,
    pub anchor_bps: u32,
    pub anchor_source: AnchorSource,
    /// `band_bps - |post_bps - anchor_bps|`; negative exactly when the band
    /// trips. (`max_impact_bps` has no separate headroom field: a single
    /// trade either does or does not clear it, and the band is the
    /// manipulation-resistant check this issue is about.)
    pub headroom_bps: i32,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub admin: Address,
    pub collateral: Address,
    pub treasury: Address,
    pub resolver: Address,
    pub default_fee_bps: u32,
    pub protocol_fee_share_bps: u32,
    pub paused: bool,
}

/// A proposed admin handover (#62). Absent when no transfer is pending.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingAdmin {
    pub address: Address,
    pub expires_at: u64,
}

/// How a **voided** market pays its holders back (issue #21), chosen and
/// frozen by the creator at market creation.
///
/// `HalfPerShare` is today's rule (`math::settle_value`) and remains the
/// default for every market that has no `DataKey::VoidPolicy` entry, so
/// markets created before this change read exactly as before.
/// `CostBasis` refunds each holder the collateral it actually put in, capped
/// pro-rata when the positive bases exceed the refund pot.
///
/// Stored as a sidecar entry rather than as a `Market` field: `Market`'s XDR
/// is decoded by resolver, treasury and router through `contractimport!`
/// copies of this contract's wasm that the repo pins by sha256, so adding a
/// field would force a blob rebuild that cannot be performed here. See
/// `docs/architecture.md`, "Void refund policies".
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VoidPolicy {
    HalfPerShare,
    CostBasis,
}

/// The two numbers a `CostBasis` void pays out of, frozen by `void_market`
/// (issue #21). Holders and the LP are settled against this snapshot and
/// never against live storage, which is what makes the payouts independent of
/// the order in which `redeem` is called.
#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VoidSnapshot {
    /// Complete sets in existence at void time — the collateral the pot can
    /// ever pay. `pot == m.sets_minted`.
    pub pot: i128,
    /// Sum of the *positive* holder bases at void time.
    pub basis_total: i128,
}

// ---------------------------------------------------------------------------
// Storage keys
// ---------------------------------------------------------------------------

#[contracttype]
pub enum DataKey {
    // instance storage (one entry, shared TTL): global config
    Admin,
    PendingAdmin,
    Collateral,
    Treasury,
    Resolver,
    PendingResolver,
    ResolverSnapshotFrom,
    PendingMarketResolver(u64),
    PendingTreasury,
    DefaultFeeBps,
    ProtocolFeeShareBps,
    DefaultBreaker,
    Paused,
    NextId,
    DefaultRedeemHorizon,
    /// `LpExpiryPolicy` snapshotted into markets created after the call
    /// (issue #372). Absent means `PayLp` (see `set_default_lp_expiry`).
    DefaultLpExpiry,
    /// `BreakerConfigV2` default (issue #373). Absent means no `BreakerV2`
    /// is snapshotted into new markets (they may still get the legacy
    /// `BreakerConfig` from `DefaultBreaker`).
    DefaultBreakerV2,
    /// Default `OracleStateV2::bucket_secs` snapshotted into markets
    /// created after the call (issue #374). Absent means
    /// `DEFAULT_BUCKET_SECS`.
    DefaultOracleBucket,
    // persistent storage (one entry each, own TTL)
    Market(u64),
    Position(u64, Address),
    Settle(u64),
    /// Legacy TWAP accumulator (closed #11). Read only for migration; see
    /// `OracleV2`.
    Oracle(u64),
    /// `OracleStateV2` (issue #374). `Obs(u64, u32)` slots are shared with
    /// the legacy `Oracle` entry they migrate from.
    OracleV2(u64),
    Obs(u64, u32),
    FeeTerms(u64),
    /// `SweepTerms` snapshotted at creation (issue #372). Absent for
    /// markets created before it existed; `finalize_market` falls back to
    /// the legacy destinations documented on `SweepTerms`.
    SweepTerms(u64),
    LpFees(u64),
    Breaker(u64),
    /// `BreakerConfigV2` snapshotted at creation (issue #373), independent
    /// of the legacy `Breaker` entry. Absent means the market has no V2
    /// config; `breaker_config_v2` then synthesises one with `anchor =
    /// LedgerOpen` from `Breaker`, if that exists.
    BreakerV2(u64),
    MarketResolver(u64),
    // per-token collateral allow-list and solvency accounting (#151)
    CollateralParams(Address),
    MarketCollateral(u64),
    Locked(Address),
    // temporary storage (expires on its own, one entry per market)
    Band(u64),
    // persistent, written once by `finalize_market` (#351)
    FinalizeReceipt(u64),

    // persistent storage — on-chain market directories (#25). Counter-indexed
    // like reasoning-registry's `MarketTraceCount`/`MarketTrace`: no
    // directory is ever an unbounded `Vec` in a single entry. Append-only
    // listing of ids; `*At` keys map index -> id, `*Index` keys are the
    // reverse maps that make removal O(1) swap-removes. Swap-remove means
    // pages are an order-unstable snapshot: paginating while markets are
    // resolved/positions emptied can skip or repeat ids, so clients must
    // de-duplicate (see docs/architecture.md).
    //
    /// Number of currently-Open markets (`OpenAt(0..OpenCount)`). Persistent,
    /// not instance: it is written on every lifecycle transition and a hot
    /// counter in instance storage would make every call's instance entry
    /// write heavier.
    OpenCount,
    OpenAt(u32),
    OpenIndex(u64),
    /// Append-only per-category list of every market ever created in the
    /// category; status filtering is the client's job (or an intersection
    /// with the open directory).
    CategoryCount(Category),
    CategoryAt(Category, u32),
    /// Markets `holder` has a non-empty position in, maintained inside
    /// `save_position` on empty/non-empty transitions only.
    HolderCount(Address),
    HolderAt(Address, u32),
    HolderIndex(Address, u64),
    // ----- #21 cost-basis void refunds --------------------------------------
    // Append-only: `DataKey`'s discriminants are positional in XDR, so every
    // entry above keeps its index. All four are absent for markets created
    // before this change, and "absent" is defined as the legacy behaviour.
    /// The market's [`VoidPolicy`]. Absent = [`VoidPolicy::HalfPerShare`].
    VoidPolicy(u64),
    /// Net collateral a holder paid in minus took out, for `CostBasis`
    /// markets only. Signed: a holder who sold at a profit has a negative
    /// basis and is refunded nothing. Removed with its position.
    CostBasis(u64, Address),
    /// Sum of the *positive* `CostBasis` entries of a market, maintained in
    /// O(1) on every basis write so the void pro-rata needs no holder
    /// enumeration.
    BasisTotal(u64),
    /// [`VoidSnapshot`] written by `void_market` for `CostBasis` markets.
    VoidSnapshot(u64),
    // ----- #22 event-driven early close --------------------------------------
    /// `halt_trading` recorded: trading ends at this timestamp instead of at
    /// `Market::close_time`. Absent = no halt, so `effective_close == close_time`
    /// and every pre-upgrade market behaves exactly as before. One entry per
    /// market, written at most once (there is no unfinalised state to clear:
    /// disputes are settled on the resolver side *before* `halt_trading` runs).
    EarlyClose(u64),
    /// Timestamp of the last accepted `buy`/`sell`, written on every trade and
    /// read back by `TradingHalted` so the disclosed late-trade window
    /// `[effective_at, halted_at)` can be anchored to a real on-chain trade
    /// (issue #22). One entry per market; it never grows.
    LastTrade(u64),
    // #19: hot/cold split of `Market`, appended after every existing variant
    // so the discriminants of the keys above never shift.
    MarketHot(u64),
    MarketCold(u64),
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    NotInitialized = 1,
    Paused = 2,
    InvalidFee = 3,
    InvalidAmount = 4,
    InvalidProbability = 5,
    InvalidCloseTime = 6,
    MarketNotFound = 7,
    MarketNotOpen = 8,
    MarketClosed = 9,
    NotClosedYet = 10,
    NotFinal = 11,
    SlippageExceeded = 12,
    InsufficientShares = 13,
    InsufficientLiquidity = 14,
    MarketTooLarge = 15,
    NothingToRedeem = 16,
    AlreadyClaimed = 17,
    Overflow = 18,
    /// `buy_v2` / `sell_v2` called with `env.ledger().timestamp() > deadline`.
    DeadlineExpired = 19,
    /// `buy_v2` / `sell_v2` average execution price worse than the limit.
    LimitPriceExceeded = 20,
    /// A single trade would move the price more than `max_impact_bps`.
    /// (Both this and the band reject the whole invocation, so their events,
    /// if any, roll back with it — see the note on `BreakerConfig`.)
    PriceImpactTooHigh = 21,
    /// Cumulative same-ledger movement would exceed `band_bps`.
    PriceBandExceeded = 22,
    NoPendingWiring = 23,
    InvalidWiring = 24,
    /// `accept_admin`/`cancel_admin_transfer` called with nothing proposed.
    NoPendingAdmin = 25,
    /// A proposed admin handover was not accepted within its `expires_at`.
    PendingAdminExpired = 26,
    /// `observe` / `twap` asked for a time older than every surviving
    /// observation of the market (the ring keeps the most recent 16).
    ObservationTooOld = 27,
    /// `finalize_market` called before the redemption deadline.
    RedemptionWindowOpen = 28,
    /// Market already closed by `finalize_market`; redemption is over.
    RedemptionClosed = 29,
    /// Legacy market created before `SettleState` existed: outstanding shares
    /// cannot be reconstructed on-chain, so it has no deadline and cannot be
    /// finalized (still fully redeemable).
    NotSupported = 30,
    /// A batch call carried no ids or more than `MAX_BATCH` of them.
    BatchTooLarge = 31,
    /// Inbound collateral transfer delivered fewer (or different) units than
    /// expected, e.g. a fee-on-transfer or under-delivering token (#137).
    CollateralShortfall = 32,
    /// Allow-list parameters failed validation (decimals, seed bounds).
    InvalidCollateralParams = 33,
    ResolverMismatch = 34,
    NoPendingMarketResolver = 35,
    MarketResolverNotReady = 36,
    MarketResolverExpired = 37,
    OldResolverConsentRequired = 38,
    /// `create_market` used a token missing from, or disabled in, the
    /// admin collateral allow-list (#151).
    CollateralNotAllowed = 39,
    /// The market was closed out and its remaining value swept.
    MarketClosedOut = 40,
    /// A swap-remove through a market directory hit an archived `*At` slot
    /// while its reverse index still exists. Never fires on live storage.
    DirectoryEntryArchived = 41,
    /// `halt_trading` called for a market that is already halted (issue #22).
    AlreadyHalted = 41,
    /// `halt_trading` backdated further than `MAX_BACKDATE_SECS` (issue #22).
    HaltTooOld = 42,
    /// Appended last; existing discriminants are unchanged.
    MetaUriTooLong = 41,
}

impl From<MathError> for Error {
    fn from(e: MathError) -> Self {
        match e {
            MathError::Overflow => Error::Overflow,
            MathError::InvalidInput => Error::InvalidAmount,
            MathError::InsufficientLiquidity => Error::InsufficientLiquidity,
        }
    }
}

// ---------------------------------------------------------------------------
// Events (the backend indexes these into Postgres; RPC keeps only a short
// event window, so do not rely on querying old events live)
// ---------------------------------------------------------------------------

const EVENT_VERSION: u32 = 1;

#[contractevent]
pub struct MarketCreated {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    pub creator: Address,
    pub category: Category,
    pub close_time: u64,
    pub seed_amount: i128,
    pub initial_yes_bps: u32,
}

#[contractevent]
pub struct Trade {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    #[topic]
    pub trader: Address,
    pub outcome: Outcome,
    pub is_buy: bool,
    pub collateral: i128,
    pub shares: i128,
    pub fee: i128,
    pub reserve_yes: i128,
    pub reserve_no: i128,
}

#[contractevent]
pub struct MarketResolved {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    /// None means the market was voided.
    pub outcome: Option<Outcome>,
}

#[contractevent]
pub struct Redeemed {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    #[topic]
    pub holder: Address,
    pub payout: i128,
}

#[contractevent]
pub struct FeesSwept {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    pub amount: i128,
}

#[contractevent]
pub struct MarketFinalized {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    /// Everything swept out of the market: expired user claims, an
    /// unclaimed LP remainder, rounding dust and accrued fees. Kept
    /// unchanged for compatibility; `MarketFinalizedSplit` (issue #372)
    /// reports where each part actually went — it is no longer necessarily
    /// one single transfer to the treasury.
    pub swept: i128,
    /// The part of `swept` that was reserved for shares never redeemed.
    pub unclaimed_user: i128,
    /// Rounding left over after per-holder void floors were accounted for.
    pub dust: i128,
}

/// Per-component breakdown of a `finalize_market` sweep (issue #372):
/// `protocol_fees + residual + lp_amount == MarketFinalized::swept`, always.
#[contractevent]
pub struct MarketFinalizedSplit {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    /// `Market::fees_accrued` at finalization, paid to `protocol_recipient`.
    pub protocol_fees: i128,
    pub protocol_recipient: Address,
    /// Expired user claims plus void rounding dust, paid to
    /// `residual_recipient`.
    pub residual: i128,
    pub residual_recipient: Address,
    /// The unclaimed LP pool remainder plus unclaimed LP fees, paid to
    /// `lp_recipient` (the creator, or the residual recipient — see
    /// `SweepTerms`/`LpExpiryPolicy`, including the no-trustline fallback).
    pub lp_amount: i128,
    pub lp_recipient: Address,
}

#[contractevent]
pub struct PositionsPurged {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    pub count: u32,
}

/// `grow_oracle` pre-initialised slots up to `cardinality_next` (issue
/// #374). Applied at the next ring wrap, not immediately.
#[contractevent]
pub struct OracleGrown {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    pub cardinality_next: u32,
}

/// Same sweep as `FeesSwept` plus the actual recipient. New event rather
/// than new fields so the existing `FeesSwept` XDR stays stable for
/// indexers; both are emitted on every sweep.
#[contractevent]
pub struct FeesSweptTo {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    pub recipient: Address,
    pub amount: i128,
}

#[contractevent]
pub struct LpFeesClaimed {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    #[topic]
    pub creator: Address,
    pub amount: i128,
}

#[contractevent]
pub struct PoolRemainderClaimed {
    #[topic]
    pub market_id: u64,
    #[topic]
    pub creator: Address,
    /// Pool remainder plus any LP fees drained in the same call.
    pub payout: i128,
}

#[contractevent]
pub struct TreasuryChanged {
    #[topic]
    pub version: u32,
    pub old: Address,
    pub new: Address,
}

#[contractevent]
pub struct ResolverProposed {
    #[topic]
    pub version: u32,
    pub resolver: Address,
}
#[contractevent]
pub struct ResolverChanged {
    #[topic]
    pub version: u32,
    pub old: Address,
    pub new: Address,
}
#[contractevent]
pub struct MarketResolverProposed {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    pub old: Address,
    pub new: Address,
    pub eta: u64,
}
#[contractevent]
pub struct MarketResolverChanged {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    pub old: Address,
    pub new: Address,
}
#[contractevent]
pub struct TreasuryProposed {
    #[topic]
    pub version: u32,
    pub treasury: Address,
}

#[contractevent]
pub struct AdminTransferProposed {
    #[topic]
    pub version: u32,
    pub new_admin: Address,
}
#[contractevent]
pub struct AdminTransferred {
    #[topic]
    pub version: u32,
    pub old: Address,
    pub new: Address,
}
#[contractevent]
pub struct AdminTransferCancelled {
    #[topic]
    pub version: u32,
}

#[soroban_sdk::contractclient(name = "WiringPeerClient")]
pub trait WiringPeer {
    fn market_core(env: Env) -> Address;
}

#[contractevent]
pub struct ProtocolFeeShareChanged {
    #[topic]
    pub version: u32,
    pub old: u32,
    pub new: u32,
}

/// Positions moved between holders. Indexers that track balances from
/// `Trade`/`Redeemed` must also apply this event (see docs/architecture.md).
#[contractevent]
pub struct PositionTransferred {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    #[topic]
    pub from: Address,
    pub to: Address,
    pub outcome: Outcome,
    pub amount: i128,
}

#[contractevent]
pub struct LpTransferred {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    pub from: Address,
    pub to: Address,
}

/// Emitted by `create_market_with_policy` (issue #21), *after* the unchanged
/// `MarketCreated` event: an indexer that knows nothing about void policies
/// still sees the market being created, and one that does can attribute the
/// policy without re-reading storage. Markets created through `create_market`
/// never emit this — their policy is the default `HalfPerShare`.
#[contractevent]
pub struct VoidPolicyChosen {
    #[topic]
    pub market_id: u64,
    pub policy: VoidPolicy,
}

/// Emitted by `void_market` for a `CostBasis` market (issue #21): the refund
/// pot and the positive basis total are frozen here, so every later `redeem`
/// and `claim_pool_remainder` pays from these numbers only.
#[contractevent]
pub struct CostBasisVoidSnapshotted {
    #[topic]
    pub market_id: u64,
    pub pot: i128,
    pub basis_total: i128,
}

/// Emitted by `halt_trading` (issue #22). `effective_at` is when trading *ended*
/// and `halted_at` when the chain learned about it, so the pair is exactly the
/// window the agreed late-trade policy has to cover: trades in
/// `[effective_at, halted_at)` happened at a price the event says is stale and
/// are **not** reverted (see `docs/architecture.md`, "Early close and the
/// late-trade window", and ADR 0001). `last_trade_at` anchors the window to the
/// market's real final trade, which is the number an off-chain auditor needs to
/// quantify the damage; `close_time` is carried so a consumer does not have to
/// re-read a market whose state has since moved on.
#[contractevent]
pub struct TradingHalted {
    #[topic]
    pub market_id: u64,
    pub effective_at: u64,
    pub halted_at: u64,
    pub close_time: u64,
    pub last_trade_at: u64,
}

/// V2 event: enriched market creation event (issue #521).
#[contractevent]
pub struct MarketCreatedV2 {
    #[topic]
    pub market_id: u64,
    pub creator: Address,
    pub category: Category,
    pub close_time: u64,
    pub seed_amount: i128,
    pub initial_yes_bps: u32,
    pub fee_bps: u32,
}

/// V2 event: enriched trade event (issue #521).
#[contractevent]
pub struct TradeV2 {
    #[topic]
    pub market_id: u64,
    #[topic]
    pub trader: Address,
    pub outcome: Outcome,
    pub is_buy: bool,
    pub collateral: i128,
    pub shares: i128,
    pub fee: i128,
    pub reserve_yes: i128,
    pub reserve_no: i128,
    pub timestamp: u64,
}
/// V1 event: pool remainder claimed by creator after market finality.
#[contractevent]
pub struct PoolRemainderClaimedV1 {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    #[topic]
    pub creator: Address,
    pub payout: i128,
}

/// V1 event: market pause state changed.
#[contractevent]
pub struct PausedSet {
    #[topic]
    pub version: u32,
    pub paused: bool,
}

/// V1 event: default fee for new markets changed.
#[contractevent]
pub struct DefaultFeeSet {
    #[topic]
    pub version: u32,
    pub old_fee_bps: u32,
    pub new_fee_bps: u32,
}

/// V1 event: default breaker for new markets changed.
#[contractevent]
pub struct DefaultBreakerSet {
    #[topic]
    pub version: u32,
    pub max_impact_bps: u32,
    pub band_bps: u32,
}

/// V1 event: V2 breaker defaults for new markets changed.
#[contractevent]
pub struct DefaultBreakerV2Set {
    #[topic]
    pub version: u32,
    pub breaker: BreakerConfigV2,
}

/// V1 event: default oracle bucket seconds changed.
#[contractevent]
pub struct DefaultOracleBucketSet {
    #[topic]
    pub version: u32,
    pub old_secs: u32,
    pub new_secs: u32,
}

/// V1 event: default redeem horizon seconds changed.
#[contractevent]
pub struct DefaultRedeemHorizonSet {
    #[topic]
    pub version: u32,
    pub old_secs: u64,
    pub new_secs: u64,
}

/// V1 event: default LP-expiry policy for new markets changed.
#[contractevent]
pub struct DefaultLpExpirySet {
    #[topic]
    pub version: u32,
    pub policy: LpExpiryPolicy,
}

/// V1 event: pending per-market resolver migration cancelled.
#[contractevent]
pub struct MarketResolverCancelled {
    #[topic]
    pub version: u32,
    #[topic]
    pub market_id: u64,
    pub pending: Address,
}

/// V1 event: pending global resolver proposal cancelled.
#[contractevent]
pub struct ResolverProposalCancelled {
    #[topic]
    pub version: u32,
    pub resolver: Address,
}

/// V1 event: pending treasury proposal cancelled.
#[contractevent]
pub struct TreasuryProposalCancelled {
    #[topic]
    pub version: u32,
    pub treasury: Address,
}

// ---------------------------------------------------------------------------
// Contract
// ---------------------------------------------------------------------------

#[contract]
pub struct MarketCore;

#[contractimpl]
impl MarketCore {
    /// Runs atomically at deploy time, so nobody can front-run initialization.
    /// `protocol_fee_share_bps` is the default protocol/LP split for new
    /// markets; 10_000 keeps the whole fee with the protocol (pre-upgrade
    /// behaviour). Pass 0 to give all fees to the market creators.
    pub fn __constructor(
        env: Env,
        admin: Address,
        collateral: Address,
        treasury: Address,
        resolver: Address,
        default_fee_bps: u32,
        protocol_fee_share_bps: u32,
    ) {
        #[cfg(feature = "local-short-windows")]
        {
            let standalone =
                env.crypto().sha256(&Bytes::from_slice(&env, b"Standalone Network ; February 2017"));
            if env.ledger().network_id() != standalone.to_bytes() {
                panic_with_error!(&env, Error::InvalidCollateralParams);
            }
        }
        if default_fee_bps > MAX_FEE_BPS {
            panic_with_error!(&env, Error::InvalidFee);
        }
        if protocol_fee_share_bps as i128 > BPS {
            panic_with_error!(&env, Error::InvalidFee);
        }
        let s = env.storage().instance();
        s.set(&DataKey::Admin, &admin);
        s.set(&DataKey::Collateral, &collateral);
        s.set(&DataKey::Treasury, &treasury);
        s.set(&DataKey::Resolver, &resolver);
        s.set(&DataKey::ResolverSnapshotFrom, &0u64);
        s.set(&DataKey::DefaultFeeBps, &default_fee_bps);
        s.set(&DataKey::ProtocolFeeShareBps, &protocol_fee_share_bps);
        s.set(&DataKey::Paused, &false);
        s.set(&DataKey::NextId, &0u64);
        s.set(&DataKey::DefaultRedeemHorizon, &DEFAULT_REDEEM_HORIZON_SECS);
    }

    // ----- admin ----------------------------------------------------------

    /// Starts a two-step handover of the admin role. The new admin must call
    /// `accept_admin` itself, so a typo cannot hand control to an address
    /// nobody holds.
    pub fn propose_admin(env: Env, new_admin: Address) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage().instance().set(
            &DataKey::PendingAdmin,
            &PendingAdmin {
                address: new_admin.clone(),
                expires_at: env.ledger().timestamp() + ADMIN_PROPOSAL_TTL_SECS,
            },
        );
        AdminTransferProposed { version: EVENT_VERSION, new_admin }.publish(&env);
        Ok(())
    }

    pub fn accept_admin(env: Env) -> Result<(), Error> {
        let pending = Self::load_pending(&env).ok_or(Error::NoPendingAdmin)?;
        if env.ledger().timestamp() > pending.expires_at {
            return Err(Error::PendingAdminExpired);
        }
        pending.address.require_auth();
        let old: Address = Self::instance_get(&env, &DataKey::Admin)?;
        let s = env.storage().instance();
        s.set(&DataKey::Admin, &pending.address);
        s.remove(&DataKey::PendingAdmin);
        AdminTransferred {
            version: EVENT_VERSION,
            old,
            new: pending.address,
        }
        .publish(&env);
        Ok(())
    }

    pub fn cancel_admin_transfer(env: Env) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if Self::load_pending(&env).is_none() {
            return Err(Error::NoPendingAdmin);
        }
        env.storage().instance().remove(&DataKey::PendingAdmin);
        AdminTransferCancelled { version: EVENT_VERSION }.publish(&env);
        Ok(())
    }

    pub fn set_paused(env: Env, paused: bool) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage().instance().set(&DataKey::Paused, &paused);
        PausedSet {
            version: EVENT_VERSION,
            paused,
        }
        .publish(&env);
        Ok(())
    }

    /// Affects markets created after the call; existing markets keep their fee.
    pub fn set_default_fee_bps(env: Env, fee_bps: u32) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if fee_bps > MAX_FEE_BPS {
            return Err(Error::InvalidFee);
        }
        let old_fee_bps: u32 = env
            .storage()
            .instance()
            .get(&DataKey::DefaultFeeBps)
            .unwrap_or(0);
        env.storage()
            .instance()
            .set(&DataKey::DefaultFeeBps, &fee_bps);
        DefaultFeeSet {
            version: EVENT_VERSION,
            old_fee_bps,
            new_fee_bps: fee_bps,
        }
        .publish(&env);
        Ok(())
    }

    pub fn propose_resolver(env: Env, resolver: Address) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::PendingResolver, &resolver);
        ResolverProposed { version: EVENT_VERSION, resolver }.publish(&env);
        Ok(())
    }

    pub fn cancel_resolver_proposal(env: Env) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let resolver: Address = env
            .storage()
            .instance()
            .get(&DataKey::PendingResolver)
            .ok_or(Error::NoPendingWiring)?;
        env.storage().instance().remove(&DataKey::PendingResolver);
        ResolverProposalCancelled {
            version: EVENT_VERSION,
            resolver,
        }
        .publish(&env);
        Ok(())
    }

    pub fn accept_resolver(env: Env) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let pending: Address = env
            .storage()
            .instance()
            .get(&DataKey::PendingResolver)
            .ok_or(Error::NoPendingWiring)?;
        let peer_core = WiringPeerClient::new(&env, &pending)
            .try_market_core()
            .map_err(|_| Error::InvalidWiring)?
            .map_err(|_| Error::InvalidWiring)?;
        if peer_core != env.current_contract_address() {
            return Err(Error::InvalidWiring);
        }
        let old: Address = Self::instance_get(&env, &DataKey::Resolver)?;
        env.storage().instance().set(&DataKey::Resolver, &pending);
        env.storage().instance().remove(&DataKey::PendingResolver);
        ResolverChanged { version: EVENT_VERSION, old, new: pending }.publish(&env);
        Ok(())
    }

    pub fn market_resolver(env: Env, market_id: u64) -> Result<Address, Error> {
        Self::market_resolver_of(&env, market_id)
    }

    pub fn snapshot_legacy_resolver(env: Env, market_id: u64) -> Result<Address, Error> {
        let market = Self::load_market(&env, market_id)?;
        if market.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        let resolver: Address = env
            .storage()
            .instance()
            .get(&DataKey::Resolver)
            .ok_or(Error::NotInitialized)?;
        Self::save_market_resolver(&env, market_id, &resolver);
        Ok(resolver)
    }

    pub fn propose_market_resolver(
        env: Env,
        market_id: u64,
        new_resolver: Address,
    ) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let market = Self::load_market(&env, market_id)?;
        if market.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        if WiringPeerClient::new(&env, &new_resolver).market_core()
            != env.current_contract_address()
        {
            return Err(Error::InvalidWiring);
        }
        let old = Self::market_resolver_of(&env, market_id)?;
        let now = env.ledger().timestamp();
        let eta = now.saturating_add(MARKET_RESOLVER_DELAY_SECS);
        let expires_at = eta.saturating_add(MARKET_RESOLVER_PROPOSAL_TTL_SECS);
        env.storage().persistent().set(
            &DataKey::PendingMarketResolver(market_id),
            &PendingMarketResolver {
                new_resolver: new_resolver.clone(),
                eta,
                expires_at,
            },
        );
        ttl::bump_persistent(
            &env,
            &DataKey::PendingMarketResolver(market_id),
            ttl::long_lived_target(&env),
        );
        MarketResolverProposed {
            version: EVENT_VERSION,
            market_id,
            old,
            new: new_resolver,
            eta,
        }
        .publish(&env);
        Ok(())
    }

    pub fn accept_market_resolver(env: Env, market_id: u64) -> Result<(), Error> {
        let key = DataKey::PendingMarketResolver(market_id);
        let pending: PendingMarketResolver = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::NoPendingMarketResolver)?;
        let now = env.ledger().timestamp();
        if now < pending.eta {
            return Err(Error::MarketResolverNotReady);
        }
        if now > pending.expires_at {
            return Err(Error::MarketResolverExpired);
        }
        pending.new_resolver.require_auth();

        let market = Self::load_market(&env, market_id)?;
        if market.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        let old = Self::market_resolver_of(&env, market_id)?;
        let stall_deadline = market.close_time.saturating_add(RESOLVER_STALL_SECS);
        if now < stall_deadline {
            old.require_auth();
        }

        Self::save_market_resolver(&env, market_id, &pending.new_resolver);
        env.storage().persistent().remove(&key);
        MarketResolverChanged {
            version: EVENT_VERSION,
            market_id,
            old,
            new: pending.new_resolver,
        }
        .publish(&env);
        Ok(())
    }

    pub fn cancel_market_resolver(env: Env, market_id: u64) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let key = DataKey::PendingMarketResolver(market_id);
        let pending: PendingMarketResolver = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::NoPendingMarketResolver)?;
        env.storage().persistent().remove(&key);
        MarketResolverCancelled {
            version: EVENT_VERSION,
            market_id,
            pending: pending.new_resolver,
        }
        .publish(&env);
        Ok(())
    }

    /// Affects markets created after the call and the legacy fallback in
    /// `sweep_fees`. Markets with a snapshotted `FeeTerms` keep paying their
    /// original recipient.
    pub fn propose_treasury(env: Env, treasury: Address) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::PendingTreasury, &treasury);
        TreasuryProposed { version: EVENT_VERSION, treasury }.publish(&env);
        Ok(())
    }

    pub fn cancel_treasury_proposal(env: Env) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let treasury: Address = env
            .storage()
            .instance()
            .get(&DataKey::PendingTreasury)
            .ok_or(Error::NoPendingWiring)?;
        env.storage().instance().remove(&DataKey::PendingTreasury);
        TreasuryProposalCancelled {
            version: EVENT_VERSION,
            treasury,
        }
        .publish(&env);
        Ok(())
    }

    pub fn accept_treasury(env: Env) -> Result<(), Error> {
        Self::require_admin(&env)?;
        let treasury: Address = env
            .storage()
            .instance()
            .get(&DataKey::PendingTreasury)
            .ok_or(Error::NoPendingWiring)?;
        let peer_core = WiringPeerClient::new(&env, &treasury)
            .try_market_core()
            .map_err(|_| Error::InvalidWiring)?
            .map_err(|_| Error::InvalidWiring)?;
        if peer_core != env.current_contract_address() {
            return Err(Error::InvalidWiring);
        }
        let old: Address = Self::instance_get(&env, &DataKey::Treasury)?;
        env.storage().instance().set(&DataKey::Treasury, &treasury);
        env.storage().instance().remove(&DataKey::PendingTreasury);
        TreasuryChanged { version: EVENT_VERSION, old, new: treasury }.publish(&env);
        Ok(())
    }

    /// Affects markets created after the call; existing markets keep the
    /// split they snapshotted at creation.
    pub fn set_protocol_fee_share_bps(env: Env, share_bps: u32) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if share_bps as i128 > BPS {
            return Err(Error::InvalidFee);
        }
        let old: u32 = Self::instance_get(&env, &DataKey::ProtocolFeeShareBps)?;
        env.storage()
            .instance()
            .set(&DataKey::ProtocolFeeShareBps, &share_bps);
        ProtocolFeeShareChanged {
            version: EVENT_VERSION,
            old,
            new: share_bps,
        }
        .publish(&env);
        Ok(())
    }

    /// Sets the breaker defaults copied into markets created after the call.
    /// `band_bps < max_impact_bps` (both non-zero) is rejected: a single
    /// trade that is allowed by the impact cap could then never fit inside
    /// the band, locking trading.
    pub fn set_default_breaker(env: Env, breaker: BreakerConfig) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if breaker.max_impact_bps as i128 > BPS || breaker.band_bps as i128 > BPS {
            return Err(Error::InvalidAmount);
        }
        if breaker.max_impact_bps > 0
            && breaker.band_bps > 0
            && breaker.band_bps < breaker.max_impact_bps
        {
            return Err(Error::InvalidAmount);
        }
        env.storage()
            .instance()
            .set(&DataKey::DefaultBreaker, &breaker);
        DefaultBreakerSet {
            version: EVENT_VERSION,
            max_impact_bps: breaker.max_impact_bps,
            band_bps: breaker.band_bps,
        }
        .publish(&env);
        Ok(())
    }

    /// Sets the V2 breaker defaults copied into markets created after the
    /// call (issue #373): same bps validation as `set_default_breaker`,
    /// plus bounds on the anchor itself. A `Twap` window must be between
    /// 60 seconds and 24 hours (long enough to be a real average, short
    /// enough to stay responsive), and `min_twap_obs` must not exceed the
    /// ring's own capacity.
    pub fn set_default_breaker_v2(env: Env, breaker: BreakerConfigV2) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if breaker.max_impact_bps as i128 > BPS || breaker.band_bps as i128 > BPS {
            return Err(Error::InvalidAmount);
        }
        if breaker.max_impact_bps > 0
            && breaker.band_bps > 0
            && breaker.band_bps < breaker.max_impact_bps
        {
            return Err(Error::InvalidAmount);
        }
        if breaker.min_twap_obs > MAX_CARDINALITY {
            return Err(Error::InvalidAmount);
        }
        if let BandAnchor::Twap(window) = breaker.anchor {
            if !(60..=24 * 3_600).contains(&window) {
                return Err(Error::InvalidAmount);
            }
        }
        env.storage()
            .instance()
            .set(&DataKey::DefaultBreakerV2, &breaker);
        DefaultBreakerV2Set {
            version: EVENT_VERSION,
            breaker,
        }
        .publish(&env);
        Ok(())
    }

    /// Sets the `OracleStateV2::bucket_secs` snapshotted into markets
    /// created after the call (issue #374). Must be within [5, 3600]
    /// seconds: long enough that busy trading cannot cycle through the
    /// whole ring in minutes, short enough to stay a meaningful recent
    /// history.
    pub fn set_default_oracle_bucket(env: Env, secs: u32) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if !(MIN_BUCKET_SECS..=MAX_BUCKET_SECS).contains(&secs) {
            return Err(Error::InvalidAmount);
        }
        let old_secs: u32 = env
            .storage()
            .instance()
            .get(&DataKey::DefaultOracleBucket)
            .unwrap_or(DEFAULT_BUCKET_SECS);
        env.storage()
            .instance()
            .set(&DataKey::DefaultOracleBucket, &secs);
        DefaultOracleBucketSet {
            version: EVENT_VERSION,
            old_secs,
            new_secs: secs,
        }
        .publish(&env);
        Ok(())
    }

    /// Affects markets created after the call; existing markets keep the
    /// horizon snapshotted at their creation. Must be within
    /// [180 days, 1825 days].
    pub fn set_default_redeem_horizon(env: Env, secs: u64) -> Result<(), Error> {
        Self::require_admin(&env)?;
        if !(MIN_REDEEM_HORIZON_SECS..=MAX_REDEEM_HORIZON_SECS).contains(&secs) {
            return Err(Error::InvalidAmount);
        }
        let old_secs: u64 = env
            .storage()
            .instance()
            .get(&DataKey::DefaultRedeemHorizon)
            .unwrap_or(DEFAULT_REDEEM_HORIZON_SECS);
        env.storage()
            .instance()
            .set(&DataKey::DefaultRedeemHorizon, &secs);
        DefaultRedeemHorizonSet {
            version: EVENT_VERSION,
            old_secs,
            new_secs: secs,
        }
        .publish(&env);
        Ok(())
    }

    /// Sets the LP-expiry policy snapshotted into markets created after the
    /// call (issue #372). Existing markets keep whichever policy they were
    /// created with (or the legacy fallback documented on `SweepTerms`, for
    /// markets created before this entry existed).
    pub fn set_default_lp_expiry(env: Env, policy: LpExpiryPolicy) -> Result<(), Error> {
        Self::require_admin(&env)?;
        env.storage()
            .instance()
            .set(&DataKey::DefaultLpExpiry, &policy);
        DefaultLpExpirySet {
            version: EVENT_VERSION,
            policy,
        }
        .publish(&env);
        Ok(())
    }

    // ----- market lifecycle -----------------------------------------------

    /// Creates a market and seeds the pool. `creator` becomes the sole LP.
    /// `initial_yes_bps` in [100, 9900] sets the opening YES probability;
    /// the creator receives the leftover shares of the likelier outcome.
    ///
    /// The void refund policy is the default [`VoidPolicy::HalfPerShare`];
    /// see [`MarketCore::create_market_with_policy`] to choose another one.
    /// This entrypoint's behaviour and signature are unchanged, and it writes
    /// no policy entry at all, so markets created through it are stored
    /// bit-for-bit as before this change.
    #[allow(clippy::too_many_arguments)]
    pub fn create_market(
        env: Env,
        creator: Address,
        question_hash: BytesN<32>,
        resolution_hash: BytesN<32>,
        meta_uri: String,
        category: Category,
        close_time: u64,
        seed_amount: i128,
        initial_yes_bps: u32,
    ) -> Result<u64, Error> {
        Self::create_market_with_policy(
            env,
            creator,
            question_hash,
            resolution_hash,
            meta_uri,
            category,
            close_time,
            seed_amount,
            initial_yes_bps,
            VoidPolicy::HalfPerShare,
        )
    }

    /// `create_market` plus the [`VoidPolicy`] the creator commits to for the
    /// life of the market (issue #21).
    ///
    /// A **new entrypoint** rather than a trailing parameter on `create_market`
    /// (which the issue also allows): `create_market`'s signature is part of
    /// the interface that resolver, treasury and router decode from their
    /// vendored copies of this contract's wasm, and those blobs are pinned by
    /// sha256 and cannot be rebuilt here. Adding a parameter would change the
    /// exported spec and every client's call site; adding an entrypoint changes
    /// neither. Consequence: `treasury::agent_create_market` keeps creating
    /// `HalfPerShare` markets until somebody with stellar-cli 27.1.0 refreshes
    /// the vendored blob — an adoption limit, not a bug.
    #[allow(clippy::too_many_arguments)]
    pub fn create_market_with_policy(
        env: Env,
        creator: Address,
        question_hash: BytesN<32>,
        resolution_hash: BytesN<32>,
        meta_uri: String,
        category: Category,
        close_time: u64,
        seed_amount: i128,
        initial_yes_bps: u32,
        void_policy: VoidPolicy,
    ) -> Result<u64, Error> {
        Self::assert_not_paused(&env)?;
        creator.require_auth();

        if close_time <= env.ledger().timestamp() {
            return Err(Error::InvalidCloseTime);
        }
        if meta_uri.len() > MAX_META_URI_LEN {
            return Err(Error::MetaUriTooLong);
        }
        if !(MIN_SEED..=MAX_SETS).contains(&seed_amount) {
            return Err(Error::InvalidAmount);
        }
        if !(math::MIN_PROB_BPS..=math::MAX_PROB_BPS).contains(&initial_yes_bps) {
            return Err(Error::InvalidProbability);
        }
        let seed = math::seed_reserves(seed_amount, initial_yes_bps)?;
        Self::pull_collateral(&env, &creator, seed_amount)?;

        let s = env.storage().instance();
        let id: u64 = s.get(&DataKey::NextId).ok_or(Error::NotInitialized)?;
        s.set(&DataKey::NextId, &(id + 1));
        let fee_bps: u32 = s
            .get(&DataKey::DefaultFeeBps)
            .ok_or(Error::NotInitialized)?;
        let horizon_secs: u64 = s
            .get(&DataKey::DefaultRedeemHorizon)
            .ok_or(Error::NotInitialized)?;
        let protocol_share_bps: u32 = s
            .get(&DataKey::ProtocolFeeShareBps)
            .ok_or(Error::NotInitialized)?;
        let treasury: Address = s.get(&DataKey::Treasury).ok_or(Error::NotInitialized)?;
        let resolver: Address = s.get(&DataKey::Resolver).ok_or(Error::NotInitialized)?;
        let breaker: Option<BreakerConfig> = s.get(&DataKey::DefaultBreaker);
        let breaker_v2: Option<BreakerConfigV2> = s.get(&DataKey::DefaultBreakerV2);
        let lp_expiry: LpExpiryPolicy = s
            .get(&DataKey::DefaultLpExpiry)
            .unwrap_or(LpExpiryPolicy::PayLp);
        let bucket_secs: u32 = s
            .get(&DataKey::DefaultOracleBucket)
            .unwrap_or(DEFAULT_BUCKET_SECS);

        let market = Market {
            creator: creator.clone(),
            question_hash,
            resolution_hash,
            meta_uri,
            category,
            close_time,
            fee_bps,
            status: MarketStatus::Open,
            reserve_yes: seed.reserve_yes,
            reserve_no: seed.reserve_no,
            sets_minted: seed_amount,
            fees_accrued: 0,
            lp_claimed: false,
        };
        Self::save_market(&env, id, &market);
        // Directory writes live in the effects section (after auth and all
        // validation): open + category append, then the creator's seed
        // position into the holder directory. The id is brand new, so the
        // creator's previous position is definitionally empty.
        Self::open_add(&env, id);
        Self::category_add(&env, category, id);
        Self::save_fee_terms(
            &env,
            id,
            &FeeTerms {
                recipient: treasury.clone(),
                protocol_share_bps,
            },
        );
        Self::save_sweep_terms(
            &env,
            id,
            &SweepTerms {
                residual_recipient: treasury,
                lp_expiry,
            },
        );
        Self::save_market_resolver(&env, id, &resolver);
        if let Some(b) = breaker {
            Self::save_breaker(&env, id, &b);
        }
        if let Some(b) = breaker_v2 {
            Self::save_breaker_v2(&env, id, &b);
        }
        if seed.creator_yes > 0 || seed.creator_no > 0 {
            Self::save_position(
                &env,
                id,
                &creator,
                &Position {
                    yes: seed.creator_yes,
                    no: seed.creator_no,
                },
                ttl::TtlClass::MarketOpen {
                    close_time: market.close_time,
                },
            );
        }
        // #21: only a CostBasis market gets the sidecar entries. For
        // HalfPerShare this block is skipped entirely, so no `VoidPolicy`,
        // `CostBasis` or `BasisTotal` key is ever written.
        if void_policy == VoidPolicy::CostBasis {
            Self::save_void_policy(&env, id, &void_policy);
            // The creator paid `seed_amount` into the pool and received no
            // collateral back, so its basis is the whole seed — the same
            // "net collateral paid" rule used for `buy`. With it
            // `Σ basis_h == sets_minted` right after creation, i.e. the LP's
            // implicit residual basis (`sets_minted − Σ basis_h`) is 0.
            Self::add_basis(&env, id, &creator, seed_amount, false)?;
        }

        // The creator's seed shares count as *user* outstanding, not pool.
        let settle = SettleState {
            outstanding_yes: seed.creator_yes,
            outstanding_no: seed.creator_no,
            finalized_at: 0,
            horizon_secs,
            paid_out: 0,
            closed: false,
        };
        Self::debug_assert_share_invariant(&market, &settle);
        Self::save_settle(&env, id, &settle, &market);

        // TWAP accumulator: cumulative 0 at creation; the seeded price holds
        // from here until the first trade (slot 0 is the creation point).
        // New markets start directly on `OracleStateV2` (issue #374); only
        // markets created before it existed carry the legacy `OracleState`.
        let now = env.ledger().timestamp();
        let oracle = OracleStateV2 {
            price_cumulative: 0,
            last_ts: now,
            last_price_bps: math::price_yes_bps(market.reserve_yes, market.reserve_no)? as u32,
            obs_index: 0,
            obs_count: 1,
            cardinality: ORACLE_RING,
            cardinality_next: ORACLE_RING,
            bucket_secs,
        };
        Self::save_oracle_v2(&env, id, &oracle, market.close_time);
        Self::save_obs(
            &env,
            id,
            0,
            &Observation {
                ts: now,
                cumulative: 0,
            },
            market.close_time,
        );

        MarketCreated {
            version: EVENT_VERSION,
            market_id: id,
            creator,
            category,
            close_time,
            seed_amount,
            initial_yes_bps,
        }
        .publish(&env);
        if void_policy == VoidPolicy::CostBasis {
            VoidPolicyChosen {
                market_id: id,
                policy: void_policy,
            }
            .publish(&env);
        }
        Ok(id)
    }

    // ----- trading --------------------------------------------------------

    /// Spend `collateral_in` to buy `outcome` shares. Returns shares received.
    /// Reverts if fewer than `min_shares_out` would be received.
    ///
    /// Legacy entrypoint: no deadline and no limit price, so a signed bound
    /// can execute at any later time. Prefer `buy_v2`.
    pub fn buy(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_in: i128,
        min_shares_out: i128,
    ) -> Result<i128, Error> {
        Self::do_buy(
            env,
            trader,
            market_id,
            outcome,
            collateral_in,
            min_shares_out,
            None,
        )
    }

    /// `buy` plus a deadline (`env.ledger().timestamp()` seconds — network
    /// time, not the client clock) and an average-price limit
    /// (`limit_price_bps` per share, 1.0 = BPS; 0 = no limit).
    ///
    /// The average price includes the fee (`fee` is part of `collateral_in`)
    /// and, for a NO buy, is compared against the NO price. Because the
    /// deadline check runs before `require_auth`, an expired transaction
    /// fails cheaply. A limit above BPS can never pass for a buy and is
    /// rejected as invalid.
    #[allow(clippy::too_many_arguments)]
    pub fn buy_v2(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_in: i128,
        min_shares_out: i128,
        limit_price_bps: u32,
        deadline: u64,
    ) -> Result<i128, Error> {
        if env.ledger().timestamp() > deadline {
            return Err(Error::DeadlineExpired);
        }
        Self::do_buy(
            env,
            trader,
            market_id,
            outcome,
            collateral_in,
            min_shares_out,
            if limit_price_bps == 0 {
                None
            } else {
                Some(limit_price_bps)
            },
        )
    }

    /// Shared implementation of `buy` / `buy_v2` (single copy of the
    /// breaker, effect and interaction logic).
    #[allow(clippy::too_many_arguments)]
    fn do_buy(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_in: i128,
        min_shares_out: i128,
        limit_price_bps: Option<u32>,
    ) -> Result<i128, Error> {
        Self::assert_not_paused(&env)?;
        if let Some(limit) = limit_price_bps {
            if limit as i128 > BPS {
                return Err(Error::InvalidAmount);
            }
        }
        trader.require_auth();
        let mut m = Self::load_market(&env, market_id)?;
        Self::assert_tradable(&env, market_id, &m)?;
        let mut m = Self::load_hot(&env, market_id)?;
        Self::assert_tradable(&env, &m)?;
        // TWAP: fold the pre-trade price over the elapsed interval before
        // reserves move; `last_price_bps` is refreshed from the post-trade
        // reserves below and the state is persisted once (issue #11).
        let mut oracle = Self::load_oracle_opt(&env, market_id, m.close_time);
        if let Some(st) = oracle.as_mut() {
            Self::accumulate(&env, market_id, &m, st)?;
        }

        let (r_bought, r_other) = Self::reserves_for(&m, outcome);
        let q = math::calc_buy(r_bought, r_other, collateral_in, m.fee_bps)?;
        if q.shares_out < min_shares_out {
            return Err(Error::SlippageExceeded);
        }
        if let Some(limit) = limit_price_bps {
            if !math::buy_within_limit(collateral_in, q.shares_out, limit)? {
                return Err(Error::LimitPriceExceeded);
            }
        }
        Self::check_breakers(
            &env,
            market_id,
            &m,
            outcome,
            q.new_reserve_bought,
            q.new_reserve_other,
        )?;
        let new_sets = m.sets_minted.checked_add(q.net).ok_or(Error::Overflow)?;
        if new_sets > MAX_SETS {
            return Err(Error::MarketTooLarge);
        }

        // interaction: pull collateral before mutating state so an aborted transfer leaves storage clean
        Self::pull_collateral(&env, &trader, collateral_in)?;

        // effects
        Self::set_reserves(&mut m, outcome, q.new_reserve_bought, q.new_reserve_other);
        m.sets_minted = new_sets;
        let protocol_fee = Self::accrue_fees(&env, market_id, q.fee)?;
        m.fees_accrued = m
            .fees_accrued
            .checked_add(protocol_fee)
            .ok_or(Error::Overflow)?;
        let open_class = ttl::TtlClass::MarketOpen {
            close_time: m.close_time,
        };
        let mut pos = Self::load_position(&env, market_id, &trader, open_class);
        match outcome {
            Outcome::Yes => pos.yes += q.shares_out,
            Outcome::No => pos.no += q.shares_out,
        }
        Self::save_position(&env, market_id, &trader, &pos, open_class);
        // #21: `q.net` is the collateral that minted complete sets, i.e. what
        // left the trader's pocket into `sets_minted` (the fee went to the
        // protocol and is never refunded, so it is excluded by design).
        Self::add_basis(&env, market_id, &trader, q.net, false)?;
        // #22: one extra persistent write per accepted trade, always to the same
        // key, so the cost is a fixed 8-byte entry per market and never growth.
        Self::save_last_trade(&env, market_id);
        Self::save_market(&env, market_id, &m);
        if let Some(mut st) = oracle {
            st.last_price_bps = math::price_yes_bps(m.reserve_yes, m.reserve_no)? as u32;
            Self::save_oracle_v2(&env, market_id, &st, m.close_time);
        }
        // Legacy markets (no `Settle` entry) predate this bookkeeping.
        if let Some(mut settle) = Self::load_settle_opt(&env, market_id, &m) {
            match outcome {
                Outcome::Yes => {
                    settle.outstanding_yes = settle
                        .outstanding_yes
                        .checked_add(q.shares_out)
                        .ok_or(Error::Overflow)?
                }
                Outcome::No => {
                    settle.outstanding_no = settle
                        .outstanding_no
                        .checked_add(q.shares_out)
                        .ok_or(Error::Overflow)?
                }
            }
            Self::debug_assert_share_invariant(&m, &settle);
            Self::save_settle(&env, market_id, &settle, &m);
        }

        // interaction

        Trade {
            version: EVENT_VERSION,
            market_id,
            trader,
            outcome,
            is_buy: true,
            collateral: collateral_in,
            shares: q.shares_out,
            fee: q.fee,
            reserve_yes: m.reserve_yes,
            reserve_no: m.reserve_no,
        }
        .publish(&env);
        Ok(q.shares_out)
    }

    /// Receive exactly `collateral_out` by selling `outcome` shares. Returns
    /// shares sold. Reverts if more than `max_shares_in` would be needed.
    /// Clients turn "sell N shares" into `collateral_out` off-chain
    /// (see `math::calc_sell` docs) and add a slippage margin to `max_shares_in`.
    ///
    /// Legacy entrypoint: no deadline and no limit price. Prefer `sell_v2`.
    pub fn sell(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_out: i128,
        max_shares_in: i128,
    ) -> Result<i128, Error> {
        Self::do_sell(
            env,
            trader,
            market_id,
            outcome,
            collateral_out,
            max_shares_in,
            None,
        )
    }

    /// `sell` plus a deadline (ledger timestamp, seconds) and a minimum
    /// average execution price (`limit_price_bps` per share, 1.0 = BPS).
    ///
    /// A zero limit is trivially satisfied for sells — unlike buys, where 0
    /// means "no limit" — and a limit above BPS can never pass, so neither
    /// needs a special case. The average includes the fee, which the trader
    /// pays out of the gross.
    #[allow(clippy::too_many_arguments)]
    pub fn sell_v2(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_out: i128,
        max_shares_in: i128,
        limit_price_bps: u32,
        deadline: u64,
    ) -> Result<i128, Error> {
        if env.ledger().timestamp() > deadline {
            return Err(Error::DeadlineExpired);
        }
        Self::do_sell(
            env,
            trader,
            market_id,
            outcome,
            collateral_out,
            max_shares_in,
            if limit_price_bps == 0 {
                None
            } else {
                Some(limit_price_bps)
            },
        )
    }

    /// Shared implementation of `sell` / `sell_v2`.
    #[allow(clippy::too_many_arguments)]
    fn do_sell(
        env: Env,
        trader: Address,
        market_id: u64,
        outcome: Outcome,
        collateral_out: i128,
        max_shares_in: i128,
        limit_price_bps: Option<u32>,
    ) -> Result<i128, Error> {
        Self::assert_not_paused(&env)?;
        trader.require_auth();
        let mut m = Self::load_market(&env, market_id)?;
        Self::assert_tradable(&env, market_id, &m)?;
        let mut m = Self::load_hot(&env, market_id)?;
        Self::assert_tradable(&env, &m)?;
        // TWAP: same rule as `buy` — fold the pre-trade price in first, then
        // refresh `last_price_bps` from the post-trade reserves below.
        let mut oracle = Self::load_oracle_opt(&env, market_id, m.close_time);
        if let Some(st) = oracle.as_mut() {
            Self::accumulate(&env, market_id, &m, st)?;
        }

        let (r_sold, r_other) = Self::reserves_for(&m, outcome);
        let q = math::calc_sell(r_sold, r_other, collateral_out, m.fee_bps)?;
        if q.shares_in > max_shares_in {
            return Err(Error::SlippageExceeded);
        }
        if let Some(limit) = limit_price_bps {
            if !math::sell_within_limit(collateral_out, q.shares_in, limit)? {
                return Err(Error::LimitPriceExceeded);
            }
        }
        Self::check_breakers(
            &env,
            market_id,
            &m,
            outcome,
            q.new_reserve_sold,
            q.new_reserve_other,
        )?;

        let open_class = ttl::TtlClass::MarketOpen {
            close_time: m.close_time,
        };
        let mut pos = Self::load_position(&env, market_id, &trader, open_class);
        let held = match outcome {
            Outcome::Yes => pos.yes,
            Outcome::No => pos.no,
        };
        if held < q.shares_in {
            return Err(Error::InsufficientShares);
        }

        // effects
        match outcome {
            Outcome::Yes => pos.yes -= q.shares_in,
            Outcome::No => pos.no -= q.shares_in,
        }
        let emptied = pos.yes == 0 && pos.no == 0;
        Self::save_position(&env, market_id, &trader, &pos, open_class);
        // #21: reduce the basis by `q.gross` — the collateral that left
        // `sets_minted` — and *not* proportionally to the shares sold, which
        // is what keeps `Σ basis_h + basis_LP == sets_minted` exact. A holder
        // who sells more than they paid in ends with a negative basis (they
        // already took their refund out of the pool); the entry goes with the
        // position once it empties, and its unrecovered positive part, if any,
        // becomes the LP's residual.
        Self::add_basis(&env, market_id, &trader, -q.gross, emptied)?;
        // #22: see the note in `do_buy`.
        Self::save_last_trade(&env, market_id);
        Self::set_reserves(&mut m, outcome, q.new_reserve_sold, q.new_reserve_other);
        m.sets_minted = m.sets_minted.checked_sub(q.gross).ok_or(Error::Overflow)?;
        let protocol_fee = Self::accrue_fees(&env, market_id, q.fee)?;
        m.fees_accrued = m
            .fees_accrued
            .checked_add(protocol_fee)
            .ok_or(Error::Overflow)?;
        Self::save_hot(&env, market_id, &m);
        if let Some(mut st) = oracle {
            st.last_price_bps = math::price_yes_bps(m.reserve_yes, m.reserve_no)? as u32;
            Self::save_oracle_v2(&env, market_id, &st, m.close_time);
        }
        if let Some(mut settle) = Self::load_settle_opt(&env, market_id, &m) {
            match outcome {
                Outcome::Yes => {
                    settle.outstanding_yes = settle
                        .outstanding_yes
                        .checked_sub(q.shares_in)
                        .ok_or(Error::Overflow)?
                }
                Outcome::No => {
                    settle.outstanding_no = settle
                        .outstanding_no
                        .checked_sub(q.shares_in)
                        .ok_or(Error::Overflow)?
                }
            }
            Self::debug_assert_share_invariant(&m, &settle);
            Self::save_settle(&env, market_id, &settle, &m);
        }

        // interaction
        Self::token(&env)?.transfer(&env.current_contract_address(), &trader, &collateral_out);

        Trade {
            version: EVENT_VERSION,
            market_id,
            trader,
            outcome,
            is_buy: false,
            collateral: collateral_out,
            shares: q.shares_in,
            fee: q.fee,
            reserve_yes: m.reserve_yes,
            reserve_no: m.reserve_no,
        }
        .publish(&env);
        Ok(q.shares_in)
    }

    // ----- resolution -----------------------------------------------------
    // Only the configured resolver contract may call these. When the resolver
    // contract is the direct caller, `require_auth` on its address passes.

    /// Brings the end of trading forward to `effective_at` (issue #22).
    ///
    /// A "Will X happen by D?" question can be settled by the world long before
    /// `D`; until now the pool stayed open and anyone faster than the repricing
    /// crowd bought the already-known outcome at a stale price, with the loss
    /// landing on the LP. `halt_trading` closes that window: from the moment it
    /// is called, `assert_tradable`, `resolve` and the resolver's attestation
    /// gate all read `effective_close = min(close_time, effective_at)`.
    ///
    /// Rules, in order:
    /// - resolver-only, exactly like `resolve` / `void_market`;
    /// - the market must still be `Open` (a resolved or void market has nothing
    ///   to halt, and `finalize_early_close` reaching a market that was voided
    ///   mid-dispute fails here rather than half-applying a halt);
    /// - one halt per market — a halt is permanent, there is no lift entrypoint,
    ///   which is what makes "the halt is final" trivially true on-chain;
    /// - `effective_at <= close_time` (a halt may only move the close earlier)
    ///   and `effective_at <= now` (a halt records a fact, it cannot schedule
    ///   one), plus `effective_at >= now - MAX_BACKDATE_SECS`.
    ///
    /// Because the halt only *records* a past instant, trades that landed
    /// between `effective_at` and this transaction still happened. The chosen
    /// policy is **accept and disclose**: they are not reverted, and the event
    /// publishes the window so the backend can flag them. Rationale and the
    /// rejected alternative are in `docs/adr/0001-resolution-commitment.md`.
    pub fn halt_trading(env: Env, market_id: u64, effective_at: u64) -> Result<(), Error> {
        Self::require_market_resolver(&env, market_id)?;
        let m = Self::load_market(&env, market_id)?;
        if m.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        if Self::load_early_close(&env, market_id).is_some() {
            return Err(Error::AlreadyHalted);
        }
        if effective_at > m.close_time {
            return Err(Error::InvalidCloseTime);
        }
        let now = env.ledger().timestamp();
        if effective_at > now {
            return Err(Error::InvalidCloseTime);
        }
        if effective_at < now.saturating_sub(MAX_BACKDATE_SECS) {
            return Err(Error::HaltTooOld);
        }
        Self::save_early_close(&env, market_id, effective_at);
        TradingHalted {
            market_id,
            effective_at,
            halted_at: now,
            close_time: m.close_time,
            last_trade_at: Self::load_last_trade(&env, market_id),
        }
        .publish(&env);
        Ok(())
    }

    pub fn resolve(env: Env, market_id: u64, outcome: Outcome) -> Result<(), Error> {
        Self::require_market_resolver(&env, market_id)?;
        let mut m = Self::load_hot(&env, market_id)?;
        if m.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        // Issue #22: an early halt is final the instant it is written (it can
        // only come from the resolver, and there is no way to lift it), so the
        // effective close is the only gate. With no halt recorded this is the
        // original `m.close_time` comparison, byte for byte.
        if env.ledger().timestamp() < Self::effective_close(&env, market_id, &m) {
            return Err(Error::NotClosedYet);
        }
        m.status = MarketStatus::Resolved(outcome);
        // `mark_finalized` first, so it is the one that learns the
        // redemption deadline; `save_market` then computes the `Market`
        // entry's own TTL from that already-finalized `Settle` (issue
        // #371). The reverse order would bump `Market` once toward the
        // (still stale) `LongLived` fallback and then skip the correct
        // `MarketSettling` bump, since `extend_ttl` only re-extends below
        // half of the *new* target and the first bump already cleared it.
        Self::mark_finalized(&env, market_id, &m);
        Self::save_market(&env, market_id, &m);
        Self::open_remove(&env, market_id);
        MarketResolved {
            version: EVENT_VERSION,
            market_id,
            outcome: Some(outcome),
        }
        .publish(&env);
        Ok(())
    }

    /// Invalid or unresolvable market. Allowed any time before finality.
    ///
    /// For a `CostBasis` market (issue #21) this is also the moment the refund
    /// pot is frozen: `void_market` snapshots `sets_minted` and the positive
    /// basis total, and every later `redeem` / `claim_pool_remainder` pays from
    /// that snapshot only. A `HalfPerShare` market writes nothing here.
    pub fn void_market(env: Env, market_id: u64) -> Result<(), Error> {
        Self::require_market_resolver(&env, market_id)?;
        let mut m = Self::load_hot(&env, market_id)?;
        if m.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        m.status = MarketStatus::Void;
        Self::mark_finalized(&env, market_id, &m);
        Self::save_market(&env, market_id, &m);
        Self::open_remove(&env, market_id);
        if Self::load_void_policy(&env, market_id) == VoidPolicy::CostBasis {
            let snapshot = VoidSnapshot {
                pot: m.sets_minted,
                basis_total: Self::load_basis_total(&env, market_id),
            };
            Self::save_void_snapshot(&env, market_id, &snapshot);
            CostBasisVoidSnapshotted {
                market_id,
                pot: snapshot.pot,
                basis_total: snapshot.basis_total,
            }
            .publish(&env);
        }
        MarketResolved {
            version: EVENT_VERSION,
            market_id,
            outcome: None,
        }
        .publish(&env);
        Ok(())
    }

    // ----- settlement -----------------------------------------------------

    /// Pays out `holder`'s position for a final market and clears it.
    /// Losing positions clear with a payout of 0.
    ///
    /// Under the `CostBasis` void policy (issue #21) the payout is the holder's
    /// share of the frozen refund pot instead of `settle_value`; a resolved
    /// market ignores the policy entirely, and so does a `HalfPerShare` one.
    pub fn redeem(env: Env, holder: Address, market_id: u64) -> Result<i128, Error> {
        holder.require_auth();
        let m = Self::load_market(&env, market_id)?;
        let kind = Self::settlement(m.status)?;
        let settle = Self::load_settle_opt(&env, market_id, &m);
        if settle.as_ref().is_some_and(|s| s.closed) {
            return Err(Error::RedemptionClosed);
        }
        let class = Self::ttl_class_for(&m, settle.as_ref());
        let pos = Self::load_position(&env, market_id, &holder, class);
        if pos.yes == 0 && pos.no == 0 {
            return Err(Error::NothingToRedeem);
        }
        // Pure settlement arithmetic (math::apply_redeem, proved in
        // math_proofs.rs): both sides decrement even when only one pays, so
        // a losing-side redemption still clears its outstanding shares.
        let mut ledger = Self::settle_ledger(&m, settle.as_ref(), 0);
        let payout = match (kind, Self::load_void_policy(&env, market_id)) {
            (Settlement::Void, VoidPolicy::CostBasis) => {
                let payout = match Self::load_void_snapshot_opt(&env, market_id) {
                    Some(snapshot) => math::cost_basis_refund(
                        Self::load_basis(&env, market_id, &holder),
                        snapshot.pot,
                        snapshot.basis_total,
                    )?,
                    None => math::settle_value(kind, pos.yes, pos.no)?,
                };
                if ledger.tracked {
                    ledger.outstanding_yes = ledger
                        .outstanding_yes
                        .checked_sub(pos.yes)
                        .ok_or(Error::Overflow)?;
                    ledger.outstanding_no = ledger
                        .outstanding_no
                        .checked_sub(pos.no)
                        .ok_or(Error::Overflow)?;
                    ledger.paid_out = ledger.paid_out.checked_add(payout).ok_or(Error::Overflow)?;
                }
                payout
            }
            _ => math::apply_redeem(&mut ledger, kind, pos.yes, pos.no)?,
        };

        if payout > 0 {
            Self::token(&env)?.transfer(&env.current_contract_address(), &holder, &payout);
        }
        Self::save_position(&env, market_id, &holder, &Position { yes: 0, no: 0 }, class);
        Self::clear_basis(&env, market_id, &holder)?;
        if let Some(mut settle) = settle {
            Self::write_settle_ledger(&mut settle, &ledger);
            Self::save_settle(&env, market_id, &settle, &m);
        }
        Redeemed {
            version: EVENT_VERSION,
            market_id,
            holder,
            payout,
        }
        .publish(&env);
        Ok(payout)
    }

    /// Creator (the LP) withdraws whatever the pool still holds once final,
    /// plus any unclaimed LP fees. Returns the total paid out.
    ///
    /// Under the `CostBasis` void policy (issue #21) the LP takes the snapshot
    /// residual `pot − min(basis_total, pot)` and never a live read of what
    /// holders have already redeemed: the amount is fixed at void time, so
    /// claiming before anybody else redeems cannot take their refunds, and
    /// claiming last cannot take more either. Together with the floored holder
    /// refunds this bounds the total void payout by `pot == sets_minted`.
    pub fn claim_pool_remainder(env: Env, market_id: u64) -> Result<i128, Error> {
        let mut m = Self::load_hot(&env, market_id)?;
        m.creator.require_auth();
        let kind = Self::settlement(m.status)?;
        let settle = Self::load_settle_opt(&env, market_id, &m);
        if settle.as_ref().is_some_and(|s| s.closed) {
            return Err(Error::RedemptionClosed);
        }
        if m.lp_claimed {
            return Err(Error::AlreadyClaimed);
        }
        // Pool value goes to `paid_out`; the LP-fee part does not, because
        // LP fees were never part of `sets_minted` (math::apply_pool_claim).
        let lp_fees = Self::load_lp_fees(&env, market_id);
        let mut ledger = Self::settle_ledger(&m, settle.as_ref(), lp_fees);
        let mut payout = math::apply_pool_claim(&mut ledger, kind)?;
        if kind == Settlement::Void
            && Self::load_void_policy(&env, market_id) == VoidPolicy::CostBasis
        {
            let pool_value = match Self::load_void_snapshot_opt(&env, market_id) {
                Some(snapshot) => math::cost_basis_lp_residual(snapshot.pot, snapshot.basis_total)?,
                None => math::settle_value(kind, m.reserve_yes, m.reserve_no)?,
            };
            let legacy = math::settle_value(kind, m.reserve_yes, m.reserve_no)?;
            let delta = pool_value.checked_sub(legacy).ok_or(Error::Overflow)?;
            ledger.paid_out = ledger.paid_out.checked_add(delta).ok_or(Error::Overflow)?;
            payout = payout.checked_add(delta).ok_or(Error::Overflow)?;
        }
        Self::save_lp_fees(&env, market_id, ledger.lp_fees);
        Self::write_market_ledger(&mut m, &ledger);
        let creator = m.creator.clone();
        Self::save_market(&env, market_id, &m);
        if let Some(mut settle) = settle {
            Self::write_settle_ledger(&mut settle, &ledger);
            Self::save_settle(&env, market_id, &settle, &m);
        }
        if payout > 0 {
            Self::token(&env)?.transfer(&env.current_contract_address(), &creator, &payout);
        }
        PoolRemainderClaimed {
            market_id,
            creator: creator.clone(),
            payout,
        }
        .publish(&env);
        PoolRemainderClaimedV1 {
            version: EVENT_VERSION,
            market_id,
            creator,
            payout,
        }
        .publish(&env);
        Ok(payout)
    }

    /// Redeems `holder`'s positions across up to `MAX_BATCH` final markets
    /// with one collateral transfer. `market_ids` must be strictly ascending
    /// (`InvalidAmount` otherwise; empty or over-cap is `BatchTooLarge`) so
    /// the footprint is deterministic and duplicates are impossible.
    ///
    /// Markets that cannot pay do not abort the batch; they come back in
    /// `items` with a `SkipReason`. In particular an archived `Market` entry
    /// is NOT `NotFound` — the transaction fails at footprint time and the
    /// market must be restored first (simulation shows this before
    /// submission). `holder.require_auth()` covers the whole batch: the
    /// signed payload is the `market_ids` vector itself.
    pub fn redeem_many(
        env: Env,
        holder: Address,
        market_ids: Vec<u64>,
    ) -> Result<BatchResult, Error> {
        holder.require_auth();
        Self::validate_batch(&market_ids)?;
        let mut total: i128 = 0;
        let mut items: Vec<BatchItem> = Vec::new(&env);
        for id in market_ids.iter() {
            let key = DataKey::Market(id);
            let m = match Self::load_market(&env, id) {
                Ok(m) => m,
                Err(_) => {
                    items.push_back(Self::batch_skip(id, SkipReason::NotFound));
                    continue;
                }
            };
            let kind = match Self::settlement(m.status) {
                Ok(kind) => kind,
                Err(_) => {
                    items.push_back(Self::batch_skip(id, SkipReason::NotFinal));
                    continue;
                }
            };
            if Self::settle_closed(&env, id) {
                // `finalize_market` swept this market: redemption is over.
                items.push_back(Self::batch_skip(id, SkipReason::NothingToRedeem));
                continue;
            }
            let pos = Self::load_position(
                &env,
                id,
                &holder,
                ttl::TtlClass::MarketOpen {
                    close_time: m.close_time,
                },
            );
            if pos.yes == 0 && pos.no == 0 {
                items.push_back(Self::batch_skip(id, SkipReason::NothingToRedeem));
                continue;
            }
            // Same arithmetic as the single-market path, folded into the
            // batch total (math::batch_redeem_step, proved equal to
            // sequential `redeem`s by proof_batch_equals_sequential).
            let settle = Self::load_settle_opt(&env, id, &m);
            // Lifecycle-aware bump (issue #371): a finalized market with a
            // deadline past the old close-time-relative target must not be
            // bumped by that stale formula, or this `Market` entry could
            // still archive before the deadline despite this touch.
            let class = Self::ttl_class_for(&m, settle.as_ref());
            ttl::bump_persistent(&env, &key, ttl::target(&env, class));
            let mut ledger = Self::settle_ledger(&m, settle.as_ref(), 0);
            let next_total = math::batch_redeem_step(total, &mut ledger, kind, pos.yes, pos.no)?;
            let payout = next_total - total;
            total = next_total;
            Self::save_position(&env, id, &holder, &Position { yes: 0, no: 0 }, class);
            if let Some(mut settle) = settle {
                Self::write_settle_ledger(&mut settle, &ledger);
                Self::save_settle(&env, id, &settle, &m);
            }
            Redeemed {
                version: EVENT_VERSION,
                market_id: id,
                holder: holder.clone(),
                payout,
            }
            .publish(&env);
            items.push_back(BatchItem {
                market_id: id,
                payout,
                status: BatchStatus::Settled,
            });
        }
        if total > 0 {
            Self::token(&env)?.transfer(&env.current_contract_address(), &holder, &total);
        }
        Ok(BatchResult { total, items })
    }

    /// Claims the LP pool remainder for up to `MAX_BATCH` markets the
    /// `creator` owns, with one collateral transfer. Same ordering and skip
    /// semantics as `redeem_many`. A market closed by `finalize_market`
    /// reports `AlreadyClaimed` — the sweep already took the remainder.
    pub fn claim_pool_remainders(
        env: Env,
        creator: Address,
        market_ids: Vec<u64>,
    ) -> Result<BatchResult, Error> {
        creator.require_auth();
        Self::validate_batch(&market_ids)?;
        let mut total: i128 = 0;
        let mut items: Vec<BatchItem> = Vec::new(&env);
        for id in market_ids.iter() {
            let mut m = match Self::load_market(&env, id) {
                Ok(m) => m,
                Err(_) => {
                    items.push_back(Self::batch_skip(id, SkipReason::NotFound));
                    continue;
                }
            };
            if Self::settle_closed(&env, id) {
                items.push_back(Self::batch_skip(id, SkipReason::Closed));
                continue;
            }
            if m.creator != creator {
                items.push_back(Self::batch_skip(id, SkipReason::NotCreator));
                continue;
            }
            let kind = match Self::settlement(m.status) {
                Ok(kind) => kind,
                Err(_) => {
                    items.push_back(Self::batch_skip(id, SkipReason::NotFinal));
                    continue;
                }
            };
            if m.lp_claimed {
                items.push_back(Self::batch_skip(id, SkipReason::AlreadyClaimed));
                continue;
            }
            // Same arithmetic as `claim_pool_remainder` (LP fees are paid
            // but kept out of `paid_out`).
            let settle = Self::load_settle_opt(&env, id, &m);
            let lp_fees = Self::load_lp_fees(&env, id);
            let mut ledger = Self::settle_ledger(&m, settle.as_ref(), lp_fees);
            let payout = math::apply_pool_claim(&mut ledger, kind)?;
            Self::save_lp_fees(&env, id, ledger.lp_fees);
            Self::write_market_ledger(&mut m, &ledger);
            Self::save_market(&env, id, &m);
            if let Some(mut settle) = settle {
                Self::write_settle_ledger(&mut settle, &ledger);
                Self::save_settle(&env, id, &settle, &m);
            }
            total = total.checked_add(payout).ok_or(Error::Overflow)?;
            PoolRemainderClaimed {
                market_id: id,
                creator: creator.clone(),
                payout,
            }
            .publish(&env);
            PoolRemainderClaimedV1 {
                version: EVENT_VERSION,
                market_id: id,
                creator: creator.clone(),
                payout,
            }
            .publish(&env);
            items.push_back(BatchItem {
                market_id: id,
                payout,
                status: BatchStatus::Settled,
            });
        }
        if total > 0 {
            Self::token(&env)?.transfer(&env.current_contract_address(), &creator, &total);
        }
        Ok(BatchResult { total, items })
    }

    /// Permissionless close-out of a final market after its redemption
    /// deadline. Sweeps the market's entire remaining balance — value
    /// reserved for shares never redeemed, an unclaimed LP remainder,
    /// per-holder rounding dust and accrued fees — to the treasury, and
    /// marks the market closed so nothing can ever pay out again.
    ///
    /// The deadline is `redeem_deadline(market_id)` = `finalized_at +
    /// horizon_secs`, the horizon being snapshotted at creation from the
    /// admin default. Anyone who redeems before the deadline is paid the
    /// exact `settle_value` they would have received without this call;
    /// only shares still unredeemed at the deadline are forfeit, and their
    /// value goes to the treasury rather than the LP so the LP cannot
    /// profit from suppressing redemptions.
    ///
    /// Returns the amount swept. The swept total is exactly the market's
    /// contract balance: sets plus fees minus everything already paid out.
    pub fn finalize_market(env: Env, market_id: u64) -> Result<i128, Error> {
        let mut m = Self::load_market(&env, market_id)?;
        let kind = Self::settlement(m.status)?;
        let mut settle = Self::load_settle(&env, market_id, &m)?;
        if settle.closed {
            return Err(Error::RedemptionClosed);
        }
        if env.ledger().timestamp() < settle.finalized_at.saturating_add(settle.horizon_secs) {
            return Err(Error::RedemptionWindowOpen);
        }
        // math::finalize_residual reserves `settle_upper(outstanding)` for
        // the shares still out (exact for Yes/No; for Void the aggregate
        // floor is at least the sum of per-holder floors) plus the unclaimed
        // pool value, and returns the share/pool residual `dust`. Kani proves
        // `0 <= dust <= (H + 1) / 2` (0 for Yes/No) on every reachable
        // ledger, including after the LP claimed a remainder with LP fees.
        // The two fee legs (`fees_accrued`, unclaimed LP fees) live outside
        // `sets_minted` and are only added by math::finalize_sweep.
        let lp_fees = Self::load_lp_fees(&env, market_id);
        let ledger = Self::settle_ledger(&m, Some(&settle), lp_fees);
        let residual = math::finalize_residual(&ledger, kind)?;
        let (unclaimed_user, lp_claim, dust) = residual;
        let protocol_fees = m.fees_accrued;
        let swept = math::finalize_sweep(&ledger, residual, protocol_fees)?;
        // The same three legs `finalize_sweep` added together (issue #372):
        // protocol fees, share/pool residual, and the LP's own parts.
        let residual_amount = dust.checked_add(unclaimed_user).ok_or(Error::Overflow)?;
        let lp_amount = lp_claim.checked_add(lp_fees).ok_or(Error::Overflow)?;
        let (protocol_recipient, residual_recipient, lp_expiry) =
            Self::sweep_destinations(&env, market_id)?;

        m.reserve_yes = 0;
        m.reserve_no = 0;
        m.lp_claimed = true;
        m.fees_accrued = 0;
        settle.outstanding_yes = 0;
        settle.outstanding_no = 0;
        settle.closed = true;
        let creator = m.creator.clone();
        Self::save_market(&env, market_id, &m);
        Self::save_settle(&env, market_id, &settle, &m);
        Self::save_lp_fees(&env, market_id, 0);

        let this = env.current_contract_address();
        let token = Self::token(&env)?;
        if protocol_fees > 0 {
            token.transfer(&this, &protocol_recipient, &protocol_fees);
        }
        if residual_amount > 0 {
            token.transfer(&this, &residual_recipient, &residual_amount);
        }
        let mut lp_recipient = residual_recipient.clone();
        if lp_amount > 0 {
            // `transfer_lp` already rejects handing the role to the
            // contract itself, so `PayLp` with `creator == this` should be
            // unreachable; still fall back rather than risk burning funds.
            let want_creator =
                matches!(lp_expiry, LpExpiryPolicy::PayLp) && creator != this;
            if want_creator {
                lp_recipient = creator;
                // A SAC transfer to a contract address always succeeds; a
                // classic-asset SAC transfer to a `G...` account without a
                // trustline is the one case that can fail. Fall back to the
                // residual recipient rather than bricking finalization.
                if token.try_transfer(&this, &lp_recipient, &lp_amount).is_err() {
                    lp_recipient = residual_recipient.clone();
                    token.transfer(&this, &lp_recipient, &lp_amount);
                }
            } else {
                token.transfer(&this, &lp_recipient, &lp_amount);
            }
        }

        let receipt_key = DataKey::FinalizeReceipt(market_id);
        env.storage().persistent().set(
            &receipt_key,
            &FinalizeReceipt {
                status: m.status.clone(),
                swept,
                protocol_fees,
                protocol_recipient: protocol_recipient.clone(),
                unclaimed_user,
                dust,
                residual_recipient: residual_recipient.clone(),
                lp_claim,
                lp_fees,
                lp_recipient: lp_recipient.clone(),
            },
        );
        ttl::bump_persistent(&env, &receipt_key, ttl::long_lived_target(&env));

        MarketFinalized {
            version: EVENT_VERSION,
            market_id,
            swept,
            unclaimed_user,
            dust,
        }
        .publish(&env);
        MarketFinalizedSplit {
            version: EVENT_VERSION,
            market_id,
            protocol_fees,
            protocol_recipient,
            residual: residual_amount,
            residual_recipient,
            lp_amount,
            lp_recipient,
        }
        .publish(&env);
        Ok(swept)
    }

    /// The creator (the LP) claims their share of accrued trade fees at any
    /// time, including before finality. Returns the amount claimed (0 when
    /// nothing is pending, mirroring `sweep_fees`).
    pub fn claim_lp_fees(env: Env, market_id: u64) -> Result<i128, Error> {
        let m = Self::load_hot(&env, market_id)?;
        m.creator.require_auth();
        let amount = Self::load_lp_fees(&env, market_id);
        if amount <= 0 {
            return Ok(0);
        }
        Self::save_lp_fees(&env, market_id, 0);
        Self::token(&env)?.transfer(&env.current_contract_address(), &m.creator, &amount);
        LpFeesClaimed {
            version: EVENT_VERSION,
            market_id,
            creator: m.creator.clone(),
            amount,
        }
        .publish(&env);
        Ok(amount)
    }

    /// Anyone can move accrued protocol fees to the market's fee recipient.
    ///
    /// Sends to the recipient snapshotted in `FeeTerms` at creation. Markets
    /// created before `FeeTerms` existed have none and keep the legacy
    /// behaviour: the `DataKey::Treasury` of the moment of the sweep.
    pub fn sweep_fees(env: Env, market_id: u64) -> Result<i128, Error> {
        let mut m = Self::load_hot(&env, market_id)?;
        let amount = m.fees_accrued;
        if amount <= 0 {
            return Ok(0);
        }
        m.fees_accrued = 0;
        Self::save_hot(&env, market_id, &m);
        let recipient = match Self::load_fee_terms(&env, market_id) {
            Some(t) => t.recipient,
            None => Self::instance_get(&env, &DataKey::Treasury)?,
        };
        Self::token(&env)?.transfer(&env.current_contract_address(), &recipient, &amount);
        FeesSwept { version: EVENT_VERSION, market_id, amount }.publish(&env);
        FeesSweptTo {
            version: EVENT_VERSION,
            market_id,
            recipient,
            amount,
        }
        .publish(&env);
        Ok(amount)
    }

    // ----- transferability --------------------------------------------------
    // Positions and the single LP role are plain storage entries, so moving
    // them is bookkeeping only: no collateral moves, `k` is untouched, and
    // the invariant `reserve_yes + Σ pos.yes == sets_minted` holds by
    // construction. Transfers are allowed while the market is Open, Paused,
    // or final (including after the redemption deadline, before close-out) —
    // a transfer spends no collateral, so the pause does not apply. Closed
    // markets reject transfers explicitly.

    /// Moves `amount` shares of `outcome` from `from` to `to`.
    pub fn transfer_position(
        env: Env,
        from: Address,
        to: Address,
        market_id: u64,
        outcome: Outcome,
        amount: i128,
    ) -> Result<(), Error> {
        from.require_auth();
        if amount <= 0 || from == to {
            return Err(Error::InvalidAmount);
        }
        if to == env.current_contract_address() {
            // Shares held by the contract itself could never be redeemed
            // (`redeem` requires the holder's auth), so this would burn them.
            return Err(Error::InvalidAmount);
        }
        let m = Self::load_market(&env, market_id)?;
        if Self::settle_closed(&env, market_id) {
            return Err(Error::MarketClosedOut);
        }
        let settle = Self::load_settle_opt(&env, market_id, &m);
        let class = Self::ttl_class_for(&m, settle.as_ref());
        let mut a = Self::load_position(&env, market_id, &from, class);
        let mut b = Self::load_position(&env, market_id, &to, class);
        // #21: cost basis is a property of the collateral, so it follows the
        // shares it paid for. A `CostBasis` transfer moves the same fraction of
        // the sender's *positive* basis as the fraction of their shares moving;
        // a negative basis (the sender already took out more than they paid in)
        // stays with its owner, because it is a claim already spent and not an
        // asset to hand over. No-op for every other market.
        let held_before = a.yes.checked_add(a.no).ok_or(Error::Overflow)?;
        let basis_slice = if held_before > 0 {
            Self::transferable_basis(&env, market_id, &from, amount, held_before)?
        } else {
            0
        };
        match outcome {
            Outcome::Yes => {
                if a.yes < amount {
                    return Err(Error::InsufficientShares);
                }
                a.yes -= amount;
                b.yes = b.yes.checked_add(amount).ok_or(Error::Overflow)?;
            }
            Outcome::No => {
                if a.no < amount {
                    return Err(Error::InsufficientShares);
                }
                a.no -= amount;
                b.no = b.no.checked_add(amount).ok_or(Error::Overflow)?;
            }
        }
        let from_emptied = a.yes == 0 && a.no == 0;
        Self::save_position(&env, market_id, &from, &a, class);
        Self::save_position(&env, market_id, &to, &b, class);
        if basis_slice != 0 || from_emptied {
            Self::add_basis(&env, market_id, &from, -basis_slice, from_emptied)?;
            Self::add_basis(&env, market_id, &to, basis_slice, false)?;
        }
        PositionTransferred {
            version: EVENT_VERSION,
            market_id,
            from,
            to,
            outcome,
            amount,
        }
        .publish(&env);
        Ok(())
    }

    /// Transfers the single LP role (the right to `claim_pool_remainder` and
    /// `claim_lp_fees`) to `new_creator`. Only until the remainder has been
    /// claimed; after that the role has no remaining value.
    ///
    /// No `CostBasis` bookkeeping is needed here (issue #21): the LP's own basis
    /// is the *implicit* residual `sets_minted − Σ basis_h` and is never stored,
    /// so it follows `m.creator` automatically and the new LP is the one who
    /// claims `cost_basis_lp_residual`.
    pub fn transfer_lp(env: Env, market_id: u64, new_creator: Address) -> Result<(), Error> {
        let mut m = Self::load_hot(&env, market_id)?;
        m.creator.require_auth();
        if Self::settle_closed(&env, market_id) {
            return Err(Error::MarketClosedOut);
        }
        if m.lp_claimed {
            return Err(Error::AlreadyClaimed);
        }
        if new_creator == m.creator || new_creator == env.current_contract_address() {
            return Err(Error::InvalidAmount);
        }
        let from = m.creator.clone();
        m.creator = new_creator.clone();
        Self::save_hot(&env, market_id, &m);
        LpTransferred {
            version: EVENT_VERSION,
            market_id,
            from,
            to: new_creator,
        }
        .publish(&env);
        Ok(())
    }

    // ----- views ----------------------------------------------------------

    pub fn get_config(env: Env) -> Result<Config, Error> {
        Ok(Config {
            admin: Self::instance_get(&env, &DataKey::Admin)?,
            collateral: Self::instance_get(&env, &DataKey::Collateral)?,
            treasury: Self::instance_get(&env, &DataKey::Treasury)?,
            resolver: Self::instance_get(&env, &DataKey::Resolver)?,
            default_fee_bps: Self::instance_get(&env, &DataKey::DefaultFeeBps)?,
            protocol_fee_share_bps: Self::instance_get(&env, &DataKey::ProtocolFeeShareBps)?,
            paused: Self::instance_get(&env, &DataKey::Paused)?,
        })
    }

    pub fn admin(env: Env) -> Result<Address, Error> {
        Self::instance_get(&env, &DataKey::Admin)
    }

    /// The pending admin proposal, including its expiry, if one exists.
    pub fn pending_admin(env: Env) -> Option<PendingAdmin> {
        Self::load_pending(&env)
    }

    pub fn market_count(env: Env) -> u64 {
        env.storage().instance().get(&DataKey::NextId).unwrap_or(0)
    }

    pub fn get_market(env: Env, market_id: u64) -> Result<Market, Error> {
        Self::load_market(&env, market_id)
    }

    /// Returns the market and its lifecycle. Integrators must use this view
    /// rather than `get_market` when deciding whether positions have value.
    pub fn get_market_view(env: Env, market_id: u64) -> Result<MarketView, Error> {
        let market = Self::load_market(&env, market_id)?;
        let lifecycle = if Self::settle_closed(&env, market_id) {
            Lifecycle::Closed
        } else if market.status != MarketStatus::Open {
            Lifecycle::Final
        } else {
            Lifecycle::Open
        };
        let redeem_deadline = Self::load_settle_opt(&env, market_id, &market).and_then(|s| {
            (s.finalized_at > 0).then_some(s.finalized_at.saturating_add(s.horizon_secs))
        });
        Ok(MarketView {
            market,
            lifecycle,
            redeem_deadline,
        })
    }

    pub fn is_closed(env: Env, market_id: u64) -> bool {
        Self::settle_closed(&env, market_id)
    }

    /// For each id, the earliest time `finalize_market` could close it: 0 if
    /// it is closed already, `u64::MAX` if it never can be (unknown or legacy
    /// id), and now plus its horizon while it is still Open. One call for a
    /// whole portfolio (issue #351); raw reads, so no TTL is bumped.
    pub fn close_deadlines(env: Env, market_ids: Vec<u64>) -> Vec<u64> {
        let now = env.ledger().timestamp();
        let mut out = Vec::new(&env);
        for id in market_ids.iter() {
            out.push_back(match Self::get_settle_raw(&env, id) {
                Some(s) if s.closed => 0,
                Some(s) if s.finalized_at > 0 => s.finalized_at.saturating_add(s.horizon_secs),
                Some(s) => now.saturating_add(s.horizon_secs),
                None => u64::MAX,
            });
        }
        out
    }

    /// What `finalize_market` paid out and to whom (issue #351). `None` until
    /// the market is closed, and for markets closed before receipts existed.
    pub fn finalize_receipt(env: Env, market_id: u64) -> Option<FinalizeReceipt> {
        env.storage()
            .persistent()
            .get(&DataKey::FinalizeReceipt(market_id))
    }

    /// Returns zero for a closed market. Historical amounts must be recovered
    /// from `Redeemed`, `PositionTransferred`, and `MarketFinalized` events.
    pub fn get_position(env: Env, market_id: u64, holder: Address) -> Position {
        // The TTL of the position entry follows the market's lifecycle
        // (issue #371): the Open-market target while trading, the
        // redemption deadline once final. With no market to anchor to (a
        // stale id), fall back to the settlement horizon from now so the
        // entry at least keeps that much cover.
        let class = match Self::load_market(&env, market_id) {
            Ok(m) => {
                let settle = Self::load_settle_opt(&env, market_id, &m);
                Self::ttl_class_for(&m, settle.as_ref())
            }
            Err(_) => ttl::TtlClass::MarketOpen {
                close_time: env.ledger().timestamp(),
            },
        };
        if Self::settle_closed(&env, market_id) {
            return Position { yes: 0, no: 0 };
        }
        Self::load_position(&env, market_id, &holder, class)
    }

    /// Removes valueless position entries from a closed market. This is
    /// permissionless and does not refund rent; it only reduces live state.
    pub fn purge_closed_positions(
        env: Env,
        market_id: u64,
        holders: Vec<Address>,
    ) -> Result<u32, Error> {
        Self::load_market(&env, market_id)?;
        if holders.len() > MAX_BATCH {
            return Err(Error::BatchTooLarge);
        }
        if !Self::settle_closed(&env, market_id) {
            return Err(Error::NotFinal);
        }
        let mut count = 0u32;
        for holder in holders.iter() {
            let key = DataKey::Position(market_id, holder);
            if env.storage().persistent().has(&key) {
                env.storage().persistent().remove(&key);
                count = count.checked_add(1).ok_or(Error::Overflow)?;
            }
        }
        PositionsPurged { version: EVENT_VERSION, market_id, count }.publish(&env);
        Ok(count)
    }

    /// Permissionless maintenance call (issue #371): extends `market_id`'s
    /// own entries (`Market`, `SettleState`) and each listed holder's
    /// `Position` (if one exists) toward the market's lifecycle TTL target
    /// — the redemption deadline once final, see `ttl::TtlClass`. Loading
    /// each entry already bumps it (every `load_*` in this contract does),
    /// so this call's only distinct job is to do that for holders who are
    /// not otherwise touching the market right now.
    ///
    /// No auth is required: extending TTL only costs the caller rent, and
    /// no collateral moves. `holders` may be empty (it still extends the
    /// market's own entries). Rejects more than `MAX_TTL_BATCH` holders;
    /// a holder with no `Position` entry costs only the existence check.
    /// Returns how many entries were extended.
    pub fn extend_market_ttl(
        env: Env,
        market_id: u64,
        holders: Vec<Address>,
    ) -> Result<u32, Error> {
        if holders.len() > MAX_TTL_BATCH {
            return Err(Error::BatchTooLarge);
        }
        let m = Self::load_market(&env, market_id)?; // bumps `Market`
        let settle = Self::load_settle_opt(&env, market_id, &m); // bumps `SettleState`, if present
        let mut extended: u32 = 1 + settle.is_some() as u32;
        let class = Self::ttl_class_for(&m, settle.as_ref());
        for holder in holders.iter() {
            let key = DataKey::Position(market_id, holder);
            if env.storage().persistent().has(&key) {
                ttl::bump_persistent(&env, &key, ttl::target(&env, class));
                extended = extended.checked_add(1).ok_or(Error::Overflow)?;
            }
        }
        Ok(extended)
    }

    /// Outstanding-share accounting for a market (issue #14).
    /// `NotSupported` for markets created before this bookkeeping existed.
    pub fn settle_state(env: Env, market_id: u64) -> Result<SettleState, Error> {
        let m = Self::load_market(&env, market_id)?;
        Self::load_settle(&env, market_id, &m)
    }

    /// Timestamp after which unredeemed shares are forfeit (see
    /// `finalize_market`). `None` while the market is still Open — its
    /// deadline is not known yet — and for legacy markets, which have no
    /// deadline and cannot be finalized.
    pub fn redeem_deadline(env: Env, market_id: u64) -> Option<u64> {
        let m = Self::load_market(&env, market_id).ok()?;
        match Self::load_settle_opt(&env, market_id, &m) {
            Some(s) if s.finalized_at > 0 => Some(s.finalized_at.saturating_add(s.horizon_secs)),
            _ => None,
        }
    }

    /// The market's snapshotted `finalize_market` destinations (issue
    /// #372). `None` for a market created before this entry existed —
    /// `finalize_preview`/`finalize_market` still work for it, through the
    /// legacy fallback documented on `SweepTerms`.
    pub fn sweep_terms(env: Env, market_id: u64) -> Result<Option<SweepTerms>, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_sweep_terms(&env, market_id))
    }

    /// Computes what `finalize_market` would pay and to whom, without
    /// executing it (issue #372). Fails the same way `finalize_market`
    /// would for a market that is not yet eligible (`NotFinal`, legacy
    /// `NotSupported`), but does not check the redemption deadline — a
    /// caller can preview the eventual split before it opens.
    pub fn finalize_preview(env: Env, market_id: u64) -> Result<FinalizePreview, Error> {
        let m = Self::load_market(&env, market_id)?;
        let kind = Self::settlement(m.status)?;
        let settle = Self::load_settle(&env, market_id, &m)?;
        let lp_fees = Self::load_lp_fees(&env, market_id);
        let ledger = Self::settle_ledger(&m, Some(&settle), lp_fees);
        let residual = math::finalize_residual(&ledger, kind)?;
        let (unclaimed_user, lp_claim, dust) = residual;
        let protocol_fees = m.fees_accrued;
        let swept = math::finalize_sweep(&ledger, residual, protocol_fees)?;
        let residual_amount = dust.checked_add(unclaimed_user).ok_or(Error::Overflow)?;
        let lp_amount = lp_claim.checked_add(lp_fees).ok_or(Error::Overflow)?;
        let (protocol_recipient, residual_recipient, lp_expiry) =
            Self::sweep_destinations(&env, market_id)?;
        let this = env.current_contract_address();
        let lp_recipient = if matches!(lp_expiry, LpExpiryPolicy::PayLp) && m.creator != this {
            // The no-trustline fallback can only be learned by attempting
            // the real transfer, so the preview assumes the common case.
            m.creator
        } else {
            residual_recipient.clone()
        };
        Ok(FinalizePreview {
            swept,
            protocol_fees,
            protocol_recipient,
            residual: residual_amount,
            residual_recipient,
            lp_amount,
            lp_recipient,
        })
    }

    /// Largest accepted `market_ids` length for `redeem_many` /
    /// `claim_pool_remainders`. Frontends should chunk work into strictly
    /// ascending batches of at most this size (see
    /// `docs/frontend-integration.md`).
    pub fn max_batch(_env: Env) -> u32 {
        MAX_BATCH
    }

    // ----- market directory views (#25) --------------------------------------
    // `open_markets` / `markets_by_category` / `markets_of` page through the
    // counter-indexed directories. `limit` is capped at `MAX_PAGE` (50) and
    // a page shorter than requested means the end of the directory; an empty
    // page means `start >= count`. Because removals are O(1) swap-removes,
    // the order is NOT stable across concurrent lifecycle transitions: pages
    // are a best-effort snapshot, clients must de-duplicate ids across pages
    // and re-page until no new ids appear (docs/architecture.md).

    /// Number of markets currently in `Open` status (indexed by `create_market`
    /// or `rebuild_open_index`).
    pub fn open_count(env: Env) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::OpenCount)
            .unwrap_or(0)
    }

    pub fn open_markets(env: Env, start: u32, limit: u32) -> Vec<u64> {
        let count: u32 = Self::open_count(env.clone());
        Self::dir_page(&env, count, DataKey::OpenAt, start, limit)
    }

    /// Total number of markets ever created in `category` (append-only;
    /// includes resolved and voided markets).
    pub fn category_count(env: Env, category: Category) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::CategoryCount(category))
            .unwrap_or(0)
    }

    pub fn markets_by_category(env: Env, category: Category, start: u32, limit: u32) -> Vec<u64> {
        let count: u32 = Self::category_count(env.clone(), category.clone());
        Self::dir_page(
            &env,
            count,
            |i| DataKey::CategoryAt(category.clone(), i),
            start,
            limit,
        )
    }

    /// Number of markets `holder` currently has a non-empty position in.
    pub fn holder_count(env: Env, holder: Address) -> u32 {
        env.storage()
            .persistent()
            .get(&DataKey::HolderCount(holder))
            .unwrap_or(0)
    }

    pub fn markets_of(env: Env, holder: Address, start: u32, limit: u32) -> Vec<u64> {
        let count: u32 = Self::holder_count(env.clone(), holder.clone());
        Self::dir_page(
            &env,
            count,
            |i| DataKey::HolderAt(holder.clone(), i),
            start,
            limit,
        )
    }

    // ----- directory maintenance (#25) ---------------------------------------

    /// Admin backfill for deployments upgraded while markets existed: scans
    /// `Market(start_id..end_id)` (at most `MAX_BACKFILL_BATCH` ids per call,
    /// run in batches) and appends every market still in `Open` status that is
    /// not indexed yet, so the open directory becomes complete for old
    /// markets. Already-indexed ids are skipped, making overlapping batches
    /// safe. Idempotent per batch; returns the number of markets added.
    ///
    /// Category directories and holder directories cannot be backfilled
    /// on-chain in bounded storage (the category of a legacy market is only
    /// known after loading it, and legacy holder positions were dust-pruned
    /// per-holder): positions opened before the upgrade appear in
    /// `markets_of` only after their next change (buy/sell/transfer/redeem).
    /// This limitation is documented in docs/architecture.md.
    pub fn rebuild_open_index(env: Env, start_id: u64, end_id: u64) -> Result<u32, Error> {
        Self::require_admin(&env)?;
        if end_id < start_id || end_id - start_id > MAX_BACKFILL_BATCH {
            return Err(Error::InvalidAmount);
        }
        let mut added = 0u32;
        let storage = env.storage().persistent();
        for id in start_id..end_id {
            let key = DataKey::Market(id);
            let Some(m) = storage.get::<_, Market>(&key) else {
                continue;
            };
            if m.status != MarketStatus::Open {
                continue;
            }
            if storage.has(&DataKey::OpenIndex(id)) {
                continue;
            }
            Self::open_add(&env, id);
            added += 1;
        }
        Ok(added)
    /// The market's [`VoidPolicy`] (issue #21). A market with no sidecar entry
    /// — every market created before this change, and every one created through
    /// `create_market` — reports `HalfPerShare`.
    pub fn get_void_policy(env: Env, market_id: u64) -> Result<VoidPolicy, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_void_policy(&env, market_id))
    }

    /// Signed net collateral `holder` has put into a `CostBasis` market and
    /// not taken back (issue #21). Always 0 for a `HalfPerShare` market, which
    /// never writes the entry.
    pub fn get_cost_basis(env: Env, market_id: u64, holder: Address) -> Result<i128, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_basis(&env, market_id, &holder))
    }

    /// Sum of the positive holder bases of a `CostBasis` market (issue #21),
    /// the denominator of the void pro-rata.
    pub fn get_basis_total(env: Env, market_id: u64) -> Result<i128, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_basis_total(&env, market_id))
    }

    /// The refund pot frozen by `void_market` for a `CostBasis` market
    /// (issue #21). `Ok(None)` while the market is open, resolved, or voided
    /// under `HalfPerShare`.
    pub fn get_void_snapshot(env: Env, market_id: u64) -> Result<Option<VoidSnapshot>, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_void_snapshot_opt(&env, market_id))
    }

    /// The instant recorded by `halt_trading` (issue #22), `None` while the
    /// market has never been halted. Read-only and permissionless, so the
    /// resolver can gate attestation on it without a second source of truth.
    pub fn get_early_close(env: Env, market_id: u64) -> Result<Option<u64>, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_early_close(&env, market_id))
    }

    /// `min(close_time, early_close)` — when trading really ends (issue #22).
    /// Equals `get_market(..).close_time` for every market that was never
    /// halted, which is the whole compatibility argument for the sidecar.
    pub fn get_effective_close(env: Env, market_id: u64) -> Result<u64, Error> {
        let m = Self::load_market(&env, market_id)?;
        Ok(Self::effective_close(&env, market_id, &m))
    }

    /// Timestamp of the last accepted `buy`/`sell`, 0 if the market never
    /// traded (issue #22: the anchor for the disclosed late-trade window).
    pub fn get_last_trade_at(env: Env, market_id: u64) -> Result<u64, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_last_trade(&env, market_id))
    }

    /// Spot price of `outcome` in bps (0..=10_000). YES + NO ~ 10_000.
    pub fn get_price(env: Env, market_id: u64, outcome: Outcome) -> Result<u32, Error> {
        let m = Self::load_hot(&env, market_id)?;
        let yes = math::price_yes_bps(m.reserve_yes, m.reserve_no)?;
        let p = match outcome {
            Outcome::Yes => yes,
            Outcome::No => BPS - yes,
        };
        Ok(p as u32)
    }

    /// Cumulative `price_bps * seconds` for YES since creation, extrapolated
    /// to now: `observe(market_id, 0)`. Ready-made for consumers that store
    /// their own checkpoints and compute TWAPs off-chain.
    pub fn price_cumulative(env: Env, market_id: u64) -> Result<i128, Error> {
        let m = Self::load_market(&env, market_id)?;
        let st = Self::load_oracle(&env, market_id, m.close_time)?;
        Self::observe_at(&env, market_id, &st, m.close_time, env.ledger().timestamp())
    }

    /// Cumulative YES-price-seconds as of `now - seconds_ago`.
    ///
    /// The accumulator is piecewise linear in time (the price only moves when
    /// a trade lands), so between observations the value is interpolated
    /// along the chord, and times after the last trade extrapolate at the
    /// last traded price. Fails with `ObservationTooOld` when `seconds_ago`
    /// reaches before the oldest surviving observation (the ring keeps the
    /// most recent 16), and with `NotSupported` for markets created before
    /// the accumulator existed. A missing (archived) ring slot is skipped,
    /// never a panic.
    pub fn observe(env: Env, market_id: u64, seconds_ago: u64) -> Result<i128, Error> {
        let m = Self::load_market(&env, market_id)?;
        let st = Self::load_oracle(&env, market_id, m.close_time)?;
        let now = env.ledger().timestamp();
        Self::observe_at(&env, market_id, &st, m.close_time, now.saturating_sub(seconds_ago))
    }

    /// Time-weighted average YES price in bps over the trailing
    /// `window_secs`, floored. Rejects a zero window (`InvalidAmount`).
    /// A window reaching before the oldest observation fails with
    /// `ObservationTooOld`. The accumulator is frozen at `close_time`
    /// (issue #374), so a window extending past it keeps averaging the
    /// final price instead of extrapolating indefinitely.
    pub fn twap(env: Env, market_id: u64, window_secs: u64) -> Result<u32, Error> {
        if window_secs == 0 {
            return Err(Error::InvalidAmount);
        }
        let m = Self::load_market(&env, market_id)?;
        let st = Self::load_oracle(&env, market_id, m.close_time)?;
        let now = env.ledger().timestamp();
        Self::twap_between_raw(
            &env,
            market_id,
            &st,
            m.close_time,
            now.saturating_sub(window_secs),
            now,
        )
    }

    /// `twap`'s general form: the time-weighted average YES price in bps
    /// between `start` and `end` (each clamped to `close_time`), floored
    /// (issue #374). `twap(window)` is `twap_between(now - window, now)`.
    pub fn twap_between(env: Env, market_id: u64, start: u64, end: u64) -> Result<u32, Error> {
        if start >= end {
            return Err(Error::InvalidAmount);
        }
        let m = Self::load_market(&env, market_id)?;
        let st = Self::load_oracle(&env, market_id, m.close_time)?;
        Self::twap_between_raw(&env, market_id, &st, m.close_time, start, end)
    }

    /// Pre-initialises ring slots `[cardinality_next, new_next)` so later
    /// trades only overwrite them instead of paying a new-entry cost
    /// (issue #374). Permissionless otherwise: `payer` only signs for the
    /// rent its own slots cost (no tokens move). Growth applies at the
    /// next ring wrap, not immediately (see `OracleStateV2::cardinality`).
    /// Returns the market's `cardinality_next` after this call.
    pub fn grow_oracle(
        env: Env,
        payer: Address,
        market_id: u64,
        new_next: u32,
    ) -> Result<u32, Error> {
        payer.require_auth();
        let m = Self::load_market(&env, market_id)?;
        let mut st = Self::load_oracle(&env, market_id, m.close_time)?;
        if new_next > MAX_CARDINALITY || new_next <= st.cardinality_next {
            return Err(Error::InvalidAmount);
        }
        if new_next - st.cardinality_next > MAX_GROW_PER_CALL {
            return Err(Error::InvalidAmount);
        }
        for slot in st.cardinality_next..new_next {
            Self::save_obs(
                &env,
                market_id,
                slot,
                &Observation {
                    ts: 0,
                    cumulative: 0,
                },
                m.close_time,
            );
        }
        st.cardinality_next = new_next;
        Self::save_oracle_v2(&env, market_id, &st, m.close_time);
        OracleGrown {
            version: EVENT_VERSION,
            market_id,
            cardinality_next: new_next,
        }
        .publish(&env);
        Ok(new_next)
    }

    /// Shares a `buy` of `collateral_in` would return right now.
    pub fn quote_buy(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        collateral_in: i128,
    ) -> Result<i128, Error> {
        let m = Self::load_hot(&env, market_id)?;
        let (r_bought, r_other) = Self::reserves_for(&m, outcome);
        Ok(math::calc_buy(r_bought, r_other, collateral_in, m.fee_bps)?.shares_out)
    }

    /// Shares a `sell` for exactly `collateral_out` would consume right now.
    pub fn quote_sell(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        collateral_out: i128,
    ) -> Result<i128, Error> {
        let m = Self::load_hot(&env, market_id)?;
        let (r_sold, r_other) = Self::reserves_for(&m, outcome);
        Ok(math::calc_sell(r_sold, r_other, collateral_out, m.fee_bps)?.shares_in)
    }

    /// The market's snapshotted breakers (`None` for legacy markets created
    /// before breakers existed — those are never checked).
    pub fn breaker_config(env: Env, market_id: u64) -> Result<Option<BreakerConfig>, Error> {
        Self::load_hot(&env, market_id)?;
        Ok(Self::load_breaker(&env, market_id))
    }

    /// The market's effective V2 breaker config (issue #373): its own
    /// `BreakerV2` if snapshotted, else the legacy `BreakerConfig`
    /// synthesised with `anchor = LedgerOpen`, else `None`.
    pub fn breaker_config_v2(env: Env, market_id: u64) -> Result<Option<BreakerConfigV2>, Error> {
        Self::load_market(&env, market_id)?;
        Ok(Self::load_breaker_v2(&env, market_id))
    }

    /// The current ledger's band reference, if a band check has run this
    /// ledger. `None` means the next trade sets the reference (to its own
    /// pre-trade price, which equals the ledger-open price).
    pub fn breaker_state(env: Env, market_id: u64) -> Result<Option<BandState>, Error> {
        Self::load_hot(&env, market_id)?;
        let state = env
            .storage()
            .temporary()
            .get::<_, BandState>(&DataKey::Band(market_id));
        Ok(match state {
            Some(s) if s.ledger_seq == env.ledger().sequence() => Some(s),
            _ => None,
        })
    }

    /// Structured preview of whether a `Buy`/`Sell` would be rejected by
    /// the market's breakers right now, for either side (issue #373).
    /// Read-only: never writes band state (same discipline as the old
    /// `would_trip`), so a dry run does not itself set the `LedgerOpen`
    /// reference a subsequent real trade would use.
    pub fn breaker_check(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        side: TradeSide,
    ) -> Result<BreakerVerdict, Error> {
        let m = Self::load_market(&env, market_id)?;
        let pre = math::price_yes_bps(m.reserve_yes, m.reserve_no)?;
        let no_check = BreakerVerdict {
            trips: false,
            reason: None,
            pre_bps: pre as u32,
            post_bps: pre as u32,
            anchor_bps: pre as u32,
            anchor_source: AnchorSource::LedgerOpen,
            headroom_bps: i32::MAX,
        };
        let Some(cfg) = Self::load_breaker_v2(&env, market_id) else {
            return Ok(no_check);
        };
        if cfg.max_impact_bps == 0 && cfg.band_bps == 0 {
            return Ok(no_check);
        }
        let post = Self::post_price_for(&m, outcome, side)?;
        if cfg.max_impact_bps > 0 && (post - pre).abs() > cfg.max_impact_bps as i128 {
            return Ok(BreakerVerdict {
                trips: true,
                reason: Some(Error::PriceImpactTooHigh as u32),
                pre_bps: pre as u32,
                post_bps: post as u32,
                anchor_bps: pre as u32,
                anchor_source: AnchorSource::LedgerOpen,
                headroom_bps: 0,
            });
        }
        if cfg.band_bps == 0 {
            return Ok(BreakerVerdict {
                post_bps: post as u32,
                ..no_check
            });
        }
        let (anchor, source) = Self::band_anchor(&env, market_id, &m, pre, &cfg, false);
        let mut trips = (post - anchor as i128).abs() > cfg.band_bps as i128;
        if !trips && matches!(source, AnchorSource::Twap) {
            let ledger_ref = Self::peek_band_ref(&env, market_id, pre);
            trips = (post - ledger_ref as i128).abs() > cfg.band_bps as i128;
        }
        let headroom = cfg.band_bps as i64 - (post - anchor as i128).abs() as i64;
        Ok(BreakerVerdict {
            trips,
            reason: trips.then_some(Error::PriceBandExceeded as u32),
            pre_bps: pre as u32,
            post_bps: post as u32,
            anchor_bps: anchor,
            anchor_source: source,
            headroom_bps: headroom.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
        })
    }

    /// True when a `buy` of `collateral_in` would be rejected by the
    /// market's breakers right now. Thin wrapper over `breaker_check`.
    pub fn would_trip(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        collateral_in: i128,
    ) -> Result<bool, Error> {
        Ok(Self::breaker_check(env, market_id, outcome, TradeSide::Buy(collateral_in))?.trips)
    }

    /// `would_trip`'s counterpart for a `sell` of exactly `collateral_out`.
    /// Sellers — including the treasury's `agent_sell_v2` and the agents'
    /// exit and arbitrage paths — previously had no way to learn this
    /// ahead of time (issue #373).
    pub fn would_trip_sell(
        env: Env,
        market_id: u64,
        outcome: Outcome,
        collateral_out: i128,
    ) -> Result<bool, Error> {
        Ok(Self::breaker_check(env, market_id, outcome, TradeSide::Sell(collateral_out))?.trips)
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

impl MarketCore {
    fn instance_get<V: soroban_sdk::TryFromVal<Env, soroban_sdk::Val>>(
        env: &Env,
        key: &DataKey,
    ) -> Result<V, Error> {
        ttl::bump_instance(env);
        env.storage()
            .instance()
            .get(key)
            .ok_or(Error::NotInitialized)
    }

    fn token(env: &Env) -> Result<token::TokenClient<'_>, Error> {
        let addr: Address = Self::instance_get(env, &DataKey::Collateral)?;
        Ok(token::TokenClient::new(env, &addr))
    }

    fn require_admin(env: &Env) -> Result<(), Error> {
        let admin: Address = Self::instance_get(env, &DataKey::Admin)?;
        admin.require_auth();
        Ok(())
    }

    fn load_pending(env: &Env) -> Option<PendingAdmin> {
        env.storage().instance().get(&DataKey::PendingAdmin)
    }

    fn require_market_resolver(env: &Env, market_id: u64) -> Result<(), Error> {
        let resolver = Self::market_resolver_of(env, market_id)?;
        resolver.require_auth();
        Ok(())
    }

    /// Transfers `amount` from `from` into this contract and verifies that the
    /// contract's observed collateral balance increased by exactly `amount`.
    /// Rejects fee-on-transfer / under-delivering tokens before they can break
    /// the solvency invariant (`balance == sets_minted + fees_accrued`, #137).
    fn pull_collateral(env: &Env, from: &Address, amount: i128) -> Result<(), Error> {
        let tok = Self::token(env)?;
        let this = env.current_contract_address();
        let before = tok.balance(&this);
        tok.transfer(from, &this, &amount);
        let after = tok.balance(&this);
        let delta = after
            .checked_sub(before)
            .ok_or(Error::CollateralShortfall)?;
        if delta != amount {
            return Err(Error::CollateralShortfall);
        }
        Ok(())
    }

    fn market_resolver_of(env: &Env, market_id: u64) -> Result<Address, Error> {
        let key = DataKey::MarketResolver(market_id);
        if let Some(resolver) = env.storage().persistent().get(&key) {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
            return Ok(resolver);
        }
        env.storage()
            .instance()
            .get(&DataKey::Resolver)
            .ok_or(Error::NotInitialized)
    }

    fn save_market_resolver(env: &Env, market_id: u64, resolver: &Address) {
        let key = DataKey::MarketResolver(market_id);
        env.storage().persistent().set(&key, resolver);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }

    fn assert_not_paused(env: &Env) -> Result<(), Error> {
        let paused: bool = Self::instance_get(env, &DataKey::Paused)?;
        if paused {
            return Err(Error::Paused);
        }
        Ok(())
    }

    /// Trading gates: open, and strictly before the **effective** close.
    ///
    /// Issue #22 adds the early-close term. A market with no `EarlyClose` entry
    /// — every market created before this change, and every one never halted —
    /// compares against `m.close_time` exactly as before, at the cost of one
    /// storage read that misses.
    fn assert_tradable(env: &Env, market_id: u64, m: &Market) -> Result<(), Error> {
        if m.status != MarketStatus::Open {
            return Err(Error::MarketNotOpen);
        }
        if env.ledger().timestamp() >= Self::effective_close(env, market_id, m) {
            return Err(Error::MarketClosed);
        }
        Ok(())
    }

    fn settlement(status: MarketStatus) -> Result<Settlement, Error> {
        match status {
            MarketStatus::Open => Err(Error::NotFinal),
            MarketStatus::Resolved(Outcome::Yes) => Ok(Settlement::Yes),
            MarketStatus::Resolved(Outcome::No) => Ok(Settlement::No),
            MarketStatus::Void => Ok(Settlement::Void),
        }
    }

    /// (reserve of `outcome`, reserve of the other outcome)
    fn reserves_for(m: &Market, outcome: Outcome) -> (i128, i128) {
        match outcome {
            Outcome::Yes => (m.reserve_yes, m.reserve_no),
            Outcome::No => (m.reserve_no, m.reserve_yes),
        }
    }

    fn set_reserves(m: &mut Market, outcome: Outcome, r_outcome: i128, r_other: i128) {
        match outcome {
            Outcome::Yes => {
                m.reserve_yes = r_outcome;
                m.reserve_no = r_other;
            }
            Outcome::No => {
                m.reserve_no = r_outcome;
                m.reserve_yes = r_other;
            }
        }
    }

    /// Bumps `Market(id)`'s TTL toward `m`'s lifecycle class (issue #371).
    /// Reads `SettleState` (uncached) only once the market is no longer
    /// Open, since the Open-market target needs only `m.close_time`.
    fn bump_market_ttl(env: &Env, id: u64, m: &Market) {
        let key = DataKey::Market(id);
        let settle = match m.status {
            MarketStatus::Open => None,
            _ => Self::get_settle_raw(env, id),
        };
        let class = Self::ttl_class_for(m, settle.as_ref());
        ttl::bump_persistent(env, &key, ttl::target(env, class));
    }

    fn load_market(env: &Env, id: u64) -> Result<Market, Error> {
        let hot_key = DataKey::MarketHot(id);
        if let Some(hot) = env.storage().persistent().get::<_, MarketHot>(&hot_key) {
            ttl::bump_persistent(env, &hot_key, ttl::market_target(env, hot.close_time));
            let cold = Self::load_cold(env, id)?;
            return Ok(Market::assembled(&hot, &cold));
        }
        Self::load_legacy_market(env, id)
    }

    /// #19: writes the split entries and retires the flat record, so after
    /// any write the invariant is: `MarketHot` and `MarketCold` exist and
    /// `DataKey::Market` does not.
    fn save_market(env: &Env, id: u64, m: &Market) {
        let hot = MarketHot::from(m);
        let cold = MarketCold::from(m);
        let hot_key = DataKey::MarketHot(id);
        let cold_key = DataKey::MarketCold(id);
        env.storage().persistent().set(&hot_key, &hot);
        ttl::bump_persistent(env, &hot_key, ttl::market_target(env, m.close_time));
        env.storage().persistent().set(&cold_key, &cold);
        ttl::bump_persistent(env, &cold_key, ttl::market_target(env, m.close_time));
        env.storage().persistent().remove(&DataKey::Market(id));
    }

    /// #19: hot-only read for the trade/settlement paths — they never touch
    /// the metadata entry. A pre-split market is derived from the flat
    /// record on the fly; the next `save_hot` splits it.
    fn load_hot(env: &Env, id: u64) -> Result<Market, Error> {
        Self::load_market(env, id)
    }

    fn load_cold(env: &Env, id: u64) -> Result<MarketCold, Error> {
        let key = DataKey::MarketCold(id);
        if let Some(c) = env.storage().persistent().get::<_, MarketCold>(&key) {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
            return Ok(c);
        }
        Ok(MarketCold::from(&Self::load_legacy_market(env, id)?))
    }

    /// #19: hot-only write. If the market is still the flat legacy record,
    /// its metadata is moved into `MarketCold` and the flat entry removed
    /// *before* the hot write, so a trade path that only ever sees
    /// `MarketHot` cannot strand the fields it never read. The steady-state
    /// cost is one lookup miss on the legacy key plus the small hot write.
    fn save_hot(env: &Env, id: u64, h: &crate::Market) {
        Self::save_market(env, id, h);
    }

    /// The pre-#19 flat record, kept readable so markets created before the
    /// split remain fully usable without a migration transaction.
    fn load_legacy_market(env: &Env, id: u64) -> Result<Market, Error> {
        let key = DataKey::Market(id);
        let m: Market = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(Error::MarketNotFound)?;
        Self::bump_market_ttl(env, id, &m);
        Ok(m)
    }

    fn load_position(env: &Env, id: u64, holder: &Address, class: ttl::TtlClass) -> Position {
        let key = DataKey::Position(id, holder.clone());
        match env.storage().persistent().get::<_, Position>(&key) {
            Some(p) => {
                ttl::bump_persistent(env, &key, ttl::target(env, class));
                p
            }
            None => Position { yes: 0, no: 0 },
        }
    }

    /// Empty positions are removed so storage does not grow with dust entries.
    /// `class` (the market's lifecycle TTL class, issue #371) sets the TTL target.
    /// The holder directory (#25) is updated on empty/non-empty transitions.
    fn save_position(env: &Env, id: u64, holder: &Address, p: &Position, class: ttl::TtlClass) {
        let key = DataKey::Position(id, holder.clone());
        let existed = env.storage().persistent().has(&key);
        let is_empty = p.yes == 0 && p.no == 0;
        if is_empty {
            env.storage().persistent().remove(&key);
            if existed {
                Self::holder_remove(env, holder, id);
            }
        } else {
            env.storage().persistent().set(&key, p);
            ttl::bump_persistent(env, &key, ttl::target(env, class));
            if !existed {
                Self::holder_add(env, holder, id);
            }
        }
    }

    /// Records the finality timestamp on `resolve` / `void_market` (both
    /// already require status == Open, so it is never overwritten). No-op
    /// for legacy markets without a `Settle` entry. `m` must already carry
    /// the post-transition status (`Resolved`/`Void`), so `save_settle`
    /// below bumps toward the real redemption deadline rather than the
    /// Open-market target (issue #371).
    ///
    /// Reads via `get_settle_raw`, not `load_settle_opt`: bumping on the
    /// read would target the *old* (still-zero) `finalized_at`, and
    /// `extend_ttl` only re-extends below half of the target it is given —
    /// that premature bump would then block `save_settle`'s correct one a
    /// few lines later, leaving the entry under-extended.
    fn mark_finalized(env: &Env, id: u64, m: &Market) {
        if let Some(mut settle) = Self::get_settle_raw(env, id) {
            settle.finalized_at = env.ledger().timestamp();
            Self::save_settle(env, id, &settle, m);
        }
    }

    /// Lifecycle-aware TTL class for a market's own entries (`Market`,
    /// `SettleState`, `Position`): `MarketOpen` while trading, and once
    /// final, `MarketSettling` toward the market's own redemption deadline
    /// rather than a fixed close-time-relative horizon (issue #371). A
    /// final market with no `SettleState` (legacy, created before it
    /// existed) has no deadline and falls back to `LongLived`.
    fn ttl_class_for(m: &Market, settle: Option<&SettleState>) -> ttl::TtlClass {
        match m.status {
            MarketStatus::Open => ttl::TtlClass::MarketOpen {
                close_time: m.close_time,
            },
            _ => match settle {
                Some(s) if s.finalized_at > 0 => ttl::TtlClass::MarketSettling {
                    deadline: s.finalized_at.saturating_add(s.horizon_secs),
                },
                _ => ttl::TtlClass::LongLived,
            },
        }
    }

    /// Raw (unbumped) read of a market's `SettleState`, used only to learn
    /// its TTL class without recursing into `load_settle_opt`'s own bump.
    fn get_settle_raw(env: &Env, id: u64) -> Option<SettleState> {
        env.storage().persistent().get(&DataKey::Settle(id))
    }

    /// `None` for legacy markets created before `SettleState` existed; their
    /// outstanding shares cannot be reconstructed on-chain, so they have no
    /// deadline and `finalize_market` refuses them (`NotSupported`) while
    /// `redeem` / `claim_pool_remainder` keep working as before.
    ///
    /// `m` must be the caller's already-loaded `Market` for this `id`, used
    /// only to pick the TTL class (issue #371) — its `close_time`/`status`
    /// are not otherwise consulted here.
    fn load_settle_opt(env: &Env, id: u64, m: &Market) -> Option<SettleState> {
        let key = DataKey::Settle(id);
        let settle = env.storage().persistent().get::<_, SettleState>(&key)?;
        // Once final, the deadline can be up to 5 years out, past
        // `max_ttl()`; the entry is kept as long as the network allows and
        // then needs a restore, the permissionless `extend_market_ttl`, or
        // the keeper (docs/wave-issues/14) to outlive one bump.
        let class = Self::ttl_class_for(m, Some(&settle));
        ttl::bump_persistent(env, &key, ttl::target(env, class));
        Some(settle)
    }

    /// Builds the pure settlement view of a market (issue #276). `settle`
    /// is `None` for legacy markets, which the ledger marks untracked so the
    /// pure layer leaves `outstanding_*` / `paid_out` alone, exactly as the
    /// `if let Some(settle)` guards did before the refactor.
    fn settle_ledger(m: &Market, settle: Option<&SettleState>, lp_fees: i128) -> SettleLedger {
        let (outstanding_yes, outstanding_no, paid_out) = match settle {
            Some(s) => (s.outstanding_yes, s.outstanding_no, s.paid_out),
            None => (0, 0, 0),
        };
        SettleLedger {
            sets_minted: m.sets_minted,
            outstanding_yes,
            outstanding_no,
            reserve_yes: m.reserve_yes,
            reserve_no: m.reserve_no,
            paid_out,
            fees_paid: 0,
            lp_fees,
            lp_claimed: m.lp_claimed,
            tracked: settle.is_some(),
        }
    }

    /// Copies the pool fields of a ledger back into the `Market`.
    fn write_market_ledger(m: &mut Market, ledger: &SettleLedger) {
        m.reserve_yes = ledger.reserve_yes;
        m.reserve_no = ledger.reserve_no;
        m.lp_claimed = ledger.lp_claimed;
    }

    /// Copies the tracked fields of a ledger back into `SettleState`. The
    /// stored layout is unchanged; `paid_out` now means share/pool
    /// collateral only (see docs/formal-verification.md, "Settlement").
    fn write_settle_ledger(settle: &mut SettleState, ledger: &SettleLedger) {
        settle.outstanding_yes = ledger.outstanding_yes;
        settle.outstanding_no = ledger.outstanding_no;
        settle.paid_out = ledger.paid_out;
    }

    fn load_settle(env: &Env, id: u64, m: &Market) -> Result<SettleState, Error> {
        Self::load_settle_opt(env, id, m).ok_or(Error::NotSupported)
    }

    fn save_settle(env: &Env, id: u64, settle: &SettleState, m: &Market) {
        let key = DataKey::Settle(id);
        env.storage().persistent().set(&key, settle);
        let class = Self::ttl_class_for(m, Some(settle));
        ttl::bump_persistent(env, &key, ttl::target(env, class));
    }

    /// `true` once `finalize_market` closed the market. Raw read on purpose:
    /// batch loops must not pay a TTL bump for a market they only skip.
    fn settle_closed(env: &Env, id: u64) -> bool {
        env.storage()
            .persistent()
            .get::<_, SettleState>(&DataKey::Settle(id))
            .is_some_and(|s| s.closed)
    }

    fn batch_skip(id: u64, why: SkipReason) -> BatchItem {
        BatchItem {
            market_id: id,
            payout: 0,
            status: BatchStatus::Skipped(why),
        }
    }

    /// Batch input validation: at least one id, at most `MAX_BATCH`, and
    /// strictly ascending so the footprint is deterministic and duplicates
    /// cannot appear.
    fn validate_batch(market_ids: &Vec<u64>) -> Result<(), Error> {
        let n = market_ids.len();
        if n == 0 || n > MAX_BATCH {
            return Err(Error::BatchTooLarge);
        }
        for i in 1..n {
            if market_ids.get(i).unwrap() <= market_ids.get(i - 1).unwrap() {
                return Err(Error::InvalidAmount);
            }
        }
        Ok(())
    }

    /// `None` for markets created before the accumulator existed; unlike a
    /// missing `Settle` entry this cannot be reconstructed on-chain, so the
    /// oracle views refuse them (`NotSupported`) while trading keeps working
    /// (with no TWAP support) for backwards compatibility.
    /// Raw (unbumped) read of a market's legacy `OracleState`, for
    /// migration only (issue #374).
    fn load_legacy_oracle_raw(env: &Env, id: u64) -> Option<OracleState> {
        env.storage().persistent().get(&DataKey::Oracle(id))
    }

    /// `None` for a market created before the accumulator existed; unlike a
    /// missing `Settle` entry this cannot be reconstructed, so the oracle
    /// views refuse it (`NotSupported`) while trading keeps working (no
    /// TWAP support) for backwards compatibility.
    ///
    /// A legacy market (an `OracleState` but no `OracleStateV2`) is
    /// migrated on the fly: `cardinality`/`cardinality_next` start at
    /// `ORACLE_RING` (`Obs` slots are reused, so no history is lost) and
    /// `bucket_secs` at the current admin default. This read alone does
    /// not persist the conversion — only `save_oracle_v2` (the next trade,
    /// or `grow_oracle`) does, deleting the legacy entry.
    fn load_oracle_opt(env: &Env, id: u64, close_time: u64) -> Option<OracleStateV2> {
        let key = DataKey::OracleV2(id);
        if let Some(st) = env.storage().persistent().get::<_, OracleStateV2>(&key) {
            ttl::bump_persistent(env, &key, ttl::market_target(env, close_time));
            return Some(st);
        }
        let legacy = Self::load_legacy_oracle_raw(env, id)?;
        let bucket_secs: u32 = env
            .storage()
            .instance()
            .get(&DataKey::DefaultOracleBucket)
            .unwrap_or(DEFAULT_BUCKET_SECS);
        Some(OracleStateV2 {
            price_cumulative: legacy.price_cumulative,
            last_ts: legacy.last_ts,
            last_price_bps: legacy.last_price_bps,
            obs_index: legacy.obs_index,
            obs_count: legacy.obs_count,
            cardinality: ORACLE_RING,
            cardinality_next: ORACLE_RING,
            bucket_secs,
        })
    }

    fn load_oracle(env: &Env, id: u64, close_time: u64) -> Result<OracleStateV2, Error> {
        Self::load_oracle_opt(env, id, close_time).ok_or(Error::NotSupported)
    }

    /// Writes `OracleStateV2` and completes the legacy migration (if any):
    /// a market is never read as both an `OracleState` and an
    /// `OracleStateV2` at once.
    fn save_oracle_v2(env: &Env, id: u64, st: &OracleStateV2, close_time: u64) {
        let key = DataKey::OracleV2(id);
        env.storage().persistent().set(&key, st);
        ttl::bump_persistent(env, &key, ttl::market_target(env, close_time));
        let legacy_key = DataKey::Oracle(id);
        if env.storage().persistent().has(&legacy_key) {
            env.storage().persistent().remove(&legacy_key);
        }
    }

    fn save_obs(env: &Env, id: u64, slot: u32, obs: &Observation, close_time: u64) {
        let key = DataKey::Obs(id, slot);
        env.storage().persistent().set(&key, obs);
        ttl::bump_persistent(env, &key, ttl::market_target(env, close_time));
    }

    /// Advances the accumulator to `now` using the pre-trade price and
    /// writes one ring observation when `now` is a new timestamp.
    ///
    /// Same-timestamp trades do not accumulate and do not write an
    /// observation; only `last_price_bps` is refreshed by the caller after
    /// the trade lands. That is what makes the accumulator
    /// manipulation-resistant: an attacker trading back and forth inside one
    /// ledger can move spot, but the price that counts toward future time is
    /// whatever the last trade of the ledger left behind — which arbitrageurs
    /// can punish as soon as the next ledger opens.
    fn accumulate(env: &Env, id: u64, m: &Market, st: &mut OracleStateV2) -> Result<(), Error> {
        let now = env.ledger().timestamp();
        if now <= st.last_ts {
            return Ok(());
        }
        let dt = (now - st.last_ts) as i128;
        st.price_cumulative = st
            .price_cumulative
            .checked_add(
                (st.last_price_bps as i128)
                    .checked_mul(dt)
                    .ok_or(Error::Overflow)?,
            )
            .ok_or(Error::Overflow)?;
        // Bucketed write (issue #374): `st.last_ts` (about to be
        // overwritten below) is always the timestamp of the newest
        // written `Obs` slot, by invariant of this same function, so
        // comparing against it directly needs no extra read. A trade
        // inside the same bucket overwrites that slot instead of
        // advancing the ring — the cumulative stays exact either way,
        // and this keeps busy trading from cycling through the whole
        // ring (and erasing history) in under two minutes.
        let same_bucket =
            st.bucket_secs > 0 && now / st.bucket_secs as u64 == st.last_ts / st.bucket_secs as u64;
        st.last_ts = now;
        if !same_bucket {
            let mut next = st.obs_index + 1;
            if next >= st.cardinality {
                next = if st.cardinality_next > st.cardinality {
                    // Grow only at the wrap (Uniswap v3 semantics): the
                    // slot right after the old last one is a fresh,
                    // previously unused slot, not slot 0.
                    let fresh = st.cardinality;
                    st.cardinality = st.cardinality_next;
                    fresh
                } else {
                    0
                };
            }
            st.obs_index = next;
            st.obs_count = core::cmp::min(st.obs_count + 1, st.cardinality);
        }
        Self::save_obs(
            env,
            id,
            st.obs_index,
            &Observation {
                ts: now,
                cumulative: st.price_cumulative,
            },
            m.close_time,
        );
        Ok(())
    }

    /// `price_cumulative` as of time `t`, clamped to `close_time` (issue
    /// #374: the accumulator is frozen at close, so no TWAP ever includes
    /// post-close time). Per-slot reads only, so a missing (never-written,
    /// archived, or `grow_oracle` placeholder) slot is skipped, never a
    /// panic.
    fn observe_at(
        env: &Env,
        id: u64,
        st: &OracleStateV2,
        close_time: u64,
        t: u64,
    ) -> Result<i128, Error> {
        let t = core::cmp::min(t, close_time);
        if t >= st.last_ts {
            // Counterfactual extension: the last traded price holds.
            let ext = (st.last_price_bps as i128)
                .checked_mul((t - st.last_ts) as i128)
                .ok_or(Error::Overflow)?;
            return st.price_cumulative.checked_add(ext).ok_or(Error::Overflow);
        }
        // Binary search (O(log n)) over the observation ring.
        // Observations in [oldest, oldest + obs_count) are sorted by ts,
        // so we can find the bounding observations in logarithmic time.
        // `grow_oracle` placeholders (`ts: 0`, outside `[oldest, oldest +
        // obs_count)`) are never in this range: `obs_count` only grows in
        // lockstep with `obs_index` advancing into a slot, so the active
        // ring range contains only real observations.
        let oldest = (st.obs_index + st.cardinality + 1 - st.obs_count) % st.cardinality;
        let mut a: Option<Observation> = None; // newest point with ts <= t
        let mut b: Option<Observation> = None; // oldest point with ts >= t
        let mut lo: u32 = 0;
        let mut hi = st.obs_count - 1;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let slot = (oldest + mid) % st.cardinality;
            let Some(obs) = env
                .storage()
                .persistent()
                .get::<_, Observation>(&DataKey::Obs(id, slot))
            else {
                // Should not happen: every slot in [oldest, oldest + obs_count)
                // contains a real observation. Fall back to linear scan.
                return Err(Error::ObservationTooOld);
            };
            if obs.ts <= t {
                a = Some(obs);
                lo = mid + 1;
            } else {
                b = Some(obs);
                hi = mid - 1;
            }
        }
        // If the newest ring slot was archived, the live edge still brackets
        // `t` from above; it is always at least as new as every observation.
        if b.is_none_or(|p| st.last_ts < p.ts) {
            b = Some(Observation {
                ts: st.last_ts,
                cumulative: st.price_cumulative,
            });
        }
        let Some(a) = a else {
            return Err(Error::ObservationTooOld);
        };
        let Some(b) = b else {
            return Err(Error::ObservationTooOld);
        };
        if a.ts == t {
            return Ok(a.cumulative);
        }
        if b.ts == t {
            return Ok(b.cumulative);
        }
        // Chord interpolation: exact between adjacent observations (the
        // accumulator is linear on each interval, slope = the price that
        // held), an approximation across a lost slot.
        let interp = b
            .cumulative
            .checked_sub(a.cumulative)
            .and_then(|d| d.checked_mul((t - a.ts) as i128))
            .ok_or(Error::Overflow)?
            / (b.ts - a.ts) as i128;
        a.cumulative.checked_add(interp).ok_or(Error::Overflow)
    }

    /// Debug-build check of the share-count invariant
    /// `reserve_<side> + outstanding_<side> == sets_minted`.
    ///
    /// Only valid while no collateral has left the market (`paid_out == 0`
    /// and the LP unclaimed), which is exactly every Open market plus a
    /// final one nobody redeemed from yet: redeeming a losing-side position
    /// (payout 0) burns outstanding shares without a matching payout, so
    /// after the first payout collateral conservation is tracked by
    /// `paid_out` instead and enforced by `finalize_market`'s checked
    /// residual. Exercised on create / buy / sell and in the tests.
    fn debug_assert_share_invariant(m: &Market, settle: &SettleState) {
        if settle.paid_out == 0 && !m.lp_claimed {
            debug_assert_eq!(m.reserve_yes + settle.outstanding_yes, m.sets_minted);
            debug_assert_eq!(m.reserve_no + settle.outstanding_no, m.sets_minted);
        }
    }

    // ----- market directories (#25) -----------------------------------------
    // Counter-indexed persistent entries (see `DataKey`). Every write
    // TTL-extends the entries it touches with BUMP_THRESHOLD/BUMP_TO. An
    // archived directory entry MUST be restored (soroban-cli ledger entry
    // restore) before any transaction that swap-removes through it, or the
    // removal would read a missing slot mid-transition — the `docs/
    // architecture.md` directory section documents this restore requirement,
    // and the wave-issue 14 keeper covers live entries.

    fn dir_write(env: &Env, key: &DataKey, value: &u64) {
        env.storage().persistent().set(key, value);
        ttl::bump_persistent(env, key, ttl::long_lived_target(env));
    }

    fn dir_write_u32(env: &Env, key: &DataKey, value: u32) {
        env.storage().persistent().set(key, &value);
        ttl::bump_persistent(env, key, ttl::long_lived_target(env));
    }

    /// Generic O(1) swap-remove over a `count / at(i) / reverse(id)` key
    /// family: move the last entry into the removed slot, shrink the count,
    /// delete the vacated slot. `i == last` skips the moved-entry writes.
    /// A no-op when the item has no reverse key (never indexed, e.g. a legacy
    /// market created before the upgrade — `rebuild_open_index` is the admin
    /// path that adds those back). A reverse key without its `at(last)` slot
    /// means that slot was archived: it must be restored before the
    /// transition runs (see the directory notes in docs/architecture.md),
    /// and this traps with `DirectoryEntryArchived` rather than corrupting
    /// the directory.
    fn dir_remove<F, G>(env: &Env, count_key: DataKey, at: F, rev: G, idx_key: DataKey)
    where
        F: Fn(u32) -> DataKey,
        G: Fn(u64) -> DataKey,
    {
        let i: u32 = match env.storage().persistent().get(&idx_key) {
            Some(i) => i,
            None => return,
        };
        let n: u32 = env.storage().persistent().get(&count_key).unwrap_or(0);
        let last = n - 1;
        if i != last {
            let moved: u64 = env
                .storage()
                .persistent()
                .get(&at(last))
                .unwrap_or_else(|| panic_with_error!(env, Error::DirectoryEntryArchived));
            Self::dir_write(env, &at(i), &moved);
            Self::dir_write_u32(env, &rev(moved), i);
        }
        env.storage().persistent().remove(&at(last));
        env.storage().persistent().remove(&idx_key);
        Self::dir_write_u32(env, &count_key, last);
    }

    fn open_add(env: &Env, id: u64) {
        let n: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::OpenCount)
            .unwrap_or(0u32);
        Self::dir_write(env, &DataKey::OpenAt(n), &id);
        Self::dir_write_u32(env, &DataKey::OpenIndex(id), n);
        Self::dir_write_u32(env, &DataKey::OpenCount, n + 1);
    }

    fn open_remove(env: &Env, id: u64) {
        Self::dir_remove(
            env,
            DataKey::OpenCount,
            DataKey::OpenAt,
            DataKey::OpenIndex,
            DataKey::OpenIndex(id),
        );
    }

    fn category_add(env: &Env, category: Category, id: u64) {
        let n: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::CategoryCount(category))
            .unwrap_or(0u32);
        Self::dir_write(env, &DataKey::CategoryAt(category, n), &id);
        Self::dir_write_u32(env, &DataKey::CategoryCount(category), n + 1);
    }

    fn holder_add(env: &Env, holder: &Address, id: u64) {
        let n: u32 = env
            .storage()
            .persistent()
            .get(&DataKey::HolderCount(holder.clone()))
            .unwrap_or(0u32);
        Self::dir_write(env, &DataKey::HolderAt(holder.clone(), n), &id);
        Self::dir_write_u32(env, &DataKey::HolderIndex(holder.clone(), id), n);
        Self::dir_write_u32(env, &DataKey::HolderCount(holder.clone()), n + 1);
    }

    fn holder_remove(env: &Env, holder: &Address, id: u64) {
        Self::dir_remove(
            env,
            DataKey::HolderCount(holder.clone()),
            |i| DataKey::HolderAt(holder.clone(), i),
            |item| DataKey::HolderIndex(holder.clone(), item),
            DataKey::HolderIndex(holder.clone(), id),
        );
    }

    /// `start..start+len` of a `count / at(i)` directory, `len =
    /// min(limit, MAX_PAGE)` clamped to the remaining entries. Reads only
    /// TTL-extend the entries they touch.
    fn dir_page<F>(env: &Env, count: u32, at: F, start: u32, limit: u32) -> Vec<u64>
    where
        F: Fn(u32) -> DataKey,
    {
        let mut out = Vec::new(env);
        if start >= count {
            return out;
        }
        let want = limit.min(MAX_PAGE);
        let end = (start + want).min(count);
        let mut i = start;
        while i < end {
            let key = at(i);
            if let Some(id) = env.storage().persistent().get::<_, u64>(&key) {
                ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
                out.push_back(id);
            }
            i += 1;
        }
        out
    }

    fn load_fee_terms(env: &Env, id: u64) -> Option<FeeTerms> {
        let key = DataKey::FeeTerms(id);
        let terms = env.storage().persistent().get(&key);
        if terms.is_some() {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
        }
        terms
    }

    fn save_fee_terms(env: &Env, id: u64, terms: &FeeTerms) {
        let key = DataKey::FeeTerms(id);
        env.storage().persistent().set(&key, terms);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }
    // ----- #21 cost-basis void refunds --------------------------------------
    //
    // Every one of these is a no-op (or a single storage read that misses) for
    // a market without a `CostBasis` policy entry, which is what keeps
    // `HalfPerShare` markets — including all pre-upgrade ones — bit-for-bit
    // unchanged in storage.
    //
    // The invariant they maintain is `Σ basis_h + basis_LP == sets_minted`,
    // where `basis_LP` is not stored but *is* `sets_minted − Σ basis_h`: every
    // path that moves collateral across the pool boundary changes `sets_minted`
    // by exactly the amount it changes one holder's basis (`+q.net` on a buy,
    // `-q.gross` on a sell, `+seed_amount` at creation), so the identity holds
    // at every step by construction. Deleting a basis with its emptied position
    // hands its unrecovered positive part to the LP, which the identity absorbs.

    fn load_void_policy(env: &Env, id: u64) -> VoidPolicy {
        env.storage()
            .persistent()
            .get(&DataKey::VoidPolicy(id))
            .unwrap_or(VoidPolicy::HalfPerShare)
    }

    fn save_void_policy(env: &Env, id: u64, policy: &VoidPolicy) {
        let key = DataKey::VoidPolicy(id);
        env.storage().persistent().set(&key, policy);
        env.storage()
            .persistent()
            .extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
    }

    /// The holder's signed basis, 0 when absent. Never extends or creates an
    /// entry: `add_basis` is the only writer.
    fn load_basis(env: &Env, id: u64, holder: &Address) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::CostBasis(id, holder.clone()))
            .unwrap_or(0)
    }

    fn load_basis_total(env: &Env, id: u64) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::BasisTotal(id))
            .unwrap_or(0)
    }

    fn save_basis_total(env: &Env, id: u64, total: i128) {
        let key = DataKey::BasisTotal(id);
        if total <= 0 {
            env.storage().persistent().remove(&key);
        } else {
            env.storage().persistent().set(&key, &total);
            env.storage()
                .persistent()
                .extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
        }
    }

    fn load_void_snapshot_opt(env: &Env, id: u64) -> Option<VoidSnapshot> {
        let key = DataKey::VoidSnapshot(id);
        let snapshot = env.storage().persistent().get(&key);
        if snapshot.is_some() {
            env.storage()
                .persistent()
                .extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
        }
        snapshot
    }

    fn save_void_snapshot(env: &Env, id: u64, snapshot: &VoidSnapshot) {
        let key = DataKey::VoidSnapshot(id);
        env.storage().persistent().set(&key, snapshot);
        env.storage()
            .persistent()
            .extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
    }

    /// Applies `delta` to a `CostBasis` holder's basis and keeps
    /// `DataKey::BasisTotal` exact. `position_empty` mirrors `save_position`:
    /// an emptied position takes its entry with it, so what it was owed falls
    /// back to the LP. Does nothing at all for `HalfPerShare` markets.
    fn add_basis(
        env: &Env,
        id: u64,
        holder: &Address,
        delta: i128,
        position_empty: bool,
    ) -> Result<(), Error> {
        if Self::load_void_policy(env, id) != VoidPolicy::CostBasis {
            return Ok(());
        }
        let before = Self::load_basis(env, id, holder);
        let after = before.checked_add(delta).ok_or(Error::Overflow)?;
        let key = DataKey::CostBasis(id, holder.clone());
        if position_empty || after == 0 {
            env.storage().persistent().remove(&key);
        } else {
            env.storage().persistent().set(&key, &after);
            env.storage()
                .persistent()
                .extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
        }
        let counted = if position_empty { 0 } else { after.max(0) };
        let total = Self::load_basis_total(env, id)
            .checked_sub(before.max(0))
            .and_then(|t| t.checked_add(counted))
            .ok_or(Error::Overflow)?;
        Self::save_basis_total(env, id, total);
        Ok(())
    }

    /// Drops a redeemed holder's basis entry (issue #21). Called on every
    /// `redeem`, including of a resolved market, so a `CostBasis` market cannot
    /// accumulate entries for positions that no longer exist.
    fn clear_basis(env: &Env, id: u64, holder: &Address) -> Result<(), Error> {
        if Self::load_void_policy(env, id) != VoidPolicy::CostBasis {
            return Ok(());
        }
        let before = Self::load_basis(env, id, holder);
        if before == 0 {
            return Ok(());
        }
        env.storage()
            .persistent()
            .remove(&DataKey::CostBasis(id, holder.clone()));
        let total = Self::load_basis_total(env, id)
            .checked_sub(before.max(0))
            .ok_or(Error::Overflow)?;
        Self::save_basis_total(env, id, total);
        Ok(())
    }

    /// The slice of `from`'s basis that moves with `amount` of its
    /// `held_before` shares: `floor(basis * amount / held_before)`, or 0 when
    /// the basis is not positive (see `transfer_position`).
    fn transferable_basis(
        env: &Env,
        id: u64,
        from: &Address,
        amount: i128,
        held_before: i128,
    ) -> Result<i128, Error> {
        if Self::load_void_policy(env, id) != VoidPolicy::CostBasis {
            return Ok(0);
        }
        let basis = Self::load_basis(env, id, from);
        if basis <= 0 {
            return Ok(0);
        }
        Ok(math::mul_div_floor(basis, amount, held_before)?)
    }

    // ----- #22 event-driven early close -------------------------------------
    //
    // A halt is sidecar state, not a `Market` field: `Market`'s XDR is decoded by
    // resolver, treasury and router out of vendored copies of this contract's
    // wasm that the repo pins by sha256, so adding a field would need a blob
    // rebuild that cannot be performed here (the same reason as #21). The one
    // behavioural consequence is that `close_time` stays the *nominal* close and
    // every consumer that cares about the real one has to go through
    // `effective_close` / the new views.

    /// The recorded halt instant, `None` when the market was never halted.
    fn load_early_close(env: &Env, id: u64) -> Option<u64> {
        let key = DataKey::EarlyClose(id);
        let at: Option<u64> = env.storage().persistent().get(&key);
        if at.is_some() {
            env.storage()
                .persistent()
                .extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
        }
        at
    }

    fn save_early_close(env: &Env, id: u64, effective_at: u64) {
        let key = DataKey::EarlyClose(id);
        env.storage().persistent().set(&key, &effective_at);
        env.storage()
            .persistent()
            .extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
    }

    /// When trading really ends: an early halt can only move the close
    /// *earlier*, so the effective close is the minimum. Clamped defensively —
    /// `halt_trading` already refuses `effective_at > close_time`, and a halt
    /// must never extend a market's life.
    fn effective_close(env: &Env, id: u64, m: &Market) -> u64 {
        match Self::load_early_close(env, id) {
            Some(at) if at < m.close_time => at,
            _ => m.close_time,
        }
    }

    /// Timestamp of the last accepted trade, 0 when the market has never
    /// traded. Read by `halt_trading` to anchor the disclosed late-trade window
    /// and exposed as `get_last_trade_at` for the backend.
    fn load_last_trade(env: &Env, id: u64) -> u64 {
        env.storage()
            .persistent()
            .get(&DataKey::LastTrade(id))
            .unwrap_or(0)
    }

    fn save_last_trade(env: &Env, id: u64) {
        let key = DataKey::LastTrade(id);
        env.storage()
            .persistent()
            .set(&key, &env.ledger().timestamp());
        env.storage()
            .persistent()
            .extend_ttl(&key, BUMP_THRESHOLD, BUMP_TO);
    }

    fn load_fee_terms(env: &Env, id: u64) -> Option<FeeTerms> {
        let key = DataKey::FeeTerms(id);
        let terms = env.storage().persistent().get(&key);
        if terms.is_some() {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
        }
        terms
    }

    fn save_fee_terms(env: &Env, id: u64, terms: &FeeTerms) {
        let key = DataKey::FeeTerms(id);
        env.storage().persistent().set(&key, terms);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }

    fn load_sweep_terms(env: &Env, id: u64) -> Option<SweepTerms> {
        let key = DataKey::SweepTerms(id);
        let terms = env.storage().persistent().get(&key);
        if terms.is_some() {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
        }
        terms
    }

    fn save_sweep_terms(env: &Env, id: u64, terms: &SweepTerms) {
        let key = DataKey::SweepTerms(id);
        env.storage().persistent().set(&key, terms);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }

    /// Resolves `finalize_market`'s effective destinations for `id`,
    /// applying the legacy fallback documented on `SweepTerms` for a market
    /// created before that entry existed (issue #372): `residual_recipient
    /// = FeeTerms.recipient` (or the live treasury) and `lp_expiry =
    /// SweepToResidual`, which reproduces the pre-#372 behaviour exactly.
    fn sweep_destinations(env: &Env, id: u64) -> Result<(Address, Address, LpExpiryPolicy), Error> {
        let fee_recipient = match Self::load_fee_terms(env, id) {
            Some(t) => t.recipient,
            None => {
                // For legacy markets without FeeTerms, use the creator as
                // the fee recipient rather than the live treasury, so that
                // upheld dispute bonds pay the snapshotted recipient.
                let creator = Self::instance_get(env, &DataKey::Admin)?;
                creator
            },
        };
        Ok(match Self::load_sweep_terms(env, id) {
            Some(terms) => (fee_recipient, terms.residual_recipient, terms.lp_expiry),
            None => (
                fee_recipient.clone(),
                fee_recipient,
                LpExpiryPolicy::SweepToResidual,
            ),
        })
    }

    fn load_lp_fees(env: &Env, id: u64) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::LpFees(id))
            .unwrap_or(0)
    }

    /// Removing the entry at zero keeps storage from growing with dust.
    fn save_lp_fees(env: &Env, id: u64, amount: i128) {
        let key = DataKey::LpFees(id);
        if amount <= 0 {
            env.storage().persistent().remove(&key);
        } else {
            env.storage().persistent().set(&key, &amount);
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
        }
    }

    /// Splits a trade `fee` per the market's snapshotted `FeeTerms` (legacy
    /// markets: everything to the protocol), records the LP portion under
    /// `LpFees(id)` and returns the protocol portion for `fees_accrued`.
    /// Must be called once per trade, never recomputed later.
    fn accrue_fees(env: &Env, id: u64, fee: i128) -> Result<i128, Error> {
        let (protocol, lp) = match Self::load_fee_terms(env, id) {
            Some(t) => math::split_fee(fee, t.protocol_share_bps)?,
            None => (fee, 0),
        };
        if lp > 0 {
            let current = Self::load_lp_fees(env, id);
            Self::save_lp_fees(env, id, current.checked_add(lp).ok_or(Error::Overflow)?);
        }
        Ok(protocol)
    }

    fn load_breaker(env: &Env, id: u64) -> Option<BreakerConfig> {
        let key = DataKey::Breaker(id);
        let cfg: Option<BreakerConfig> = env.storage().persistent().get(&key);
        if cfg.is_some() {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
        }
        cfg
    }

    fn save_breaker(env: &Env, id: u64, cfg: &BreakerConfig) {
        let key = DataKey::Breaker(id);
        env.storage().persistent().set(&key, cfg);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }

    /// The market's own `BreakerV2`, or the legacy `BreakerConfig`
    /// synthesised with `anchor = LedgerOpen` (issue #373), or `None` if
    /// the market has neither (never checked, as before #373).
    fn load_breaker_v2(env: &Env, id: u64) -> Option<BreakerConfigV2> {
        let key = DataKey::BreakerV2(id);
        let cfg: Option<BreakerConfigV2> = env.storage().persistent().get(&key);
        if cfg.is_some() {
            ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
            return cfg;
        }
        Self::load_breaker(env, id).map(|legacy| BreakerConfigV2 {
            max_impact_bps: legacy.max_impact_bps,
            band_bps: legacy.band_bps,
            anchor: BandAnchor::LedgerOpen,
            min_twap_obs: 0,
        })
    }

    fn save_breaker_v2(env: &Env, id: u64, cfg: &BreakerConfigV2) {
        let key = DataKey::BreakerV2(id);
        env.storage().persistent().set(&key, cfg);
        ttl::bump_persistent(env, &key, ttl::long_lived_target(env));
    }

    /// Runs the market's snapshotted breakers against a quote's
    /// outcome-relative post-trade reserves. Absent entry (legacy market) or
    /// an all-zero config means no checks.
    ///
    /// Both failures abort the whole invocation, so any event describing the
    /// trip would be rolled back with it — this contract therefore emits
    /// **no** breaker event. The error code (`PriceImpactTooHigh` /
    /// `PriceBandExceeded`) in the transaction result, and the
    /// `would_trip` / `breaker_check` views, are the observability path.
    fn check_breakers(
        env: &Env,
        id: u64,
        m: &Market,
        outcome: Outcome,
        new_outcome_reserve: i128,
        new_other_reserve: i128,
    ) -> Result<(), Error> {
        let cfg = match Self::load_breaker_v2(env, id) {
            Some(c) => c,
            None => return Ok(()),
        };
        if cfg.max_impact_bps == 0 && cfg.band_bps == 0 {
            return Ok(());
        }
        let pre = math::price_yes_bps(m.reserve_yes, m.reserve_no)?;
        let post = math::price_after(
            matches!(outcome, Outcome::Yes),
            new_outcome_reserve,
            new_other_reserve,
        )?;
        // `>`, not `>=`: a trade that moves exactly max_impact_bps passes.
        if cfg.max_impact_bps > 0 && (post - pre).abs() > cfg.max_impact_bps as i128 {
            return Err(Error::PriceImpactTooHigh);
        }
        if cfg.band_bps > 0 {
            let (anchor, source) = Self::band_anchor(env, id, m, pre, &cfg, true);
            if (post - anchor as i128).abs() > cfg.band_bps as i128 {
                return Err(Error::PriceBandExceeded);
            }
            // Under a TWAP anchor, the original per-ledger bound still
            // applies too (issue #373): a tighter, single-ledger-spike
            // check that catches what the slower-moving TWAP cannot yet.
            if matches!(source, AnchorSource::Twap) {
                let ledger_ref = Self::band_ref(env, id, pre);
                if (post - ledger_ref as i128).abs() > cfg.band_bps as i128 {
                    return Err(Error::PriceBandExceeded);
                }
            }
        }
        Ok(())
    }

    /// The band reference for the current ledger: the price at the ledger's
    /// first trade (== the ledger-open price, because no trade earlier this
    /// ledger succeeded), written to short-TTL temporary storage. A missing
    /// or stale entry means "new ledger", which is safe: the reference
    /// becomes the current price.
    fn band_ref(env: &Env, id: u64, pre_price: i128) -> u32 {
        let key = DataKey::Band(id);
        let seq = env.ledger().sequence();
        if let Some(state) = env.storage().temporary().get::<_, BandState>(&key) {
            if state.ledger_seq == seq {
                return state.ref_price_bps;
            }
        }
        let reference = pre_price as u32;
        env.storage().temporary().set(
            &key,
            &BandState {
                ledger_seq: seq,
                ref_price_bps: reference,
            },
        );
        env.storage().temporary().extend_ttl(&key, 1, 16);
        reference
    }

    /// Same reference `band_ref` would return, without writing it — for
    /// read-only previews (`breaker_check`), which must not themselves set
    /// the ledger's `LedgerOpen` reference ahead of a real trade.
    fn peek_band_ref(env: &Env, id: u64, pre_price: i128) -> u32 {
        env.storage()
            .temporary()
            .get::<_, BandState>(&DataKey::Band(id))
            .filter(|s| s.ledger_seq == env.ledger().sequence())
            .map(|s| s.ref_price_bps)
            .unwrap_or(pre_price as u32)
    }

    /// Resolves the band's reference price for this trade (issue #373).
    /// `LedgerOpen` is `band_ref`/`peek_band_ref` directly. `Twap(window)`
    /// anchors to the market's own time-weighted average instead, falling
    /// back to `LedgerOpen` when it is not yet trustworthy: too few ring
    /// observations, or a window reaching before the oldest one (a fresh
    /// market, or one whose ring genuinely does not cover `window` yet).
    /// Never bricks trading and never silently disables the band — the
    /// fallback is always itself a real, checked anchor.
    fn band_anchor(
        env: &Env,
        id: u64,
        m: &Market,
        pre: i128,
        cfg: &BreakerConfigV2,
        write: bool,
    ) -> (u32, AnchorSource) {
        if let BandAnchor::Twap(window) = cfg.anchor {
            if let Some(st) = Self::load_oracle_opt(env, id, m.close_time) {
                if st.obs_count >= cfg.min_twap_obs {
                    let now = env.ledger().timestamp();
                    if let Ok(t) = Self::twap_between_raw(
                        env,
                        id,
                        &st,
                        m.close_time,
                        now.saturating_sub(window),
                        now,
                    ) {
                        return (t, AnchorSource::Twap);
                    }
                }
            }
        }
        let reference = if write {
            Self::band_ref(env, id, pre)
        } else {
            Self::peek_band_ref(env, id, pre)
        };
        (reference, AnchorSource::LedgerOpen)
    }

    /// Shared arithmetic for `twap`/`twap_between`/`band_anchor`: the
    /// time-weighted average YES price in bps between `start` and `end`
    /// (each clamped to `close_time`, issue #374), floored.
    fn twap_between_raw(
        env: &Env,
        id: u64,
        st: &OracleStateV2,
        close_time: u64,
        start: u64,
        end: u64,
    ) -> Result<u32, Error> {
        let span = end.saturating_sub(start);
        if span == 0 {
            return Err(Error::InvalidAmount);
        }
        let cum_end = Self::observe_at(env, id, st, close_time, end)?;
        let cum_start = Self::observe_at(env, id, st, close_time, start)?;
        let delta = cum_end.checked_sub(cum_start).ok_or(Error::Overflow)?;
        Ok((delta / span as i128) as u32)
    }

    /// The post-trade YES price in bps a `Buy`/`Sell` of this size would
    /// produce right now, shared by `breaker_check` and `would_trip`.
    fn post_price_for(m: &Market, outcome: Outcome, side: TradeSide) -> Result<i128, Error> {
        match side {
            TradeSide::Buy(collateral_in) => {
                let (r_bought, r_other) = Self::reserves_for(m, outcome);
                let q = math::calc_buy(r_bought, r_other, collateral_in, m.fee_bps)?;
                Ok(math::price_after(
                    matches!(outcome, Outcome::Yes),
                    q.new_reserve_bought,
                    q.new_reserve_other,
                )?)
            }
            TradeSide::Sell(collateral_out) => {
                let (r_sold, r_other) = Self::reserves_for(m, outcome);
                let q = math::calc_sell(r_sold, r_other, collateral_out, m.fee_bps)?;
                Ok(math::price_after(
                    matches!(outcome, Outcome::Yes),
                    q.new_reserve_sold,
                    q.new_reserve_other,
                )?)
            }
        }
    }
}

#[cfg(test)]
mod test {
    extern crate std;

    use super::*;
    use soroban_sdk::{
        testutils::{
            storage::Persistent as _, Address as _, Events as _, Ledger, MockAuth, MockAuthInvoke,
        },
        token::{Client as TokenClient, StellarAssetClient},
        Event as _, IntoVal,
    };

    /// Minimal contract used to exercise the resolver/treasury wiring
    /// handshake: it reports a `market_core` address exactly like the real
    /// resolver and treasury do.
    #[contract]
    pub struct MockWiringPeer;

    #[contractimpl]
    impl MockWiringPeer {
        pub fn __constructor(env: Env, core: Address) {
            env.storage()
                .instance()
                .set(&soroban_sdk::symbol_short!("core"), &core);
        }

        pub fn market_core(env: Env) -> Address {
            env.storage()
                .instance()
                .get(&soroban_sdk::symbol_short!("core"))
                .unwrap()
        }
    }

    fn register_wiring_peer(env: &Env, client: &MarketCoreClient) -> Address {
        env.register(MockWiringPeer, (client.address.clone(),))
    }

    fn setup_market() -> (
        Env,
        MarketCoreClient<'static>,
        Address,
        Address,
        Address,
        Address,
    ) {
        setup_market_full(10_000u32, None)
    }

    fn setup_market_full(
        protocol_share_bps: u32,
        breaker: Option<BreakerConfig>,
    ) -> (
        Env,
        MarketCoreClient<'static>,
        Address,
        Address,
        Address,
        Address,
    ) {
        let env = Env::default();
        env.mock_all_auths();

        let admin = Address::generate(&env);
        let treasury = Address::generate(&env);
        let resolver = Address::generate(&env);
        let creator = Address::generate(&env);
        let trader = Address::generate(&env);

        let collateral = env.register_stellar_asset_contract_v2(admin.clone());
        let collateral_client = StellarAssetClient::new(&env, &collateral.address());
        collateral_client.mint(&creator, &10_000_000_000_i128);
        collateral_client.mint(&trader, &10_000_000_000_i128);

        let contract_id = env.register(
            MarketCore,
            MarketCoreArgs::__constructor(
                &admin,
                &collateral.address(),
                &treasury,
                &resolver,
                &100u32,
                &protocol_share_bps,
            ),
        );
        let client = MarketCoreClient::new(&env, &contract_id);
        if let Some(b) = breaker {
            client.set_default_breaker(&b);
        }

        (env, client, creator, trader, resolver, collateral.address())
    }

    /// One 100 USDC market seeded at the given opening probability.
    fn new_market(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        initial_yes_bps: u32,
    ) -> u64 {
        client.create_market(
            creator,
            &BytesN::from_array(env, &[42u8; 32]),
            &BytesN::from_array(env, &[142u8; 32]),
            &String::from_str(env, "ipfs://test-market"),
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &initial_yes_bps,
        )
    }

    fn lp_fees_stored(env: &Env, client: &MarketCoreClient, market_id: u64) -> i128 {
        let contract = client.address.clone();
        env.as_contract(&contract, || {
            env.storage()
                .persistent()
                .get::<DataKey, i128>(&DataKey::LpFees(market_id))
                .unwrap_or(0)
        })
    }

    fn remove_side_entry(env: &Env, client: &MarketCoreClient, key: DataKey) {
        let contract = client.address.clone();
        env.as_contract(&contract, || {
            env.storage().persistent().remove(&key);
        });
    }

    #[test]
    fn create_market_sets_initial_price() {
        let (env, client, creator, _, _, _) = setup_market();
        let question_hash = BytesN::from_array(&env, &[1u8; 32]);
        let resolution_hash = BytesN::from_array(&env, &[101u8; 32]);
        let meta_uri = String::from_str(&env, "ipfs://market-1");

        let market_id = client.create_market(
            &creator,
            &question_hash,
            &resolution_hash,
            &meta_uri,
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &6800u32,
        );

        assert_eq!(market_id, 0);
        assert_eq!(client.market_count(), 1);

        let market = client.get_market(&market_id);
        assert_eq!(market.category, Category::Crypto);
        assert_eq!(market.status, MarketStatus::Open);
        assert!(client.get_price(&market_id, &Outcome::Yes) > 6000);
    }

    #[test]
    fn buy_moves_price_and_redeem_after_resolution() {
        let (env, client, creator, trader, _, _) = setup_market();
        let question_hash = BytesN::from_array(&env, &[2u8; 32]);
        let resolution_hash = BytesN::from_array(&env, &[102u8; 32]);
        let meta_uri = String::from_str(&env, "ipfs://market-2");
        let market_id = client.create_market(
            &creator,
            &question_hash,
            &resolution_hash,
            &meta_uri,
            &Category::Macro,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );

        let price_before = client.get_price(&market_id, &Outcome::Yes);
        let shares_out = client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert!(shares_out > 0);
        let price_after = client.get_price(&market_id, &Outcome::Yes);
        assert!(price_after > price_before);

        let close_time = client.get_market(&market_id).close_time;
        env.ledger().set_timestamp(close_time + 1);
        client.resolve(&market_id, &Outcome::Yes);

        let payout = client.redeem(&trader, &market_id);
        assert!(payout > 0);
        assert_eq!(client.get_position(&market_id, &trader).yes, 0);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #6)")]
    fn rejects_close_time_in_the_past() {
        let (env, client, creator, _, _, _) = setup_market();
        client.create_market(
            &creator,
            &BytesN::from_array(&env, &[3u8; 32]),
            &BytesN::from_array(&env, &[103u8; 32]),
            &String::from_str(&env, "ipfs://invalid-close"),
            &Category::Other,
            &env.ledger().timestamp(),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #5)")]
    fn rejects_probability_outside_bounds() {
        let (env, client, creator, _, _, _) = setup_market();
        client.create_market(
            &creator,
            &BytesN::from_array(&env, &[4u8; 32]),
            &BytesN::from_array(&env, &[104u8; 32]),
            &String::from_str(&env, "ipfs://invalid-probability"),
            &Category::Other,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &9901u32,
        );
    }

    #[test]
    fn sell_returns_collateral_and_reduces_position() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[5u8; 32]),
            &BytesN::from_array(&env, &[105u8; 32]),
            &String::from_str(&env, "ipfs://sell"),
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );

        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let balance_before = token.balance(&trader);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let position_before = client.get_position(&market_id, &trader);

        let shares_sold = client.sell(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10_000_000_i128),
            &client.quote_sell(&market_id, &Outcome::Yes, &(10_000_000_i128)),
        );

        let position_after = client.get_position(&market_id, &trader);
        assert!(shares_sold > 0);
        assert_eq!(position_before.yes - position_after.yes, shares_sold);
        assert!(token.balance(&trader) > balance_before - 10 * 10_000_000_i128);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #12)")]
    fn sell_rejects_excessive_share_slippage() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[6u8; 32]),
            &BytesN::from_array(&env, &[106u8; 32]),
            &String::from_str(&env, "ipfs://sell-slippage"),
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        let required = client.quote_sell(&market_id, &Outcome::Yes, &(10_000_000_i128));
        client.sell(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10_000_000_i128),
            &(required - 1),
        );
    }

    #[test]
    fn void_market_allows_creator_to_claim_pool_remainder() {
        let (env, client, creator, _, _, collateral) = setup_market();
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[7u8; 32]),
            &BytesN::from_array(&env, &[107u8; 32]),
            &String::from_str(&env, "ipfs://void"),
            &Category::Geopolitics,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );

        client.void_market(&market_id);
        assert_eq!(client.get_market(&market_id).status, MarketStatus::Void);

        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&creator);
        let payout = client.claim_pool_remainder(&market_id);
        assert!(payout > 0);
        assert_eq!(token.balance(&creator), before + payout);
        assert!(client.get_market(&market_id).lp_claimed);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #17)")]
    fn creator_cannot_claim_pool_remainder_twice() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[8u8; 32]),
            &BytesN::from_array(&env, &[108u8; 32]),
            &String::from_str(&env, "ipfs://claim-once"),
            &Category::Other,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
        client.void_market(&market_id);
        client.claim_pool_remainder(&market_id);
        client.claim_pool_remainder(&market_id);
    }

    #[test]
    fn sweep_fees_transfers_accrued_fees_to_treasury() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[9u8; 32]),
            &BytesN::from_array(&env, &[109u8; 32]),
            &String::from_str(&env, "ipfs://fees"),
            &Category::Macro,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        let accrued = client.get_market(&market_id).fees_accrued;
        assert!(accrued > 0);

        let treasury = client.get_config().treasury;
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let treasury_before = token.balance(&treasury);
        assert_eq!(client.sweep_fees(&market_id), accrued);
        assert_eq!(token.balance(&treasury), treasury_before + accrued);
        assert_eq!(client.get_market(&market_id).fees_accrued, 0);
        assert_eq!(client.sweep_fees(&market_id), 0);
    }

    #[test]
    fn create_market_commits_to_resolution_hash() {
        let (env, client, creator, _, _, _) = setup_market();
        let resolution_hash = BytesN::from_array(&env, &[200u8; 32]);
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[10u8; 32]),
            &resolution_hash,
            &String::from_str(&env, "ipfs://commitment"),
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
        assert_eq!(
            client.get_market(&market_id).resolution_hash,
            resolution_hash
        );
    }

    #[test]
    fn wrong_caller_cannot_use_admin_functions() {
        let (env, client, _, trader, _, _) = setup_market();
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "set_paused",
                    args: (true,).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_set_paused(&true)
            .is_err());
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "set_default_fee_bps",
                    args: (200u32,).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_set_default_fee_bps(&200u32)
            .is_err());
    }

    #[test]
    fn wrong_caller_cannot_resolve_market() {
        let (env, client, creator, _, _, _) = setup_market();
        let not_resolver = Address::generate(&env);
        let market_id = client.create_market(
            &creator,
            &BytesN::from_array(&env, &[11u8; 32]),
            &BytesN::from_array(&env, &[111u8; 32]),
            &String::from_str(&env, "ipfs://wrong-resolver"),
            &Category::Other,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        );
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &not_resolver,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "resolve",
                    args: (market_id, Outcome::Yes).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_resolve(&market_id, &Outcome::Yes)
            .is_err());
    }

    // ----- #8: fee recipient snapshot + protocol/LP fee split ---------------

    #[test]
    fn fee_recipient_snapshotted_at_creation() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        let original_treasury = client.get_config().treasury;

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let accrued = client.get_market(&market_id).fees_accrued;
        assert!(accrued > 0);

        // Changing the contract-wide treasury must not redirect fees the
        // market already committed to the treasury of creation time.
        let replacement = register_wiring_peer(&env, &client);
        client.propose_treasury(&replacement);
        client.accept_treasury();

        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&original_treasury);
        assert_eq!(client.sweep_fees(&market_id), accrued);
        assert_eq!(token.balance(&original_treasury), before + accrued);
        assert_eq!(token.balance(&replacement), 0);
    }

    #[test]
    fn lp_fees_accrue_and_claimable_before_finality() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(5000, None);
        let market_id = new_market(&env, &client, &creator, 5000);

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        // 1% of 10 USDC, split 50/50.
        assert_eq!(client.get_market(&market_id).fees_accrued, 500_000);
        assert_eq!(lp_fees_stored(&env, &client, market_id), 500_000);

        // LP fees are claimable before finality — unlike the pool remainder.
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&creator);
        assert_eq!(client.claim_lp_fees(&market_id), 500_000);
        assert_eq!(token.balance(&creator), before + 500_000);
        assert_eq!(lp_fees_stored(&env, &client, market_id), 0);
        assert_eq!(client.claim_lp_fees(&market_id), 0);
    }

    #[test]
    fn claim_pool_remainder_includes_lp_fees() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(5000, None);
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let lp_fees = lp_fees_stored(&env, &client, market_id);
        assert!(lp_fees > 0);

        client.void_market(&market_id);
        let m = client.get_market(&market_id);
        let expected_pool = (m.reserve_yes + m.reserve_no) / 2; // void pays half

        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&creator);
        let payout = client.claim_pool_remainder(&market_id);
        assert_eq!(payout, expected_pool + lp_fees);
        assert_eq!(token.balance(&creator), before + payout);
        assert_eq!(lp_fees_stored(&env, &client, market_id), 0);
    }

    #[test]
    fn protocol_plus_lp_equals_total_fee() {
        let (env, client, creator, trader, _, _) = setup_market_full(3333, None);
        let market_id = new_market(&env, &client, &creator, 5000);

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        // Fee is exactly 1_000_000; split 3333/6667 rounds the protocol's
        // ceil so the two parts always sum to the fee.
        let accrued = client.get_market(&market_id).fees_accrued;
        let lp = lp_fees_stored(&env, &client, market_id);
        assert_eq!(accrued, 333_300);
        assert_eq!(lp, 666_700);
        assert_eq!(accrued + lp, 1_000_000);
    }

    #[test]
    fn legacy_market_without_fee_terms_uses_current_treasury() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        // Simulate a market created before FeeTerms existed.
        remove_side_entry(&env, &client, DataKey::FeeTerms(market_id));

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let accrued = client.get_market(&market_id).fees_accrued;
        assert!(accrued > 0);
        // No terms: the whole fee stays on the protocol side.
        assert_eq!(lp_fees_stored(&env, &client, market_id), 0);

        let replacement = register_wiring_peer(&env, &client);
        client.propose_treasury(&replacement);
        client.accept_treasury();
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&replacement);
        assert_eq!(client.sweep_fees(&market_id), accrued);
        assert_eq!(token.balance(&replacement), before + accrued);
    }

    #[test]
    fn wrong_caller_cannot_set_protocol_fee_share() {
        let (env, client, _, trader, _, _) = setup_market();
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "set_protocol_fee_share_bps",
                    args: (2500u32,).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_set_protocol_fee_share_bps(&2500u32)
            .is_err());
    }

    #[test]
    fn wrong_caller_cannot_claim_lp_fees() {
        let (env, client, creator, trader, _, _) = setup_market_full(5000, None);
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert!(lp_fees_stored(&env, &client, market_id) > 0);

        let attacker = Address::generate(&env);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &attacker,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "claim_lp_fees",
                    args: (market_id,).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_claim_lp_fees(&market_id)
            .is_err());
    }

    #[test]
    fn wiring_and_split_change_emit_events() {
        let (env, client, _, _, _, _) = setup_market();
        // `env.events().all()` reports the last invocation's events only, so
        // each setter must publish exactly one event in its own invocation.
        client.propose_treasury(&register_wiring_peer(&env, &client));
        assert_eq!(env.events().all().events().len(), 1);
        client.set_protocol_fee_share_bps(&2500u32);
        assert_eq!(env.events().all().events().len(), 1);
        assert_eq!(client.get_config().protocol_fee_share_bps, 2500);
        assert_eq!(
            client.try_set_protocol_fee_share_bps(&10_001u32),
            Err(Ok(Error::InvalidFee))
        );
    }

    // ----- #61: resolver/treasury wiring handshake --------------------------

    #[test]
    fn resolver_wiring_handshake_updates_config() {
        let (env, client, _, _, _, _) = setup_market();
        let peer = register_wiring_peer(&env, &client);
        client.propose_resolver(&peer);
        client.accept_resolver();
        assert_eq!(client.get_config().resolver, peer);
    }

    #[test]
    fn treasury_wiring_handshake_updates_config() {
        let (env, client, _, _, _, _) = setup_market();
        let peer = register_wiring_peer(&env, &client);
        client.propose_treasury(&peer);
        client.accept_treasury();
        assert_eq!(client.get_config().treasury, peer);
    }

    #[test]
    fn accept_resolver_requires_a_pending_proposal() {
        let (_env, client, _, _, _, _) = setup_market();
        assert_eq!(
            client.try_accept_resolver(),
            Err(Ok(Error::NoPendingWiring))
        );
    }

    #[test]
    fn accept_resolver_rejects_peer_for_another_core() {
        let (env, client, _, _, _, _) = setup_market();
        // A contract that serves a *different* market-core must not be able
        // to wire itself in.
        let other_core = Address::generate(&env);
        let peer = env.register(MockWiringPeer, (other_core,));
        client.propose_resolver(&peer);
        assert_eq!(client.try_accept_resolver(), Err(Ok(Error::InvalidWiring)));
    }

    #[test]
    fn accept_treasury_rejects_peer_for_another_core() {
        let (env, client, _, _, _, _) = setup_market();
        let other_core = Address::generate(&env);
        let peer = env.register(MockWiringPeer, (other_core,));
        client.propose_treasury(&peer);
        assert_eq!(client.try_accept_treasury(), Err(Ok(Error::InvalidWiring)));
    }

    #[test]
    fn propose_resolver_requires_admin() {
        let (env, client, _, trader, _, _) = setup_market();
        let peer = register_wiring_peer(&env, &client);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "propose_resolver",
                    args: (peer.clone(),).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_propose_resolver(&peer)
            .is_err());
    }

    // ----- #10: price-impact and per-ledger price-band breakers -------------

    /// Measures how many bps a 10 USDC YES buy moves the YES price on a
    /// fresh 100 USDC market — exactly the impact a breaker must allow.
    fn measure_impact_10_usdc(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        trader: &Address,
    ) -> u32 {
        let market_id = new_market(env, client, creator, 5000);
        let before = client.get_price(&market_id, &Outcome::Yes);
        client.buy(
            trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        client.get_price(&market_id, &Outcome::Yes) - before
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #21)")]
    fn impact_cap_rejects_large_buy() {
        let (env, client, creator, trader, _, _) = setup_market();
        let impact = measure_impact_10_usdc(&env, &client, &creator, &trader);
        assert!(impact > 0);
        client.set_default_breaker(&BreakerConfig {
            max_impact_bps: impact - 1,
            band_bps: 0,
        });
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
    }

    #[test]
    fn impact_cap_allows_exact_bound() {
        let (env, client, creator, trader, _, _) = setup_market();
        let impact = measure_impact_10_usdc(&env, &client, &creator, &trader);
        client.set_default_breaker(&BreakerConfig {
            max_impact_bps: impact,
            band_bps: 0,
        });
        let market_id = new_market(&env, &client, &creator, 5000);
        // A trade that moves exactly max_impact_bps passes.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert_eq!(client.get_price(&market_id, &Outcome::Yes), 5000 + impact);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #22)")]
    fn band_trips_on_cumulative_moves_within_ledger() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 500,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        // First trade: ~470 bps from the ledger-open reference, inside band.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        // Second trade moves ~420 bps on its own — each trade individually
        // fits the band, but the cumulative move from the ledger's first
        // price (~890 bps) does not.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
    }

    #[test]
    fn band_resets_next_ledger() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 500,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        assert_eq!(client.breaker_state(&market_id), None);

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let first_ledger_price = client.get_price(&market_id, &Outcome::Yes);
        assert_eq!(
            client.breaker_state(&market_id),
            Some(BandState {
                ledger_seq: env.ledger().sequence(),
                ref_price_bps: 5000,
            })
        );

        // On the next ledger the band re-anchors to the current price, so the
        // same second buy that trips within one ledger now passes.
        env.ledger()
            .set_sequence_number(env.ledger().sequence() + 1);
        assert_eq!(client.breaker_state(&market_id), None);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert_eq!(
            client.breaker_state(&market_id),
            Some(BandState {
                ledger_seq: env.ledger().sequence(),
                ref_price_bps: first_ledger_price,
            })
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #22)")]
    fn band_trips_on_downward_sell() {
        let (env, client, creator, _, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 500,
            }),
        );
        // Seeded at 68%: the creator holds the leftover YES shares and can
        // sell enough to move the price down far more than the band.
        let market_id = new_market(&env, &client, &creator, 6800);
        client.sell(
            &creator,
            &market_id,
            &Outcome::Yes,
            &(20 * 10_000_000_i128),
            &i128::MAX,
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #22)")]
    fn band_trips_on_no_side_buy() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 500,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        // Buying NO moves YES's price down, so the band must trip on the
        // absolute move regardless of which outcome is bought.
        client.buy(
            &trader,
            &market_id,
            &Outcome::No,
            &(20 * 10_000_000_i128),
            &0_i128,
        );
    }

    #[test]
    fn breaker_disabled_when_zero() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 0,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        // The snapshot exists but an all-zero config disables all checks.
        assert_eq!(
            client.breaker_config(&market_id),
            Some(BreakerConfig {
                max_impact_bps: 0,
                band_bps: 0,
            })
        );
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(20 * 10_000_000_i128),
            &0_i128,
        );
    }

    #[test]
    fn legacy_market_without_breaker_unaffected() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 100,
                band_bps: 0,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        // Simulate a market created before breakers existed: no snapshot, so
        // even trades that would trip the default are allowed.
        remove_side_entry(&env, &client, DataKey::Breaker(market_id));
        assert_eq!(client.breaker_config(&market_id), None);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(20 * 10_000_000_i128),
            &0_i128,
        );
    }

    #[test]
    fn set_default_breaker_rejects_invalid_configs() {
        let (_env, client, _, _, _, _) = setup_market();
        // A band narrower than the impact cap could lock trading.
        assert_eq!(
            client.try_set_default_breaker(&BreakerConfig {
                max_impact_bps: 200,
                band_bps: 100,
            }),
            Err(Ok(Error::InvalidAmount))
        );
        assert_eq!(
            client.try_set_default_breaker(&BreakerConfig {
                max_impact_bps: 10_001,
                band_bps: 0,
            }),
            Err(Ok(Error::InvalidAmount))
        );
        assert_eq!(
            client.try_set_default_breaker(&BreakerConfig {
                max_impact_bps: 100,
                band_bps: 100,
            }),
            Ok(Ok(()))
        );
        assert_eq!(
            client.try_set_default_breaker(&BreakerConfig {
                max_impact_bps: 0,
                band_bps: 500,
            }),
            Ok(Ok(()))
        );
    }

    #[test]
    fn wrong_caller_cannot_set_default_breaker() {
        let (env, client, _, trader, _, _) = setup_market();
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "set_default_breaker",
                    args: (BreakerConfig {
                        max_impact_bps: 100,
                        band_bps: 0,
                    },)
                        .into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_set_default_breaker(&BreakerConfig {
                max_impact_bps: 100,
                band_bps: 0,
            })
            .is_err());
    }

    #[test]
    fn would_trip_previews_impact_cap() {
        let (env, client, creator, _, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 100,
                band_bps: 0,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        assert!(client.would_trip(&market_id, &Outcome::Yes, &(20 * 10_000_000_i128)));
        assert!(!client.would_trip(&market_id, &Outcome::Yes, &(1_000_000_i128)));
        // Read-only: previewing writes no band state.
        assert_eq!(client.breaker_state(&market_id), None);
    }

    // ----- Manipulation-resistant breaker band (#373) -----------------------

    #[test]
    fn breaker_config_v2_synthesizes_ledger_open_for_legacy_market() {
        let (env, client, creator, _, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 300,
                band_bps: 500,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        assert_eq!(
            client.breaker_config_v2(&market_id),
            Some(BreakerConfigV2 {
                max_impact_bps: 300,
                band_bps: 500,
                anchor: BandAnchor::LedgerOpen,
                min_twap_obs: 0,
            })
        );
    }

    #[test]
    fn set_default_breaker_v2_rejects_invalid_configs() {
        let (_, client, _, _, _, _) = setup_market();
        // band_bps < max_impact_bps (both non-zero).
        assert!(client
            .try_set_default_breaker_v2(&BreakerConfigV2 {
                max_impact_bps: 300,
                band_bps: 100,
                anchor: BandAnchor::LedgerOpen,
                min_twap_obs: 0,
            })
            .is_err());
        // Window below the 60-second floor.
        assert!(client
            .try_set_default_breaker_v2(&BreakerConfigV2 {
                max_impact_bps: 0,
                band_bps: 500,
                anchor: BandAnchor::Twap(59),
                min_twap_obs: 0,
            })
            .is_err());
        // Window above the 24-hour ceiling.
        assert!(client
            .try_set_default_breaker_v2(&BreakerConfigV2 {
                max_impact_bps: 0,
                band_bps: 500,
                anchor: BandAnchor::Twap(24 * 3_600 + 1),
                min_twap_obs: 0,
            })
            .is_err());
        // More observations than the ring can ever hold.
        assert!(client
            .try_set_default_breaker_v2(&BreakerConfigV2 {
                max_impact_bps: 0,
                band_bps: 500,
                anchor: BandAnchor::Twap(3_600),
                min_twap_obs: MAX_CARDINALITY + 1,
            })
            .is_err());
        // A valid config is accepted.
        client.set_default_breaker_v2(&BreakerConfigV2 {
            max_impact_bps: 300,
            band_bps: 500,
            anchor: BandAnchor::Twap(3_600),
            min_twap_obs: 1,
        });
    }

    #[test]
    fn twap_anchor_falls_back_to_ledger_open_when_insufficient_observations() {
        let (env, client, creator, _, _, _) = setup_market_full(10_000, None);
        client.set_default_breaker_v2(&BreakerConfigV2 {
            max_impact_bps: 0,
            band_bps: 9_000,
            anchor: BandAnchor::Twap(3_600),
            min_twap_obs: 5,
        });
        let market_id = new_market(&env, &client, &creator, 5000);
        // Freshly created: only the seed observation exists.
        let verdict = client.breaker_check(
            &market_id,
            &Outcome::Yes,
            &TradeSide::Buy(10 * 10_000_000_i128),
        );
        assert_eq!(verdict.anchor_source, AnchorSource::LedgerOpen);
    }

    #[test]
    fn would_trip_sell_matches_actual_sell_outcome() {
        let (env, client, creator, trader, _, _) = setup_market_full(
            10_000,
            Some(BreakerConfig {
                max_impact_bps: 500,
                band_bps: 0,
            }),
        );
        let market_id = new_market(&env, &client, &creator, 5000);
        // Build a position across many ledgers, each buy individually
        // under `max_impact_bps` (this breaker has no cumulative band, so
        // nothing about crossing ledgers matters here, only each call's
        // own impact).
        for _ in 0..20 {
            advance_ledgers(&env, ttl::LEDGER_SECS);
            client.buy(
                &trader,
                &market_id,
                &Outcome::Yes,
                &(5 * 10_000_000_i128),
                &0_i128,
            );
        }
        let held = client.get_position(&market_id, &trader).yes;

        // Selling a large chunk of the accumulated position in one call
        // moves the price by more than any single one of the building
        // buys did, and should trip the same impact cap.
        let big_sell = held / 2;
        assert!(client.would_trip_sell(&market_id, &Outcome::Yes, &big_sell));
        assert!(client
            .try_sell(&trader, &market_id, &Outcome::Yes, &big_sell, &i128::MAX)
            .is_err());

        let small_sell = 1_000_000_i128;
        assert!(!client.would_trip_sell(&market_id, &Outcome::Yes, &small_sell));
        client.sell(&trader, &market_id, &Outcome::Yes, &small_sell, &i128::MAX);
    }

    /// The core claim of issue #373: a TWAP anchor bounds a slow walk that
    /// never trips the original per-ledger reference, because that
    /// reference resets to wherever the price already is at the start of
    /// every ledger, while the TWAP lags behind and eventually catches up.
    #[test]
    fn twap_anchor_bounds_a_walk_that_ledger_open_would_allow() {
        let (env, client, creator, trader, _, _) = setup_market_full(10_000, None);
        let band_bps = 60u32;
        // Two bucket widths (`DEFAULT_BUCKET_SECS = 60`, issue #374): long
        // enough that the window reaches a second, frozen bucket once the
        // walk is past its first one, not just the single bucket still
        // being overwritten by the latest trade.
        let window = 120u64;

        client.set_default_breaker_v2(&BreakerConfigV2 {
            max_impact_bps: 0,
            band_bps,
            anchor: BandAnchor::LedgerOpen,
            min_twap_obs: 0,
        });
        let ledger_open_market = new_market(&env, &client, &creator, 5000);

        client.set_default_breaker_v2(&BreakerConfigV2 {
            max_impact_bps: 0,
            band_bps,
            anchor: BandAnchor::Twap(window),
            min_twap_obs: 1,
        });
        let twap_market = new_market(&env, &client, &creator, 5000);

        let step = 2_000_000_i128;
        let mut twap_tripped = false;
        for i in 0..150u32 {
            advance_ledgers(&env, ttl::LEDGER_SECS);
            assert!(
                client
                    .try_buy(&trader, &ledger_open_market, &Outcome::Yes, &step, &0_i128)
                    .is_ok(),
                "step {i}: the per-ledger reference resets every ledger, so a \
                 per-step move that stays under band_bps must never trip"
            );
            if !twap_tripped
                && client
                    .try_buy(&trader, &twap_market, &Outcome::Yes, &step, &0_i128)
                    .is_err()
            {
                twap_tripped = true;
            }
        }
        assert!(
            twap_tripped,
            "a sustained walk bounded only by the per-ledger reference must \
             eventually deviate from its own TWAP by more than band_bps"
        );
    }

    // ----- #12: deadlines and limit prices ----------------------------------

    #[test]
    #[should_panic(expected = "Error(Contract, #19)")]
    fn buy_v2_rejects_after_deadline() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        env.ledger().set_timestamp(1_000);
        client.buy_v2(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
            &0u32,
            &999u64,
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #20)")]
    fn buy_v2_rejects_worse_than_limit() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        let deadline = env.ledger().timestamp();
        // Average fill price incl. fee is ~5289 bps; limit 5000 must reject.
        client.buy_v2(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
            &5000u32,
            &deadline,
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #20)")]
    fn sell_v2_rejects_below_limit() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let deadline = env.ledger().timestamp();
        let max_shares = client.quote_sell(&market_id, &Outcome::Yes, &(5 * 10_000_000_i128));
        // Average execution price is ~5302 bps; limit 6000 must reject.
        client.sell_v2(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(5 * 10_000_000_i128),
            &max_shares,
            &6000u32,
            &deadline,
        );
    }

    #[test]
    fn buy_v2_matches_buy_when_unbounded() {
        let (env, client, creator, trader, _, _) = setup_market();
        let v2_market = new_market(&env, &client, &creator, 5000);
        let legacy_market = new_market(&env, &client, &creator, 5000);
        // deadline == now passes (only a strictly later timestamp expires),
        // and limit 0 disables the price bound.
        let deadline = env.ledger().timestamp();

        let shares_v2 = client.buy_v2(
            &trader,
            &v2_market,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
            &0u32,
            &deadline,
        );
        let shares_legacy = client.buy(
            &trader,
            &legacy_market,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert_eq!(shares_v2, shares_legacy);
        assert_eq!(
            client.get_price(&v2_market, &Outcome::Yes),
            client.get_price(&legacy_market, &Outcome::Yes)
        );

        let out = 5 * 10_000_000_i128;
        let max_v2 = client.quote_sell(&v2_market, &Outcome::Yes, &out);
        let max_legacy = client.quote_sell(&legacy_market, &Outcome::Yes, &out);
        let sold_v2 = client.sell_v2(
            &trader,
            &v2_market,
            &Outcome::Yes,
            &out,
            &max_v2,
            &0u32,
            &deadline,
        );
        let sold_legacy = client.sell(&trader, &legacy_market, &Outcome::Yes, &out, &max_legacy);
        assert_eq!(sold_v2, sold_legacy);
        assert_eq!(
            client.get_price(&v2_market, &Outcome::Yes),
            client.get_price(&legacy_market, &Outcome::Yes)
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #4)")]
    fn buy_v2_rejects_limit_above_bps() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        let deadline = env.ledger().timestamp();
        client.buy_v2(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
            &20_000u32,
            &deadline,
        );
    }

    // ----- #13: transferable positions and LP role --------------------------

    #[test]
    fn market_view_and_positions_reflect_close_out() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert_eq!(client.get_market_view(&market_id).lifecycle, Lifecycle::Open);

        env.ledger().set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        assert_eq!(client.get_market_view(&market_id).lifecycle, Lifecycle::Final);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline);
        client.finalize_market(&market_id);

        assert!(client.is_closed(&market_id));
        let view = client.get_market_view(&market_id);
        assert_eq!(view.lifecycle, Lifecycle::Closed);
        assert_eq!(client.get_position(&market_id, &trader), Position { yes: 0, no: 0 });
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #40)")]
    fn transfer_position_rejected_after_close_out() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        env.ledger().set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline);
        client.finalize_market(&market_id);
        client.transfer_position(
            &trader,
            &Address::generate(&env),
            &market_id,
            &Outcome::Yes,
            &1_i128,
        );
    }

    #[test]
    fn purge_closed_positions_removes_entries_and_rejects_open() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        assert_eq!(
            client.try_purge_closed_positions(&market_id, &soroban_sdk::vec![&env, trader.clone()]),
            Err(Ok(Error::NotFinal))
        );
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        env.ledger().set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline);
        client.finalize_market(&market_id);
        assert_eq!(
            client.purge_closed_positions(&market_id, &soroban_sdk::vec![&env, trader.clone()]),
            1
        );
    }

    #[test]
    fn transfer_position_moves_shares_and_preserves_invariant() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        let receiver = Address::generate(&env);
        let moved = 100_000_000_i128;
        client.transfer_position(&trader, &receiver, &market_id, &Outcome::Yes, &moved);

        let a = client.get_position(&market_id, &trader);
        let b = client.get_position(&market_id, &receiver);
        assert_eq!(b.yes, moved);
        let m = client.get_market(&market_id);
        // reserve_yes + Σ positions == sets_minted, always.
        assert_eq!(m.reserve_yes + a.yes + b.yes, m.sets_minted);

        // Transfers spend no collateral, so the pause does not block them.
        client.set_paused(&true);
        client.transfer_position(&trader, &receiver, &market_id, &Outcome::Yes, &1_i128);
        assert_eq!(client.get_position(&market_id, &receiver).yes, moved + 1);
    }

    #[test]
    fn transfer_position_removes_empty_entry() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let held = client.get_position(&market_id, &trader).yes;

        let receiver = Address::generate(&env);
        client.transfer_position(&trader, &receiver, &market_id, &Outcome::Yes, &held);
        assert_eq!(
            client.get_position(&market_id, &trader),
            Position { yes: 0, no: 0 }
        );

        let contract = client.address.clone();
        let raw = env.as_contract(&contract, || {
            env.storage()
                .persistent()
                .get::<DataKey, Position>(&DataKey::Position(market_id, trader.clone()))
        });
        assert_eq!(raw, None);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #13)")]
    fn transfer_position_rejects_insufficient_shares() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let held = client.get_position(&market_id, &trader).yes;
        client.transfer_position(
            &trader,
            &Address::generate(&env),
            &market_id,
            &Outcome::Yes,
            &(held + 1),
        );
    }

    #[test]
    fn transfer_position_rejects_invalid_destinations() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let receiver = Address::generate(&env);
        assert_eq!(
            client.try_transfer_position(&trader, &trader, &market_id, &Outcome::Yes, &1_i128),
            Err(Ok(Error::InvalidAmount))
        );
        // The contract address would burn the shares: redeem needs the
        // holder's auth, so shares held by the contract are unreachable.
        assert_eq!(
            client.try_transfer_position(
                &trader,
                &client.address,
                &market_id,
                &Outcome::Yes,
                &1_i128
            ),
            Err(Ok(Error::InvalidAmount))
        );
        assert_eq!(
            client.try_transfer_position(&trader, &receiver, &market_id, &Outcome::Yes, &0_i128),
            Err(Ok(Error::InvalidAmount))
        );
    }

    #[test]
    fn wrong_caller_cannot_transfer_position() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        let attacker = Address::generate(&env);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &attacker,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "transfer_position",
                    args: (
                        trader.clone(),
                        attacker.clone(),
                        market_id,
                        Outcome::Yes,
                        1_i128
                    )
                        .into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_transfer_position(&trader, &attacker, &market_id, &Outcome::Yes, &1_i128)
            .is_err());
    }

    #[test]
    fn transfer_lp_then_new_creator_claims() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(5000, None);
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        client.void_market(&market_id);

        let successor = Address::generate(&env);
        client.transfer_lp(&market_id, &successor);
        assert_eq!(client.get_market(&market_id).creator, successor);

        let m = client.get_market(&market_id);
        let expected_pool = (m.reserve_yes + m.reserve_no) / 2;
        let lp_fees = lp_fees_stored(&env, &client, market_id);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&successor);
        let payout = client.claim_pool_remainder(&market_id);
        assert_eq!(payout, expected_pool + lp_fees);
        assert_eq!(token.balance(&successor), before + payout);
    }

    #[test]
    fn wrong_caller_cannot_transfer_lp() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        let attacker = Address::generate(&env);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &attacker,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "transfer_lp",
                    args: (market_id, attacker.clone()).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_transfer_lp(&market_id, &attacker)
            .is_err());
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #17)")]
    fn transfer_lp_rejected_after_claim() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.void_market(&market_id);
        client.claim_pool_remainder(&market_id);
        client.transfer_lp(&market_id, &Address::generate(&env));
    }

    // ----- TTL policy ------------------------------------------------------

    /// Advances both clocks together, as they move on a real network
    /// (one ledger per `ttl::LEDGER_SECS`).
    fn advance_ledgers(env: &Env, secs: u64) {
        assert_eq!(secs % ttl::LEDGER_SECS, 0);
        env.ledger()
            .set_sequence_number(env.ledger().sequence() + (secs / ttl::LEDGER_SECS) as u32);
        env.ledger().set_timestamp(env.ledger().timestamp() + secs);
    }

    fn persistent_ttl(env: &Env, contract: &Address, key: &DataKey) -> u32 {
        env.as_contract(contract, || env.storage().persistent().get_ttl(key))
    }

    fn create_market_closing_in(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        secs_from_now: u64,
    ) -> u64 {
        client.create_market(
            creator,
            &BytesN::from_array(env, &[21u8; 32]),
            &BytesN::from_array(env, &[121u8; 32]),
            &String::from_str(env, "ipfs://ttl-policy"),
            &Category::Other,
            &(env.ledger().timestamp() + secs_from_now),
            &(100 * 10_000_000_i128),
            &5000u32,
        )
    }

    #[test]
    fn market_entry_survives_until_close_plus_horizon() {
        let (env, client, creator, _, _, _) = setup_market();
        // Current network limits: persistent entries may live at most 180
        // days; the minimum is deliberately left low so the measured TTL is
        // the contract's own bump, not the network floor.
        env.ledger().set_max_entry_ttl(3_110_400);
        env.ledger().set_min_persistent_entry_ttl(4_096);

        let market_id = create_market_closing_in(&env, &client, &creator, 90 * ttl::DAY_SECS);
        let key = DataKey::MarketHot(market_id);
        // 90 days to close + the 90-day settlement horizon, at the 180-day cap.
        assert!(persistent_ttl(&env, &client.address, &key) >= 3_110_399);

        // The old fixed 60-day bump let the entry die at day 60, twenty days
        // before this market could even close. Lay idle past that, then past
        // close, and resolution must still work.
        advance_ledgers(&env, 80 * ttl::DAY_SECS);
        assert!(persistent_ttl(&env, &client.address, &key) > 0);
        advance_ledgers(&env, 11 * ttl::DAY_SECS);

        client.resolve(&market_id, &Outcome::Yes);
        assert_eq!(
            client.get_market(&market_id).status,
            MarketStatus::Resolved(Outcome::Yes)
        );
    }

    #[test]
    fn position_ttl_tracks_close_time() {
        let (env, client, creator, trader, _, _) = setup_market();
        env.ledger().set_max_entry_ttl(3_110_400);
        env.ledger().set_min_persistent_entry_ttl(4_096);

        let short = create_market_closing_in(&env, &client, &creator, 10 * ttl::DAY_SECS);
        let long = create_market_closing_in(&env, &client, &creator, 100 * ttl::DAY_SECS);
        client.buy(
            &trader,
            &short,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        client.buy(
            &trader,
            &long,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        let short_ttl = persistent_ttl(
            &env,
            &client.address,
            &DataKey::Position(short, trader.clone()),
        );
        let long_ttl = persistent_ttl(
            &env,
            &client.address,
            &DataKey::Position(long, trader.clone()),
        );

        // 10 days to close + 90-day horizon = 100 days.
        assert_eq!(short_ttl, 100 * ttl::DAY_IN_LEDGERS);
        // 100 days to close exceeds the 180-day cap only together with the
        // horizon, so the long market is clamped at the maximum.
        assert!(long_ttl >= 3_110_399);
        assert!(long_ttl > short_ttl);
    }

    /// Regression for issue #371: once a market finalizes, its own entries
    /// must follow the redemption deadline (which can be far beyond
    /// `close_time + SETTLEMENT_HORIZON_SECS`), not the Open-market
    /// formula. The old fixed formula let a market with the default
    /// 365-day horizon archive before its holders could redeem.
    #[test]
    fn finalized_market_ttl_follows_redemption_deadline() {
        let (env, client, creator, trader, _, _) = setup_market();
        // Raised well past the real network cap so the redemption-deadline
        // target (365 days out) is actually observable instead of being
        // clamped to the same value as the stale close-relative one.
        env.ledger().set_max_entry_ttl(400 * ttl::DAY_IN_LEDGERS);
        env.ledger().set_min_persistent_entry_ttl(4_096);

        let market_id = create_market_closing_in(&env, &client, &creator, 10 * ttl::DAY_SECS);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let market_key = DataKey::Market(market_id);
        let pos_key = DataKey::Position(market_id, trader.clone());

        // While Open: close + 90-day settlement horizon, unchanged from
        // before #371.
        assert_eq!(
            persistent_ttl(&env, &client.address, &market_key),
            100 * ttl::DAY_IN_LEDGERS
        );

        advance_ledgers(&env, 10 * ttl::DAY_SECS + ttl::LEDGER_SECS);
        client.resolve(&market_id, &Outcome::Yes);
        let resolved_at = env.ledger().timestamp();
        let deadline = client.redeem_deadline(&market_id).unwrap();
        assert_eq!(deadline, resolved_at + DEFAULT_REDEEM_HORIZON_SECS);
        let expected_target = ((deadline - resolved_at + ttl::DEADLINE_MARGIN_SECS)
            / ttl::LEDGER_SECS) as u32;

        // `resolve` already re-bumps the `Market`/`Settle` entries toward
        // the deadline, with no separate touch needed.
        assert_eq!(
            persistent_ttl(&env, &client.address, &market_key),
            expected_target
        );
        assert_eq!(
            persistent_ttl(&env, &client.address, &DataKey::Settle(market_id)),
            expected_target
        );
        // The position is extended lazily (positions are not enumerable
        // on-chain): it still carries its stale Open-market TTL...
        assert_eq!(
            persistent_ttl(&env, &client.address, &pos_key),
            100 * ttl::DAY_IN_LEDGERS - (10 * ttl::DAY_IN_LEDGERS + 1)
        );
        // ...until the permissionless `extend_market_ttl` reaches it.
        let extended =
            client.extend_market_ttl(&market_id, &soroban_sdk::vec![&env, trader.clone()]);
        assert_eq!(extended, 3); // Market + Settle + the one listed holder
        assert_eq!(
            persistent_ttl(&env, &client.address, &pos_key),
            expected_target
        );

        // A touch right at the deadline must still extend past it (the
        // margin, not just whatever the shrinking target leaves).
        env.ledger().set_timestamp(deadline);
        client.extend_market_ttl(&market_id, &soroban_sdk::vec![&env, trader.clone()]);
        assert!(
            persistent_ttl(&env, &client.address, &market_key) as u64 * ttl::LEDGER_SECS
                >= ttl::DEADLINE_MARGIN_SECS
        );
    }

    #[test]
    fn extend_market_ttl_rejects_over_cap_and_skips_missing_holders() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        let stranger = Address::generate(&env);

        // Only `trader` holds a position; `stranger` costs an existence
        // check and nothing else.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let extended = client.extend_market_ttl(
            &market_id,
            &soroban_sdk::vec![&env, trader.clone(), stranger.clone()],
        );
        assert_eq!(extended, 3); // Market + Settle + trader's Position

        let too_many: Vec<Address> = (0..(MAX_TTL_BATCH + 1))
            .map(|_| Address::generate(&env))
            .collect::<std::vec::Vec<_>>()
            .into_iter()
            .fold(Vec::new(&env), |mut v, a| {
                v.push_back(a);
                v
            });
        assert_eq!(
            client.try_extend_market_ttl(&market_id, &too_many),
            Err(Ok(Error::BatchTooLarge))
        );
    }

    // ----- Outstanding shares + redemption deadline (#14) ------------------

    fn create_market_with(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        yes_bps: u32,
        close_in_secs: u64,
    ) -> u64 {
        client.create_market(
            creator,
            &BytesN::from_array(env, &[41u8; 32]),
            &BytesN::from_array(env, &[141u8; 32]),
            &String::from_str(env, "ipfs://settle"),
            &Category::Macro,
            &(env.ledger().timestamp() + close_in_secs),
            &(100 * 10_000_000_i128),
            &yes_bps,
        )
    }

    /// `reserve_<side> + outstanding_<side> == sets_minted`, checked through
    /// the public views. Only meaningful while no payout has left the market
    /// (before any redeem/claim); afterwards collateral conservation is
    /// tracked by `paid_out` and enforced by `finalize_market`'s checked
    /// residual — see the settle tests below.
    fn assert_share_invariant(client: &MarketCoreClient, market_id: u64) {
        let m = client.get_market(&market_id);
        let s = client.settle_state(&market_id);
        assert_eq!(s.paid_out, 0, "payouts must be zero for this assertion");
        assert_eq!(m.reserve_yes + s.outstanding_yes, m.sets_minted);
        assert_eq!(m.reserve_no + s.outstanding_no, m.sets_minted);
    }

    #[test]
    fn invariant_reserve_plus_outstanding_equals_sets() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        assert_share_invariant(&client, market_id);

        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert_share_invariant(&client, market_id);
        client.buy(
            &trader,
            &market_id,
            &Outcome::No,
            &(7 * 10_000_000_i128),
            &0_i128,
        );
        assert_share_invariant(&client, market_id);

        client.sell(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(3 * 10_000_000_i128),
            &i128::MAX,
        );
        assert_share_invariant(&client, market_id);
        client.sell(
            &trader,
            &market_id,
            &Outcome::No,
            &(2 * 10_000_000_i128),
            &i128::MAX,
        );
        assert_share_invariant(&client, market_id);

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        assert_share_invariant(&client, market_id);
    }

    #[test]
    fn outstanding_tracks_buy_sell_redeem() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);

        let s0 = client.settle_state(&market_id);
        let m0 = client.get_market(&market_id);
        assert_eq!(s0.finalized_at, 0);
        assert_eq!(s0.horizon_secs, DEFAULT_REDEEM_HORIZON_SECS);
        assert_eq!(s0.paid_out, 0);
        assert!(!s0.closed);
        assert_eq!(client.redeem_deadline(&market_id), None);
        // The creator's seed shares count as user outstanding, not pool.
        assert_eq!(s0.outstanding_yes, m0.sets_minted - m0.reserve_yes);
        assert_eq!(s0.outstanding_no, 0);

        let bought = client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let s1 = client.settle_state(&market_id);
        assert_eq!(s1.outstanding_yes, s0.outstanding_yes + bought);

        let sold = client.sell(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(5 * 10_000_000_i128),
            &i128::MAX,
        );
        let s2 = client.settle_state(&market_id);
        assert_eq!(s2.outstanding_yes, s1.outstanding_yes - sold);

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let resolved_at = env.ledger().timestamp();
        assert_eq!(
            client.redeem_deadline(&market_id),
            Some(resolved_at + DEFAULT_REDEEM_HORIZON_SECS)
        );

        let trader_pos = client.get_position(&market_id, &trader);
        let creator_pos = client.get_position(&market_id, &creator);
        let trader_payout = client.redeem(&trader, &market_id);
        assert_eq!(trader_payout, trader_pos.yes);
        let s3 = client.settle_state(&market_id);
        assert_eq!(s3.outstanding_yes, s2.outstanding_yes - trader_pos.yes);
        assert_eq!(s3.paid_out, trader_payout);
        assert_eq!(s3.finalized_at, resolved_at);

        let creator_payout = client.redeem(&creator, &market_id);
        assert_eq!(creator_payout, creator_pos.yes);
        let s4 = client.settle_state(&market_id);
        assert_eq!(s4.outstanding_yes, 0);
        assert_eq!(s4.paid_out, trader_payout + creator_payout);

        // The LP remainder still sits in the pool until claimed.
        let before_claim = client.get_market(&market_id);
        let lp_payout = client.claim_pool_remainder(&market_id);
        assert_eq!(lp_payout, before_claim.reserve_yes);
        let s5 = client.settle_state(&market_id);
        assert_eq!(s5.paid_out, s4.paid_out + lp_payout);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #28)")]
    fn finalize_before_deadline_rejected() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline - 1);
        client.finalize_market(&market_id);
    }

    #[test]
    fn finalize_after_deadline_sweeps_exact_residual() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let trader2 = Address::generate(&env);
        StellarAssetClient::new(&env, &collateral).mint(&trader2, &10_000_000_000_i128);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);

        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        client.buy(
            &trader2,
            &market_id,
            &Outcome::No,
            &(7 * 10_000_000_i128),
            &0_i128,
        );

        // A void with a mix of odd positions: per-holder floors are what
        // leaves rounding dust behind.
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.void_market(&market_id);

        // One holder redeems before the deadline; the other never does.
        let trader_payout = client.redeem(&trader, &market_id);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);

        let m_before = client.get_market(&market_id);
        let s_before = client.settle_state(&market_id);
        let expected_unclaimed = (s_before.outstanding_yes + s_before.outstanding_no) / 2;
        let expected_lp = (m_before.reserve_yes + m_before.reserve_no) / 2;
        let expected_dust =
            m_before.sets_minted - s_before.paid_out - expected_unclaimed - expected_lp;
        assert!(expected_dust >= 0);
        let expected_swept =
            expected_dust + expected_unclaimed + expected_lp + m_before.fees_accrued;

        let balance_before = token.balance(&client.address);
        let treasury_before = token.balance(&client.get_config().treasury);
        let creator_before = token.balance(&creator);
        let swept = client.finalize_market(&market_id);

        // The sweep drains the market's entire balance — nothing stranded.
        assert_eq!(swept, expected_swept);
        assert_eq!(balance_before, swept);
        assert_eq!(token.balance(&client.address), 0);
        // Issue #372: the LP's own part (the unclaimed pool remainder, here
        // with no LP fees since `protocol_share_bps = 10_000`) is no longer
        // swept to the treasury with everything else — it follows the
        // default `PayLp` policy to the creator instead. Only the protocol
        // fees and the share/pool residual (expired user claims + dust)
        // still land on the treasury.
        assert_eq!(
            token.balance(&client.get_config().treasury),
            treasury_before + swept - expected_lp
        );
        assert_eq!(token.balance(&creator), creator_before + expected_lp);

        let m_after = client.get_market(&market_id);
        assert!(m_after.lp_claimed);
        assert_eq!(m_after.reserve_yes, 0);
        assert_eq!(m_after.reserve_no, 0);
        assert_eq!(m_after.fees_accrued, 0);
        let s_after = client.settle_state(&market_id);
        assert!(s_after.closed);
        assert_eq!(s_after.outstanding_yes, 0);
        assert_eq!(s_after.outstanding_no, 0);
        // `paid_out` keeps only the holder payouts that ever happened.
        assert_eq!(s_after.paid_out, trader_payout);

        // The never-redeemed holder is forfeit, not unpaid-but-pending.
        assert!(client.try_redeem(&trader2, &market_id).is_err());
    }

    /// Regression for issue #276: the LP claims a pool remainder that
    /// includes LP fees *before* the deadline. LP fees never entered
    /// `sets_minted`, so counting them in `paid_out` drove the finalize
    /// residual to `-lp_fees` and the market could never close.
    fn finalize_after_lp_fee_claim(void: bool) {
        // protocol_share_bps = 0: the whole trade fee goes to the LP.
        let (env, client, creator, trader, _, collateral) = setup_market_full(0, None);
        let trader2 = Address::generate(&env);
        StellarAssetClient::new(&env, &collateral).mint(&trader2, &10_000_000_000_i128);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);

        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        // Odd collateral amounts so the per-holder Void floors bite.
        client.buy(&trader, &market_id, &Outcome::Yes, &333_333_333_i128, &0_i128);
        client.buy(&trader2, &market_id, &Outcome::No, &77_777_777_i128, &0_i128);
        client.buy(&trader, &market_id, &Outcome::No, &12_345_678_i128, &0_i128);
        let lp_fees = lp_fees_stored(&env, &client, market_id);
        assert!(lp_fees > 0, "fees must accrue to the LP");

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        if void {
            client.void_market(&market_id);
        } else {
            client.resolve(&market_id, &Outcome::Yes);
        }
        let pos = client.get_position(&market_id, &trader);
        if void {
            assert_eq!((pos.yes + pos.no) % 2, 1, "want an odd void position");
        }

        // LP claims first (pool value + LP fees), then one holder redeems.
        let m = client.get_market(&market_id);
        let pool_value = if void {
            (m.reserve_yes + m.reserve_no) / 2
        } else {
            m.reserve_yes
        };
        let lp_payout = client.claim_pool_remainder(&market_id);
        assert_eq!(lp_payout, pool_value + lp_fees);
        assert_eq!(
            client.settle_state(&market_id).paid_out,
            pool_value,
            "LP fees must not be counted as share/pool collateral"
        );
        let trader_payout = client.redeem(&trader, &market_id);

        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);
        let m_before = client.get_market(&market_id);
        let s_before = client.settle_state(&market_id);
        assert_eq!(s_before.paid_out, pool_value + trader_payout);
        let balance_before = token.balance(&client.address);

        let swept = client.finalize_market(&market_id);

        // Nothing stranded: the sweep is the whole remaining balance.
        assert_eq!(swept, balance_before);
        assert_eq!(token.balance(&client.address), 0);
        let unclaimed = if void {
            (s_before.outstanding_yes + s_before.outstanding_no) / 2
        } else {
            s_before.outstanding_yes
        };
        let dust = m_before.sets_minted - s_before.paid_out - unclaimed;
        // Two redeeming legs (trader + LP): dust <= (2 + 1) / 2 = 1 for Void,
        // exactly 0 for Yes/No.
        if void {
            assert!((0..=1).contains(&dust), "dust={dust}");
        } else {
            assert_eq!(dust, 0);
        }
        assert_eq!(swept, dust + unclaimed + m_before.fees_accrued);
        assert!(client.settle_state(&market_id).closed);
    }

    #[test]
    fn finalize_succeeds_after_large_lp_fee_claim() {
        finalize_after_lp_fee_claim(true);
    }

    #[test]
    fn finalize_succeeds_after_lp_fee_claim_yes_market() {
        finalize_after_lp_fee_claim(false);
    }

    // ----- Finalization sweep split (#372) ----------------------------------

    /// Default policy (`PayLp`): the LP's part of the sweep (the unclaimed
    /// pool remainder plus LP fees) goes to the *current* creator — proven
    /// here across a `transfer_lp`, so it is not hard-wired to whoever
    /// created the market — while the treasury only gets the protocol fees
    /// and the share/pool residual. `finalize_preview` must match exactly.
    #[test]
    fn finalize_pays_lp_part_to_current_creator_by_default() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(0, None);
        let new_creator = Address::generate(&env);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);

        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let lp_fees = lp_fees_stored(&env, &client, market_id);
        assert!(lp_fees > 0, "protocol_share_bps = 0: all fee goes to the LP");
        client.transfer_lp(&market_id, &new_creator);

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.void_market(&market_id);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);

        let m = client.get_market(&market_id);
        let expected_lp_claim = (m.reserve_yes + m.reserve_no) / 2;
        let preview = client.finalize_preview(&market_id);
        assert_eq!(preview.lp_recipient, new_creator);
        assert_eq!(preview.lp_amount, expected_lp_claim + lp_fees);
        assert_eq!(
            preview.protocol_fees + preview.residual + preview.lp_amount,
            preview.swept
        );

        let treasury_before = token.balance(&client.get_config().treasury);
        let new_creator_before = token.balance(&new_creator);
        let swept = client.finalize_market(&market_id);
        assert_eq!(swept, preview.swept);
        assert_eq!(
            token.balance(&client.get_config().treasury),
            treasury_before + preview.protocol_fees + preview.residual
        );
        assert_eq!(
            token.balance(&new_creator),
            new_creator_before + preview.lp_amount
        );
    }

    /// Issue #351: the stored receipt says exactly what the events said.
    #[test]
    fn finalize_receipt_matches_event_amounts() {
        let (env, client, creator, trader, _, _) = setup_market_full(5_000, None);
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(&trader, &market_id, &Outcome::Yes, &100_000_001, &0);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.void_market(&market_id);
        env.ledger()
            .set_timestamp(client.redeem_deadline(&market_id).unwrap() + 1);
        assert_eq!(client.finalize_receipt(&market_id), None);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        assert_eq!(
            client.close_deadlines(&soroban_sdk::vec![&env, market_id, 99]),
            soroban_sdk::vec![&env, deadline, u64::MAX]
        );
        let swept = client.finalize_market(&market_id);
        let emitted = env
            .events()
            .all()
            .filter_by_contract(&client.address)
            .events()
            .to_vec();

        assert_eq!(
            client.close_deadlines(&soroban_sdk::vec![&env, market_id]),
            soroban_sdk::vec![&env, 0]
        );
        let r = client.finalize_receipt(&market_id).unwrap();
        assert_eq!(r.status, MarketStatus::Void);
        assert_eq!(r.swept, swept);
        assert!(r.protocol_fees > 0 && r.lp_fees > 0 && r.lp_claim > 0);
        assert_eq!(
            r.protocol_fees + r.unclaimed_user + r.dust + r.lp_claim + r.lp_fees,
            swept
        );
        let finalized = MarketFinalized {
            version: EVENT_VERSION,
            market_id,
            swept: r.swept,
            unclaimed_user: r.unclaimed_user,
            dust: r.dust,
        };
        let split = MarketFinalizedSplit {
            version: EVENT_VERSION,
            market_id,
            protocol_fees: r.protocol_fees,
            protocol_recipient: r.protocol_recipient,
            residual: r.unclaimed_user + r.dust,
            residual_recipient: r.residual_recipient,
            lp_amount: r.lp_claim + r.lp_fees,
            lp_recipient: r.lp_recipient,
        };
        assert_eq!(
            emitted,
            [
                finalized.to_xdr(&env, &client.address),
                split.to_xdr(&env, &client.address)
            ]
        );
    }

    /// `set_default_lp_expiry(SweepToResidual)` affects markets created
    /// after the call: the LP's part is folded into the residual recipient
    /// (the treasury here) instead of paid to the creator.
    #[test]
    fn finalize_sweep_to_residual_policy_skips_the_creator() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(0, None);
        client.set_default_lp_expiry(&LpExpiryPolicy::SweepToResidual);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);

        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert!(lp_fees_stored(&env, &client, market_id) > 0);
        assert_eq!(
            client.sweep_terms(&market_id).unwrap().lp_expiry,
            LpExpiryPolicy::SweepToResidual
        );

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.void_market(&market_id);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);

        let treasury_before = token.balance(&client.get_config().treasury);
        let creator_before = token.balance(&creator);
        let swept = client.finalize_market(&market_id);
        assert_eq!(
            token.balance(&client.get_config().treasury),
            treasury_before + swept
        );
        assert_eq!(token.balance(&creator), creator_before);
    }

    /// Golden test: a market created before `SweepTerms` existed finalizes
    /// exactly as it did before issue #372 — the entire sweep, LP part
    /// included, goes to the treasury, with no change to any deployed
    /// market's payout.
    #[test]
    fn legacy_market_without_sweep_terms_matches_pre_372_behavior() {
        let (env, client, creator, trader, _, collateral) = setup_market_full(0, None);
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);

        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        assert!(lp_fees_stored(&env, &client, market_id) > 0);
        remove_side_entry(&env, &client, DataKey::SweepTerms(market_id));

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.void_market(&market_id);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);

        assert!(client.sweep_terms(&market_id).is_none());
        let treasury_before = token.balance(&client.get_config().treasury);
        let creator_before = token.balance(&creator);
        let swept = client.finalize_market(&market_id);
        assert_eq!(
            token.balance(&client.get_config().treasury),
            treasury_before + swept
        );
        assert_eq!(token.balance(&creator), creator_before);
    }

    #[test]
    fn redeem_before_deadline_never_underpaid() {
        let (env, client, creator, trader, _, _) = setup_market();
        // Two identical markets: one is finalized after the deadline, the
        // other is finalized too — the redemptions in between must be paid
        // exactly the same in both worlds.
        let a = create_market_with(&env, &client, &creator, 6800, 60_000);
        let b = create_market_with(&env, &client, &creator, 6800, 60_000);
        for id in [a, b] {
            client.buy(
                &trader,
                &id,
                &Outcome::Yes,
                &(10 * 10_000_000_i128),
                &0_i128,
            );
        }
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&a, &Outcome::Yes);
        client.resolve(&b, &Outcome::Yes);

        let deadline_a = client.redeem_deadline(&a).unwrap();
        let payout_a = client.redeem(&trader, &a);
        let payout_b = client.redeem(&trader, &b);
        assert_eq!(payout_a, payout_b);
        assert!(payout_a > 0);

        // Now let both deadlines pass and finalize both.
        env.ledger().set_timestamp(deadline_a + 1);
        let swept_b = client.finalize_market(&b);
        let swept_a = client.finalize_market(&a);
        assert_eq!(swept_a, swept_b);
        // The redeemer's payout was never touched by the finalize.
        assert_eq!(client.settle_state(&a).paid_out, payout_a);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #29)")]
    fn redeem_after_close_rejected() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);
        client.finalize_market(&market_id);
        client.redeem(&trader, &market_id);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #29)")]
    fn claim_after_close_rejected() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);
        client.finalize_market(&market_id);
        client.claim_pool_remainder(&market_id);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #29)")]
    fn finalize_twice_rejected() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let deadline = client.redeem_deadline(&market_id).unwrap();
        env.ledger().set_timestamp(deadline + 1);
        client.finalize_market(&market_id);
        client.finalize_market(&market_id);
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #30)")]
    fn legacy_market_cannot_finalize() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        // Simulate a market created before `Settle` entries existed.
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .remove(&DataKey::Settle(market_id));
        });
        client.finalize_market(&market_id);
    }

    #[test]
    fn legacy_market_still_redeems_without_deadline() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .remove(&DataKey::Settle(market_id));
        });

        // No deadline, no finalize — but the old redemption paths keep working.
        assert_eq!(client.redeem_deadline(&market_id), None);
        assert!(client.try_settle_state(&market_id).is_err());
        let payout = client.redeem(&trader, &market_id);
        assert!(payout > 0);
        assert!(client.claim_pool_remainder(&market_id) > 0);
    }

    #[test]
    fn redeem_horizon_default_snapshot_and_bounds() {
        let (env, client, creator, _, _, _) = setup_market();
        let long_horizon = 200 * ttl::DAY_SECS;
        client.set_default_redeem_horizon(&long_horizon);
        assert!(client
            .try_set_default_redeem_horizon(&(100 * ttl::DAY_SECS))
            .is_err());
        assert!(client
            .try_set_default_redeem_horizon(&(2_000 * ttl::DAY_SECS))
            .is_err());

        let market_id = create_market_with(&env, &client, &creator, 5000, 60_000);
        assert_eq!(client.settle_state(&market_id).horizon_secs, long_horizon);
        assert_eq!(client.redeem_deadline(&market_id), None);

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&market_id, &Outcome::Yes);
        let resolved_at = env.ledger().timestamp();
        assert_eq!(
            client.redeem_deadline(&market_id),
            Some(resolved_at + long_horizon)
        );
    }

    #[test]
    fn wrong_caller_cannot_set_default_redeem_horizon() {
        let (env, client, _, trader, _, _) = setup_market();
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "set_default_redeem_horizon",
                    args: (365 * ttl::DAY_SECS,).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_set_default_redeem_horizon(&(365 * ttl::DAY_SECS))
            .is_err());
    }

    // ----- TWAP accumulator (#11) ------------------------------------------

    fn oracle_state(env: &Env, client: &MarketCoreClient, market_id: u64) -> OracleStateV2 {
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get::<_, OracleStateV2>(&DataKey::OracleV2(market_id))
                .unwrap()
        })
    }

    fn obs_at(
        env: &Env,
        client: &MarketCoreClient,
        market_id: u64,
        slot: u32,
    ) -> Option<Observation> {
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get::<_, Observation>(&DataKey::Obs(market_id, slot))
        })
    }

    #[test]
    fn twap_equals_spot_without_trades() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);
        let spot = client.get_price(&market_id, &Outcome::Yes);

        env.ledger().set_timestamp(3_600);
        // No trade yet: every second so far held the seeded price.
        assert_eq!(client.twap(&market_id, &3_600), spot);
        assert_eq!(client.twap(&market_id, &60), spot);
        assert_eq!(client.price_cumulative(&market_id), (spot as i128) * 3_600);
        assert_eq!(client.observe(&market_id, &1_800), (spot as i128) * 1_800);
    }

    #[test]
    fn twap_weights_by_time() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);

        env.ledger().set_timestamp(1_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let p_a = client.get_price(&market_id, &Outcome::Yes) as i128;

        env.ledger().set_timestamp(1_100);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(5 * 10_000_000_i128),
            &0_i128,
        );
        let p_b = client.get_price(&market_id, &Outcome::Yes) as i128;

        env.ledger().set_timestamp(1_400);
        // [1000, 1100) held p_a, [1100, 1400) held p_b (extrapolated past
        // the last trade). The first 1000 s of seeded price are outside the
        // window and must not contribute.
        let expected = (p_a * 100 + p_b * 300) / 400;
        assert_eq!(client.twap(&market_id, &400) as i128, expected);
        assert_eq!(client.twap(&market_id, &300), p_b as u32);
    }

    #[test]
    fn same_timestamp_trades_do_not_accumulate() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);

        env.ledger().set_timestamp(1_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let p1 = client.get_price(&market_id, &Outcome::Yes);
        let cum1 = client.price_cumulative(&market_id);
        let twap1 = client.twap(&market_id, &500);
        let st1 = oracle_state(&env, &client, market_id);
        assert_eq!(st1.obs_count, 2, "creation slot + first trade");
        assert_eq!(st1.obs_index, 1);

        // A second trade in the same ledger moves spot but must not write an
        // observation or advance the cumulative.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let p2 = client.get_price(&market_id, &Outcome::Yes);
        assert!(p2 > p1);

        let st2 = oracle_state(&env, &client, market_id);
        assert_eq!(st2.obs_count, 2);
        assert_eq!(st2.obs_index, 1);
        assert_eq!(st2.price_cumulative, st1.price_cumulative);
        assert_eq!(client.price_cumulative(&market_id), cum1);
        assert_eq!(client.twap(&market_id, &500), twap1);
    }

    #[test]
    fn manipulation_within_one_ledger_does_not_move_twap() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5_000, 600_000);

        env.ledger().set_timestamp(5_000);
        let spot_before = client.get_price(&market_id, &Outcome::Yes);
        let twap_before = client.twap(&market_id, &1_000);

        // Big buy, then a partial sell-back — all inside one ledger.
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(50 * 10_000_000_i128),
            &0_i128,
        );
        let spot_after_buy = client.get_price(&market_id, &Outcome::Yes);
        assert!(
            spot_after_buy > spot_before + 200,
            "the buy must move spot materially ({spot_before} -> {spot_after_buy})"
        );
        assert_eq!(client.twap(&market_id, &1_000), twap_before);

        client.sell(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(40 * 10_000_000_i128),
            &i128::MAX,
        );
        assert_eq!(client.twap(&market_id, &1_000), twap_before);
    }

    #[test]
    fn observe_interpolates_between_observations() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);
        let p0 = client.get_price(&market_id, &Outcome::Yes) as i128;

        env.ledger().set_timestamp(1_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let p_a = client.get_price(&market_id, &Outcome::Yes) as i128;

        env.ledger().set_timestamp(1_100);
        // t = 950 sits between the creation point (0) and the t=1000
        // observation; the chord has slope p0 (the price that held).
        assert_eq!(client.observe(&market_id, &150), p0 * 950);
        // Exact at a stored observation.
        assert_eq!(client.observe(&market_id, &100), p0 * 1_000);
        // The live edge: cumulative at t=1000 plus p_a over the 100 s since.
        assert_eq!(client.price_cumulative(&market_id), p0 * 1_000 + p_a * 100);
    }

    #[test]
    fn observe_rejects_too_old() {
        let (env, client, creator, trader, _, _) = setup_market();
        env.ledger().set_timestamp(1_000);
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);
        env.ledger().set_timestamp(2_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );

        // 1001 s ago is one second before the creation observation.
        assert_eq!(
            client.try_observe(&market_id, &1_001),
            Err(Ok(Error::ObservationTooOld))
        );
        // A window reaching back that far fails the same way.
        assert_eq!(
            client.try_twap(&market_id, &1_001),
            Err(Ok(Error::ObservationTooOld))
        );
        // Landing exactly on the creation observation is fine.
        assert_eq!(client.observe(&market_id, &1_000), 0);
    }

    #[test]
    fn ring_buffer_wraps_after_16_distinct_timestamps() {
        let (env, client, creator, trader, _, _) = setup_market();
        env.ledger().set_timestamp(1_000);
        let market_id = create_market_with(&env, &client, &creator, 5_000, 600_000);

        for k in 1..=17u64 {
            env.ledger().set_timestamp(1_000 + 100 * k);
            client.buy(
                &trader,
                &market_id,
                &Outcome::Yes,
                &10_000_000_i128,
                &0_i128,
            );
        }

        // 1 creation + 17 trade observations into 16 slots: the oldest
        // surviving slot holds t=1200, the newest holds t=2700.
        let st = oracle_state(&env, &client, market_id);
        assert_eq!(st.obs_count, 16);
        assert_eq!(st.obs_index, 1);
        assert_eq!(obs_at(&env, &client, market_id, 2).unwrap().ts, 1_200);
        assert_eq!(obs_at(&env, &client, market_id, 0).unwrap().ts, 2_600);
        assert_eq!(obs_at(&env, &client, market_id, 1).unwrap().ts, 2_700);

        // The oldest surviving observation still answers; one second
        // earlier is gone from the ring.
        assert!(client.observe(&market_id, &1_500) > 0);
        assert_eq!(
            client.try_observe(&market_id, &1_501),
            Err(Ok(Error::ObservationTooOld))
        );
    }

    #[test]
    fn quote_views_do_not_write_oracle_state() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 600_000);
        env.ledger().set_timestamp(1_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        env.ledger().set_timestamp(1_100);

        let st_before = oracle_state(&env, &client, market_id);
        let slots_before: [Option<Observation>; ORACLE_RING as usize] =
            core::array::from_fn(|k| obs_at(&env, &client, market_id, k as u32));

        let _ = client.quote_buy(&market_id, &Outcome::Yes, &(10 * 10_000_000_i128));
        let _ = client.quote_sell(&market_id, &Outcome::No, &(5 * 10_000_000_i128));
        let _ = client.get_price(&market_id, &Outcome::No);
        let _ = client.get_market(&market_id);
        let _ = client.observe(&market_id, &50);
        let _ = client.twap(&market_id, &100);
        let _ = client.price_cumulative(&market_id);

        assert_eq!(oracle_state(&env, &client, market_id), st_before);
        let slots_after: [Option<Observation>; ORACLE_RING as usize] =
            core::array::from_fn(|k| obs_at(&env, &client, market_id, k as u32));
        assert_eq!(slots_before, slots_after);
    }

    #[test]
    fn accumulator_is_overflow_safe_over_ten_years() {
        let (env, client, creator, trader, _, _) = setup_market();
        let ten_years: u64 = 10 * 365 * ttl::DAY_SECS;
        env.ledger().set_timestamp(1_000);
        let market_id = create_market_with(
            &env,
            &client,
            &creator,
            5_000,
            ten_years + 30 * ttl::DAY_SECS,
        );

        // Monthly trades for 10 years, alternating sides so the price stays
        // in a sane band. Each step feeds a ~30-day dt through the checked
        // accumulator arithmetic; the final cumulative is ~p_avg * 3.2e8.
        let step = ten_years / 120;
        for m in 1..=119u64 {
            env.ledger().set_timestamp(1_000 + m * step);
            let outcome = if m % 2 == 0 {
                Outcome::Yes
            } else {
                Outcome::No
            };
            client.buy(&trader, &market_id, &outcome, &10_000_000_i128, &0_i128);
        }
        env.ledger().set_timestamp(1_000 + 120 * step);
        let p_held_for_last_day = client.get_price(&market_id, &Outcome::Yes);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &10_000_000_i128,
            &0_i128,
        );

        let cum = client.price_cumulative(&market_id);
        let elapsed = (env.ledger().timestamp() - 1_000) as i128;
        assert!(cum > 0);
        // Every second contributes at most 10_000 bps.
        assert!(cum <= elapsed * 10_000);
        // The trailing day was held at the pre-final-trade price the whole
        // time (the final trade lands exactly at `now`).
        assert_eq!(client.twap(&market_id, &ttl::DAY_SECS), p_held_for_last_day);
        assert_eq!(oracle_state(&env, &client, market_id).obs_count, 16);
    }

    // ----- Time-bucketed observations and growable cardinality (#374) ------

    #[test]
    fn bucketed_writes_collapse_busy_trading_into_one_slot_per_bucket() {
        let (env, client, creator, trader, _, _) = setup_market();
        // Bucket-aligned (`DEFAULT_BUCKET_SECS = 60`) so the whole first
        // loop below stays inside bucket [960, 1020) by construction.
        env.ledger().set_timestamp(960);
        let market_id = create_market_with(&env, &client, &creator, 5_000, 600_000);

        // Five trades inside the same 60-second bucket: only the newest
        // slot's timestamp/cumulative should change, never `obs_count`.
        let st0 = oracle_state(&env, &client, market_id);
        assert_eq!(st0.obs_count, 1);
        for k in 1..=5u64 {
            env.ledger().set_timestamp(960 + k * 5);
            client.buy(&trader, &market_id, &Outcome::Yes, &1_000_000_i128, &0_i128);
            let st = oracle_state(&env, &client, market_id);
            assert_eq!(
                st.obs_count, 1,
                "trade {k}: still inside the first bucket, no new slot"
            );
            assert_eq!(st.obs_index, 0);
            assert_eq!(obs_at(&env, &client, market_id, 0).unwrap().ts, 960 + k * 5);
        }

        // Crossing into the next bucket ([1020, 1080)) writes a genuinely
        // new slot.
        env.ledger().set_timestamp(1_025);
        client.buy(&trader, &market_id, &Outcome::Yes, &1_000_000_i128, &0_i128);
        let st = oracle_state(&env, &client, market_id);
        assert_eq!(st.obs_count, 2);
        assert_eq!(st.obs_index, 1);
        assert_eq!(obs_at(&env, &client, market_id, 0).unwrap().ts, 985);
        assert_eq!(obs_at(&env, &client, market_id, 1).unwrap().ts, 1_025);
    }

    #[test]
    fn oracle_migrates_legacy_state_on_first_trade() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5_000, 600_000);

        // Simulate a market created before `OracleStateV2` existed: write
        // the legacy shape directly and remove the V2 entry `create_market`
        // wrote.
        let legacy = OracleState {
            price_cumulative: 0,
            last_ts: env.ledger().timestamp(),
            last_price_bps: 5_000,
            obs_index: 0,
            obs_count: 1,
        };
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .remove(&DataKey::OracleV2(market_id));
            env.storage()
                .persistent()
                .set(&DataKey::Oracle(market_id), &legacy);
        });

        // Reads alone (no trade yet) see a synthesised V2 view and leave
        // the legacy entry in place.
        env.ledger().set_timestamp(env.ledger().timestamp() + 100);
        assert_eq!(client.twap(&market_id, &100), 5_000);
        env.as_contract(&client.address, || {
            assert!(env.storage().persistent().has(&DataKey::Oracle(market_id)));
            assert!(!env
                .storage()
                .persistent()
                .has(&DataKey::OracleV2(market_id)));
        });

        // The next trade completes the migration.
        client.buy(&trader, &market_id, &Outcome::Yes, &1_000_000_i128, &0_i128);
        env.as_contract(&client.address, || {
            assert!(!env.storage().persistent().has(&DataKey::Oracle(market_id)));
            assert!(env
                .storage()
                .persistent()
                .has(&DataKey::OracleV2(market_id)));
        });
        let st = oracle_state(&env, &client, market_id);
        assert_eq!(st.cardinality, ORACLE_RING);
        assert_eq!(st.cardinality_next, ORACLE_RING);
    }

    #[test]
    fn grow_oracle_extends_cardinality_and_rejects_oversized_requests() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5_000, 600_000);
        let payer = Address::generate(&env);

        assert_eq!(oracle_state(&env, &client, market_id).cardinality_next, 16);
        let next = client.grow_oracle(&payer, &market_id, &48);
        assert_eq!(next, 48);
        assert_eq!(
            oracle_state(&env, &client, market_id).cardinality_next,
            48
        );
        // Placeholder slots are pre-initialised but not yet active.
        assert_eq!(obs_at(&env, &client, market_id, 16).unwrap().ts, 0);
        assert_eq!(obs_at(&env, &client, market_id, 47).unwrap().ts, 0);

        // Can't shrink or stand still.
        assert!(client.try_grow_oracle(&payer, &market_id, &48).is_err());
        // Can't grow more than `MAX_GROW_PER_CALL` in one call.
        assert!(client
            .try_grow_oracle(&payer, &market_id, &(48 + MAX_GROW_PER_CALL + 1))
            .is_err());
        // Can't grow past `MAX_CARDINALITY`.
        assert!(client
            .try_grow_oracle(&payer, &market_id, &(MAX_CARDINALITY + 1))
            .is_err());
    }

    #[test]
    fn legacy_market_oracle_views_not_supported() {
        let (env, client, creator, _, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 6800, 60_000);
        // Simulate a market created before the accumulator existed.
        env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .remove(&DataKey::OracleV2(market_id));
            env.storage()
                .persistent()
                .remove(&DataKey::Obs(market_id, 0));
        });
        assert_eq!(
            client.try_observe(&market_id, &1),
            Err(Ok(Error::NotSupported))
        );
        assert_eq!(
            client.try_twap(&market_id, &10),
            Err(Ok(Error::NotSupported))
        );
        assert_eq!(
            client.try_price_cumulative(&market_id),
            Err(Ok(Error::NotSupported))
        );
    }

    /// Cost harness for the numbers reported in the PR for issue #11. Run
    /// explicitly with: `cargo test -p market-core measure_buy_resources --
    /// --ignored --nocapture`. The same test body run against the parent
    /// commit's build gives the before/after delta for `buy`.
    #[test]
    #[ignore = "measurement harness; run explicitly with --ignored --nocapture"]
    fn measure_buy_resources() {
        extern crate std;
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = create_market_with(&env, &client, &creator, 5_000, 10_000_000);
        env.ledger().set_timestamp(1_000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        std::println!(
            "buy (new timestamp, with accumulator): {:?}",
            env.cost_estimate().resources()
        );
    }

    // ----- issue #15: batch redemption across many markets -----------------

    fn open_market_with_position(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        trader: &Address,
        outcome: Outcome,
        collateral_in: i128,
    ) -> u64 {
        let market_id = create_market_with(env, client, creator, 5_000, 60_000);
        client.buy(trader, &market_id, &outcome, &collateral_in, &0_i128);
        market_id
    }

    /// Advance past every close used by the batch tests, then resolve `ids`.
    fn advance_and_resolve(env: &Env, client: &MarketCoreClient, ids: &[u64], outcome: Outcome) {
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        for id in ids {
            client.resolve(id, &outcome);
        }
    }

    fn ids_vec(env: &Env, ids: &[u64]) -> Vec<u64> {
        let mut v = Vec::new(env);
        for id in ids {
            v.push_back(*id);
        }
        v
    }

    /// XDR events published by the market-core contract itself, oldest first.
    fn core_events(
        env: &Env,
        client: &MarketCoreClient,
    ) -> std::vec::Vec<soroban_sdk::xdr::ContractEvent> {
        let filtered = env.events().all().filter_by_contract(&client.address);
        let mut out = std::vec::Vec::new();
        for event in filtered.events() {
            out.push(event.clone());
        }
        out
    }

    #[test]
    fn redeem_many_pays_single_aggregated_transfer() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let m0 = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        let m1 = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            7 * 10_000_000,
        );
        let m2 = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            5 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[m0, m1, m2], Outcome::Yes);

        let token = TokenClient::new(&env, &collateral);
        let core_before = token.balance(&client.address);
        let trader_before = token.balance(&trader);

        let res = client.redeem_many(&trader, &ids_vec(&env, &[m0, m1, m2]));

        // `Events::all()` reports only the last contract invocation's events,
        // so capture them before any balance/state reads (which are
        // themselves invocations).
        let emitted = core_events(&env, &client);
        assert_eq!(emitted.len(), 3);

        assert_eq!(res.items.len(), 3);
        let mut sum = 0i128;
        for (i, item) in res.items.iter().enumerate() {
            assert_eq!(item.market_id, [m0, m1, m2][i]);
            assert_eq!(item.status, BatchStatus::Settled);
            assert!(item.payout > 0);
            sum += item.payout;
        }
        assert_eq!(sum, res.total);
        // One aggregated transfer: the contract pays exactly `total`, the
        // holder receives exactly `total`, and nothing else moved.
        assert_eq!(token.balance(&client.address), core_before - res.total);
        assert_eq!(token.balance(&trader), trader_before + res.total);
        // Positions are cleared and `SettleState::paid_out` tracks each payout.
        for (i, m) in [m0, m1, m2].iter().enumerate() {
            let pos = client.get_position(m, &trader);
            assert_eq!(pos.yes, 0);
            assert_eq!(pos.no, 0);
            let settle = client.settle_state(m);
            assert_eq!(settle.paid_out, res.items.get(i as u32).unwrap().payout);
        }
        // One Redeemed event per market, in request order.
        for (i, m) in [m0, m1, m2].iter().enumerate() {
            let expected = Redeemed {
                version: EVENT_VERSION,
                market_id: *m,
                holder: trader.clone(),
                payout: res.items.get(i as u32).unwrap().payout,
            }
            .to_xdr(&env, &client.address);
            assert_eq!(emitted[i], expected);
        }
    }

    #[test]
    fn redeem_many_skips_open_and_empty_markets() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let m_open = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        // No position for `trader` — the batch must skip, not revert.
        let m_flat = create_market_with(&env, &client, &creator, 5_000, 60_000);
        let m_paid = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            5 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[m_flat, m_paid], Outcome::Yes);

        let token = TokenClient::new(&env, &collateral);
        let before = token.balance(&trader);
        let res = client.redeem_many(&trader, &ids_vec(&env, &[m_open, m_flat, m_paid]));

        assert_eq!(
            res.items.get(0).unwrap().status,
            BatchStatus::Skipped(SkipReason::NotFinal)
        );
        assert_eq!(res.items.get(0).unwrap().payout, 0);
        assert_eq!(
            res.items.get(1).unwrap().status,
            BatchStatus::Skipped(SkipReason::NothingToRedeem)
        );
        assert_eq!(res.items.get(2).unwrap().status, BatchStatus::Settled);
        assert_eq!(res.total, res.items.get(2).unwrap().payout);
        assert_eq!(token.balance(&trader), before + res.total);
        // The open market's position is untouched.
        assert!(client.get_position(&m_open, &trader).yes > 0);
    }

    #[test]
    fn redeem_many_rejects_unsorted_or_duplicate_ids() {
        let (env, client, creator, trader, _, _) = setup_market();
        let m0 = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        let m1 = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[m0, m1], Outcome::Yes);

        assert_eq!(
            client.try_redeem_many(&trader, &ids_vec(&env, &[m1, m0])),
            Err(Ok(Error::InvalidAmount))
        );
        assert_eq!(
            client.try_redeem_many(&trader, &ids_vec(&env, &[m0, m0])),
            Err(Ok(Error::InvalidAmount))
        );
        // Validation runs before any state change: positions are intact.
        assert!(client.get_position(&m0, &trader).yes > 0);
        assert!(client.get_position(&m1, &trader).yes > 0);
    }

    #[test]
    fn redeem_many_rejects_over_cap() {
        let (env, client, _, trader, _, _) = setup_market();
        let mut over = Vec::new(&env);
        for i in 0..=(MAX_BATCH as u64) {
            over.push_back(i);
        }
        assert_eq!(
            client.try_redeem_many(&trader, &over),
            Err(Ok(Error::BatchTooLarge))
        );
        assert_eq!(
            client.try_redeem_many(&trader, &Vec::new(&env)),
            Err(Ok(Error::BatchTooLarge))
        );
        // The LP batch validates identically.
        assert_eq!(
            client.try_claim_pool_remainders(&trader, &over),
            Err(Ok(Error::BatchTooLarge))
        );
        assert_eq!(
            client.try_claim_pool_remainders(&trader, &Vec::new(&env)),
            Err(Ok(Error::BatchTooLarge))
        );
    }

    #[test]
    fn redeem_many_mixed_yes_no_void() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let m_yes = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        let m_no = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::No,
            7 * 10_000_000,
        );
        let m_void = create_market_with(&env, &client, &creator, 5_000, 60_000);
        client.buy(
            &trader,
            &m_void,
            &Outcome::Yes,
            &(4 * 10_000_000_i128),
            &0_i128,
        );
        client.buy(
            &trader,
            &m_void,
            &Outcome::No,
            &(3 * 10_000_000_i128),
            &0_i128,
        );

        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&m_yes, &Outcome::Yes);
        client.resolve(&m_no, &Outcome::No);
        client.void_market(&m_void);

        let pos_yes = client.get_position(&m_yes, &trader);
        let pos_no = client.get_position(&m_no, &trader);
        let pos_void = client.get_position(&m_void, &trader);
        assert!(pos_yes.yes > 0 && pos_no.no > 0 && pos_void.no > 0);

        let token = TokenClient::new(&env, &collateral);
        let before = token.balance(&trader);
        let res = client.redeem_many(&trader, &ids_vec(&env, &[m_yes, m_no, m_void]));

        assert_eq!(res.items.get(0).unwrap().payout, pos_yes.yes);
        assert_eq!(res.items.get(1).unwrap().payout, pos_no.no);
        assert_eq!(
            res.items.get(2).unwrap().payout,
            (pos_void.yes + pos_void.no) / 2
        );
        assert_eq!(
            res.total,
            pos_yes.yes + pos_no.no + (pos_void.yes + pos_void.no) / 2
        );
        assert_eq!(token.balance(&trader), before + res.total);
    }

    #[test]
    fn claim_pool_remainders_skips_not_creator() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let m_mine = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        let stranger = Address::generate(&env);
        StellarAssetClient::new(&env, &collateral).mint(&stranger, &(1_000 * 10_000_000_i128));
        let m_other = open_market_with_position(
            &env,
            &client,
            &stranger,
            &trader,
            Outcome::Yes,
            5 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[m_mine, m_other], Outcome::Yes);

        let expected_payout = client.get_market(&m_mine).reserve_yes;
        let token = TokenClient::new(&env, &collateral);
        let before = token.balance(&creator);
        let res = client.claim_pool_remainders(&creator, &ids_vec(&env, &[m_mine, m_other]));

        assert_eq!(res.items.get(0).unwrap().status, BatchStatus::Settled);
        assert_eq!(res.items.get(0).unwrap().payout, expected_payout);
        assert_eq!(
            res.items.get(1).unwrap().status,
            BatchStatus::Skipped(SkipReason::NotCreator)
        );
        assert_eq!(res.items.get(1).unwrap().payout, 0);
        assert_eq!(res.total, expected_payout);
        assert_eq!(token.balance(&creator), before + res.total);
        assert!(client.get_market(&m_mine).lp_claimed);
        assert!(!client.get_market(&m_other).lp_claimed);

        // Re-running the same batch is safe: the claimed market reports
        // AlreadyClaimed, the stranger's still NotCreator, and no further
        // transfer happens.
        let again = client.claim_pool_remainders(&creator, &ids_vec(&env, &[m_mine, m_other]));
        assert_eq!(
            again.items.get(0).unwrap().status,
            BatchStatus::Skipped(SkipReason::AlreadyClaimed)
        );
        assert_eq!(
            again.items.get(1).unwrap().status,
            BatchStatus::Skipped(SkipReason::NotCreator)
        );
        assert_eq!(again.total, 0);
        assert_eq!(token.balance(&creator), before + expected_payout);
    }

    #[test]
    fn claim_pool_remainder_emits_event() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[market_id], Outcome::Yes);

        let payout = client.claim_pool_remainder(&market_id);

        // Two market-core events: the frozen v0 claim followed by the
        // versioned v1 twin carrying the same values (the token transfer
        // event belongs to the collateral contract and is filtered out).
        let emitted = core_events(&env, &client);
        assert_eq!(emitted.len(), 2);
        let expected_v0 = PoolRemainderClaimed {
            market_id,
            creator: creator.clone(),
            payout,
        }
        .to_xdr(&env, &client.address);
        assert_eq!(emitted[0], expected_v0);
        let expected_v1 = PoolRemainderClaimedV1 {
            version: EVENT_VERSION,
            market_id,
            creator: creator.clone(),
            payout,
        }
        .to_xdr(&env, &client.address);
        assert_eq!(emitted[1], expected_v1);
    }

    /// Asserts the last market-core invocation published exactly one event,
    /// equal to `expected` (`Events::all()` reports only that invocation).
    fn assert_single_event<E: soroban_sdk::Event>(
        env: &Env,
        client: &MarketCoreClient,
        expected: &E,
    ) {
        let emitted = core_events(env, client);
        assert_eq!(emitted.len(), 1, "expected exactly one market-core event");
        assert_eq!(emitted[0], expected.to_xdr(env, &client.address));
    }

    /// Every `require_admin` entrypoint that mutates storage publishes exactly
    /// one event. The guard at the end reads this file, so adding a silent
    /// admin setter fails the test until it gets a row here.
    #[test]
    fn every_admin_setter_emits_an_event() {
        let (env, client, creator, _trader, resolver, _) = setup_market();
        let peer = register_wiring_peer(&env, &client);
        let market_id = new_market(&env, &client, &creator, 5_000);
        let mut covered = 0usize;

        macro_rules! covers {
            ($body:block) => {{
                $body
                covered += 1;
            }};
        }

        covers!({
            let new_admin = Address::generate(&env);
            client.propose_admin(&new_admin);
            assert_single_event(&env, &client, &AdminTransferProposed { version: EVENT_VERSION, new_admin });
        });

        covers!({
            let other = Address::generate(&env);
            client.propose_admin(&other);
            client.cancel_admin_transfer();
            assert_single_event(&env, &client, &AdminTransferCancelled { version: EVENT_VERSION });
        });

        covers!({
            client.set_paused(&true);
            assert_single_event(
                &env,
                &client,
                &PausedSet {
                    version: EVENT_VERSION,
                    paused: true,
                },
            );
        });

        covers!({
            client.set_default_fee_bps(&150u32);
            assert_single_event(
                &env,
                &client,
                &DefaultFeeSet {
                    version: EVENT_VERSION,
                    old_fee_bps: 100,
                    new_fee_bps: 150,
                },
            );
        });

        covers!({
            client.propose_resolver(&peer);
            assert_single_event(
                &env,
                &client,
                &ResolverProposed {
                    version: EVENT_VERSION,
                    resolver: peer.clone(),
                },
            );
        });

        covers!({
            client.propose_resolver(&peer);
            client.cancel_resolver_proposal();
            assert_single_event(
                &env,
                &client,
                &ResolverProposalCancelled {
                    version: EVENT_VERSION,
                    resolver: peer.clone(),
                },
            );
        });

        covers!({
            client.propose_resolver(&peer);
            client.accept_resolver();
            assert_single_event(
                &env,
                &client,
                &ResolverChanged {
                    version: EVENT_VERSION,
                    old: resolver.clone(),
                    new: peer.clone(),
                },
            );
        });

        covers!({
            client.propose_market_resolver(&market_id, &peer);
            assert_single_event(
                &env,
                &client,
                &MarketResolverProposed {
                    version: EVENT_VERSION,
                    market_id,
                    old: resolver.clone(),
                    new: peer.clone(),
                    eta: env.ledger().timestamp() + MARKET_RESOLVER_DELAY_SECS,
                },
            );
        });

        covers!({
            client.propose_market_resolver(&market_id, &peer);
            client.cancel_market_resolver(&market_id);
            assert_single_event(
                &env,
                &client,
                &MarketResolverCancelled {
                    version: EVENT_VERSION,
                    market_id,
                    pending: peer.clone(),
                },
            );
        });

        covers!({
            client.propose_treasury(&peer);
            assert_single_event(
                &env,
                &client,
                &TreasuryProposed {
                    version: EVENT_VERSION,
                    treasury: peer.clone(),
                },
            );
        });

        covers!({
            client.propose_treasury(&peer);
            client.cancel_treasury_proposal();
            assert_single_event(
                &env,
                &client,
                &TreasuryProposalCancelled {
                    version: EVENT_VERSION,
                    treasury: peer.clone(),
                },
            );
        });

        covers!({
            let old = client.get_config().treasury;
            client.propose_treasury(&peer);
            client.accept_treasury();
            assert_single_event(
                &env,
                &client,
                &TreasuryChanged {
                    version: EVENT_VERSION,
                    old,
                    new: peer.clone(),
                },
            );
        });

        covers!({
            client.set_protocol_fee_share_bps(&2_500u32);
            assert_single_event(
                &env,
                &client,
                &ProtocolFeeShareChanged {
                    version: EVENT_VERSION,
                    old: 10_000,
                    new: 2_500,
                },
            );
        });

        covers!({
            client.set_default_breaker(&BreakerConfig {
                max_impact_bps: 300,
                band_bps: 500,
            });
            assert_single_event(
                &env,
                &client,
                &DefaultBreakerSet {
                    version: EVENT_VERSION,
                    max_impact_bps: 300,
                    band_bps: 500,
                },
            );
        });

        covers!({
            let breaker = BreakerConfigV2 {
                max_impact_bps: 300,
                band_bps: 500,
                anchor: BandAnchor::Twap(600),
                min_twap_obs: 2,
            };
            client.set_default_breaker_v2(&breaker);
            assert_single_event(
                &env,
                &client,
                &DefaultBreakerV2Set {
                    version: EVENT_VERSION,
                    breaker,
                },
            );
        });

        covers!({
            client.set_default_oracle_bucket(&300u32);
            assert_single_event(
                &env,
                &client,
                &DefaultOracleBucketSet {
                    version: EVENT_VERSION,
                    old_secs: DEFAULT_BUCKET_SECS,
                    new_secs: 300,
                },
            );
        });

        covers!({
            client.set_default_redeem_horizon(&MIN_REDEEM_HORIZON_SECS);
            assert_single_event(
                &env,
                &client,
                &DefaultRedeemHorizonSet {
                    version: EVENT_VERSION,
                    old_secs: DEFAULT_REDEEM_HORIZON_SECS,
                    new_secs: MIN_REDEEM_HORIZON_SECS,
                },
            );
        });

        covers!({
            client.set_default_lp_expiry(&LpExpiryPolicy::SweepToResidual);
            assert_single_event(
                &env,
                &client,
                &DefaultLpExpirySet {
                    version: EVENT_VERSION,
                    policy: LpExpiryPolicy::SweepToResidual,
                },
            );
        });

        let src = std::include_str!("lib.rs");
        let needle = ["Self::", "require_admin(&env)"].concat();
        let sites = src.matches(&needle).count();
        assert_eq!(
            sites, covered,
            "every require_admin mutator needs an event row in this test"
        );
    }

    #[test]
    fn rejected_admin_setter_emits_no_event() {
        let (env, client, _, _, _, _) = setup_market();
        assert_eq!(
            client.try_set_default_oracle_bucket(&1u32),
            Err(Ok(Error::InvalidAmount))
        );
        assert_eq!(
            client.try_set_default_redeem_horizon(&1u64),
            Err(Ok(Error::InvalidAmount))
        );
        assert!(core_events(&env, &client).is_empty());
    }

    #[test]
    fn cancel_market_resolver_without_pending_emits_no_event() {
        let (env, client, _, _, _, _) = setup_market();
        assert_eq!(
            client.try_cancel_market_resolver(&7u64),
            Err(Ok(Error::NoPendingMarketResolver))
        );
        assert!(core_events(&env, &client).is_empty());
    }

    #[test]
    fn wrong_caller_cannot_redeem_many_for_other_holder() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = open_market_with_position(
            &env,
            &client,
            &creator,
            &trader,
            Outcome::Yes,
            10 * 10_000_000,
        );
        advance_and_resolve(&env, &client, &[market_id], Outcome::Yes);

        let not_holder = Address::generate(&env);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &not_holder,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "redeem_many",
                    args: (trader.clone(), ids_vec(&env, &[market_id])).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_redeem_many(&trader, &ids_vec(&env, &[market_id]))
            .is_err());
        // The position was not touched by the failed call.
        assert!(client.get_position(&market_id, &trader).yes > 0);

        // The signed payload is exactly `(holder, market_ids)`: a mock signed
        // by the holder over that invocation succeeds and pays.
        let res = client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "redeem_many",
                    args: (trader.clone(), ids_vec(&env, &[market_id])).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .redeem_many(&trader, &ids_vec(&env, &[market_id]));
        assert!(res.total > 0);
    }

    /// Measurement harness behind the `MAX_BATCH` doc table (issue #15):
    /// run explicitly with
    /// `cargo test -p market-core measure_redeem_many_resources -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement harness; run explicitly with --ignored --nocapture"]
    fn measure_redeem_many_resources() {
        for n in [1u64, 5, 10, 20, 30, 40, 45, 46] {
            let (env, client, creator, trader, _, collateral) = setup_market();
            // Each market needs a 100 USDC seed from the creator, and each
            // position 10 USDC from the trader; top both up so the harness
            // measures redemption, not the faucet.
            let sac = StellarAssetClient::new(&env, &collateral);
            sac.mint(&creator, &((n as i128 + 10) * 100 * 10_000_000));
            sac.mint(&trader, &((n as i128 + 10) * 10 * 10_000_000));
            let mut ids = Vec::new(&env);
            for _ in 0..n {
                ids.push_back(open_market_with_position(
                    &env,
                    &client,
                    &creator,
                    &trader,
                    Outcome::Yes,
                    10 * 10_000_000,
                ));
            }
            env.ledger()
                .set_timestamp(env.ledger().timestamp() + 60_001);
            for id in ids.iter() {
                client.resolve(&id, &Outcome::Yes);
            }
            let res = client.redeem_many(&trader, &ids);
            let r = env.cost_estimate().resources();
            std::println!(
                "redeem_many n={} total={} items={} | insns={} mem={} disk_read_entries={} mem_read_entries={} write_entries={} footprint={} disk_read_bytes={} write_bytes={} events_bytes={}",
                n,
                res.total,
                res.items.len(),
                r.instructions,
                r.mem_bytes,
                r.disk_read_entries,
                r.memory_read_entries,
                r.write_entries,
                r.disk_read_entries + r.memory_read_entries + r.write_entries,
                r.disk_read_bytes,
                r.write_bytes,
                r.contract_events_size_bytes
            );
        }
    }

    // ----- #62: two-step admin transfer -------------------------------------

    #[test]
    fn two_step_admin_transfer() {
        let (env, client, _, _, _, _) = setup_market();
        let new_admin = Address::generate(&env);
        assert_eq!(client.pending_admin(), None);

        client.propose_admin(&new_admin);
        assert_eq!(
            client.pending_admin().map(|p| p.address),
            Some(new_admin.clone())
        );

        client.accept_admin();
        assert_eq!(client.admin(), new_admin);
        assert_eq!(client.get_config().admin, new_admin);
        assert_eq!(client.pending_admin(), None);
    }

    #[test]
    fn admin_transfer_can_be_cancelled() {
        let (env, client, _, _, _, _) = setup_market();
        let new_admin = Address::generate(&env);
        client.propose_admin(&new_admin);
        client.cancel_admin_transfer();
        assert_eq!(client.pending_admin(), None);
        assert_eq!(client.try_accept_admin(), Err(Ok(Error::NoPendingAdmin)));
    }

    #[test]
    fn expired_admin_transfer_cannot_be_accepted() {
        let (env, client, _, _, _, _) = setup_market();
        let new_admin = Address::generate(&env);
        client.propose_admin(&new_admin);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + ADMIN_PROPOSAL_TTL_SECS + 1);
        assert_eq!(
            client.try_accept_admin(),
            Err(Ok(Error::PendingAdminExpired))
        );
        // The expired record stays visible so operators can inspect/clear it.
        assert!(client
            .pending_admin()
            .map(|p| p.expires_at < env.ledger().timestamp())
            .unwrap_or(false));
    }

    #[test]
    fn wrong_caller_cannot_accept_admin() {
        let (env, client, _, trader, _, _) = setup_market();
        let new_admin = Address::generate(&env);
        client.propose_admin(&new_admin);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "accept_admin",
                    args: ().into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_accept_admin()
            .is_err());
    }

    #[test]
    fn wrong_caller_cannot_propose_or_cancel_admin() {
        let (env, client, _, trader, _, _) = setup_market();
        let new_admin = Address::generate(&env);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "propose_admin",
                    args: (new_admin.clone(),).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_propose_admin(&new_admin)
            .is_err());
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "cancel_admin_transfer",
                    args: ().into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_cancel_admin_transfer()
            .is_err());
    }

    #[test]
    fn wrong_caller_cannot_propose_treasury_or_cancel_wiring() {
        let (env, client, _, trader, _, _) = setup_market();
        let peer = register_wiring_peer(&env, &client);
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "propose_treasury",
                    args: (peer.clone(),).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_propose_treasury(&peer)
            .is_err());
    }

    // ----- #21: optional cost-basis refunds for voided markets --------------

    /// Seed used by every market in this module (100 USDC, 7 decimals).
    const TEST_SEED: i128 = 100 * 10_000_000;

    /// A market created through `create_market_with_policy` (issue #21).
    fn new_market_policy(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        initial_yes_bps: u32,
        policy: VoidPolicy,
        salt: u8,
    ) -> u64 {
        client.create_market_with_policy(
            creator,
            &BytesN::from_array(env, &[salt; 32]),
            &BytesN::from_array(env, &[salt.wrapping_add(100); 32]),
            &String::from_str(env, "ipfs://cost-basis"),
            &Category::Crypto,
            &(env.ledger().timestamp() + 60_000),
            &TEST_SEED,
            &initial_yes_bps,
            &policy,
        )
    }

    /// Direct storage probe, so a test can assert an entry was never written.
    fn has_entry(env: &Env, client: &MarketCoreClient, key: DataKey) -> bool {
        let contract = client.address.clone();
        env.as_contract(&contract, || env.storage().persistent().has(&key))
    }

    /// The trade inputs a test needs to mirror the contract's own quotes.
    fn quote(client: &MarketCoreClient, market_id: u64, outcome: &Outcome) -> (i128, i128, u32) {
        let m = client.get_market(&market_id);
        let reserves = match outcome {
            Outcome::Yes => (m.reserve_yes, m.reserve_no),
            Outcome::No => (m.reserve_no, m.reserve_yes),
        };
        (reserves.0, reserves.1, m.fee_bps)
    }

    /// The market's whole position book (used by the redemption loops below).
    fn position_total(client: &MarketCoreClient, market_id: u64, holder: &Address) -> i128 {
        let p = client.get_position(&market_id, holder);
        p.yes + p.no
    }

    #[test]
    fn half_per_share_void_unchanged() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 9000);
        client.buy(
            &trader,
            &market_id,
            &Outcome::Yes,
            &(30 * 10_000_000_i128),
            &0_i128,
        );

        // `create_market` writes no policy sidecar at all, so a pre-upgrade
        // market stays byte-identical in storage.
        assert!(!has_entry(&env, &client, DataKey::VoidPolicy(market_id)));
        assert!(!has_entry(
            &env,
            &client,
            DataKey::CostBasis(market_id, trader.clone())
        ));
        assert!(!has_entry(&env, &client, DataKey::BasisTotal(market_id)));
        assert_eq!(client.get_void_policy(&market_id), VoidPolicy::HalfPerShare);
        assert_eq!(client.get_cost_basis(&market_id, &trader), 0);

        client.void_market(&market_id);
        assert!(!has_entry(&env, &client, DataKey::VoidSnapshot(market_id)));
        assert!(client.get_void_snapshot(&market_id).is_none());

        // The legacy rule, unchanged: half a unit per share, floor.
        let pos = client.get_position(&market_id, &trader);
        let expected = (pos.yes + pos.no) / 2;
        assert_eq!(client.redeem(&trader, &market_id), expected);
        let m = client.get_market(&market_id);
        assert_eq!(
            client.claim_pool_remainder(&market_id),
            (m.reserve_yes + m.reserve_no) / 2
        );
        // The 44% haircut that motivates #21 is still there for a 0.9 entry.
        assert!(expected < 30 * 10_000_000_i128);
    }

    #[test]
    fn cost_basis_void_refunds_buyer_at_high_price() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        // Opens at 90% YES: the case where half-per-share pays 0.5 for a 0.9
        // entry. `create_market_with_policy` costs the same market 5% more.
        let market_id = new_market_policy(&env, &client, &creator, 9000, VoidPolicy::CostBasis, 22);
        assert_eq!(client.get_void_policy(&market_id), VoidPolicy::CostBasis);

        let paid = 30 * 10_000_000_i128;
        let (r_bought, r_other, fee_bps) = quote(&client, market_id, &Outcome::Yes);
        let q = math::calc_buy(r_bought, r_other, paid, fee_bps).unwrap();
        client.buy(&trader, &market_id, &Outcome::Yes, &paid, &0_i128);

        // Basis is the *net* collateral: the fee is the protocol's and is never
        // refunded, so the pot stays exactly `sets_minted`.
        assert_eq!(client.get_cost_basis(&market_id, &trader), q.net);
        assert_eq!(client.get_cost_basis(&market_id, &creator), TEST_SEED);
        assert_eq!(client.get_basis_total(&market_id), TEST_SEED + q.net);
        assert_eq!(client.get_market(&market_id).sets_minted, TEST_SEED + q.net);

        client.void_market(&market_id);
        let snapshot = client.get_void_snapshot(&market_id).unwrap();
        assert_eq!(snapshot.pot, TEST_SEED + q.net);
        assert_eq!(snapshot.basis_total, snapshot.pot);

        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&trader);
        assert_eq!(client.redeem(&trader, &market_id), q.net);
        assert_eq!(token.balance(&trader), before + q.net);
        // The refunded entry is gone with the position.
        assert!(!has_entry(
            &env,
            &client,
            DataKey::CostBasis(market_id, trader.clone())
        ));
        assert_eq!(client.get_basis_total(&market_id), TEST_SEED);
    }

    #[test]
    fn partial_sell_reduces_basis_by_gross() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market_policy(&env, &client, &creator, 5000, VoidPolicy::CostBasis, 23);
        let buy_in = 20 * 10_000_000_i128;
        let (rb, ro, fee_bps) = quote(&client, market_id, &Outcome::Yes);
        let qb = math::calc_buy(rb, ro, buy_in, fee_bps).unwrap();
        client.buy(&trader, &market_id, &Outcome::Yes, &buy_in, &0_i128);

        let sell_out = 5 * 10_000_000_i128;
        let (rs, ro2, _) = quote(&client, market_id, &Outcome::Yes);
        let qs = math::calc_sell(rs, ro2, sell_out, fee_bps).unwrap();
        client.sell(&trader, &market_id, &Outcome::Yes, &sell_out, &qs.shares_in);

        // Minus the *gross* the pool burned, not a share-proportional slice:
        // that is what keeps Σ basis + LP == sets_minted exact.
        assert_eq!(
            client.get_cost_basis(&market_id, &trader),
            qb.net - qs.gross
        );
        assert_eq!(qs.gross, sell_out + qs.fee);
        assert_eq!(
            client.get_market(&market_id).sets_minted,
            TEST_SEED + qb.net - qs.gross
        );
        assert_eq!(
            client.get_basis_total(&market_id),
            TEST_SEED + qb.net - qs.gross
        );
        assert!(position_total(&client, market_id, &trader) > 0);
    }

    #[test]
    fn negative_basis_holder_gets_zero() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let other = Address::generate(&env);
        // YES opens at 10%, so the trader's entry is cheap; `other` then buys
        // heavily and the trader exits *half* their position at a profit, which
        // is what pushes a basis negative while shares remain.
        let market_id = new_market_policy(&env, &client, &creator, 1000, VoidPolicy::CostBasis, 24);
        StellarAssetClient::new(&env, &collateral).mint(&other, &(1_000 * 10_000_000_i128));

        let buy_in = 20 * 10_000_000_i128;
        client.buy(&trader, &market_id, &Outcome::Yes, &buy_in, &0_i128);
        let net = client.get_cost_basis(&market_id, &trader);
        client.buy(
            &other,
            &market_id,
            &Outcome::Yes,
            &(300 * 10_000_000_i128),
            &0_i128,
        );

        let held = client.get_position(&market_id, &trader).yes;
        let half = held / 2;
        let (rs, ro, fee_bps) = quote(&client, market_id, &Outcome::Yes);
        let sell_out = math::collateral_out_for_shares(rs, ro, half, fee_bps).unwrap();
        let qs = math::calc_sell(rs, ro, sell_out, fee_bps).unwrap();
        client.sell(&trader, &market_id, &Outcome::Yes, &sell_out, &qs.shares_in);

        assert!(qs.gross > net, "the sell must exceed what was paid in");
        let basis = client.get_cost_basis(&market_id, &trader);
        assert!(basis < 0);
        assert!(client.get_position(&market_id, &trader).yes > 0);

        client.void_market(&market_id);
        // Still holds shares, still gets nothing: they already took more out of
        // the pool than they put in.
        assert_eq!(client.redeem(&trader, &market_id), 0);
        let snapshot = client.get_void_snapshot(&market_id).unwrap();
        assert!(snapshot.pot < snapshot.basis_total);
    }

    #[test]
    fn redeem_order_independent_under_cost_basis() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let other = Address::generate(&env);
        StellarAssetClient::new(&env, &collateral).mint(&other, &(1_000 * 10_000_000_i128));
        // Indexed by holder, so the two runs can be compared slot by slot no
        // matter which order the redemptions were issued in.
        let people = [trader.clone(), other.clone(), creator.clone()];

        let mut run = |reverse: bool, salt: u8, out: &mut [i128; 3]| {
            let market_id =
                new_market_policy(&env, &client, &creator, 6800, VoidPolicy::CostBasis, salt);
            client.buy(
                &trader,
                &market_id,
                &Outcome::Yes,
                &(20 * 10_000_000_i128),
                &0_i128,
            );
            client.buy(
                &other,
                &market_id,
                &Outcome::No,
                &(10 * 10_000_000_i128),
                &0_i128,
            );
            client.void_market(&market_id);
            let snapshot = client.get_void_snapshot(&market_id).unwrap();
            assert_eq!(snapshot.pot, client.get_market(&market_id).sets_minted);
            let order = if reverse { [2, 1, 0] } else { [0, 1, 2] };
            for index in order {
                out[index] += client.redeem(&people[index], &market_id);
            }
            // The creator is also the LP; their residual claim is order-free
            // too, because the snapshot formula never reads live balances.
            out[2] += client.claim_pool_remainder(&market_id);
        };

        let mut forwards = [0_i128; 3];
        let mut backwards = [0_i128; 3];
        run(false, 25, &mut forwards);
        run(true, 26, &mut backwards);
        assert_eq!(forwards, backwards);
        assert!(forwards[0] > 0 && forwards[1] > 0);
    }

    #[test]
    fn lp_receives_residual_after_cost_basis_void() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let market_id = new_market_policy(&env, &client, &creator, 6800, VoidPolicy::CostBasis, 27);
        let buy_in = 20 * 10_000_000_i128;
        let (rb, ro, fee_bps) = quote(&client, market_id, &Outcome::Yes);
        let qb = math::calc_buy(rb, ro, buy_in, fee_bps).unwrap();
        client.buy(&trader, &market_id, &Outcome::Yes, &buy_in, &0_i128);

        // The trader exits completely at a loss: their unrecovered basis has to
        // go to the LP, because the position (and its entry) is deleted.
        let held = client.get_position(&market_id, &trader).yes;
        let (rs, ro2, _) = quote(&client, market_id, &Outcome::Yes);
        let sell_out = math::collateral_out_for_shares(rs, ro2, held, fee_bps).unwrap();
        let qs = math::calc_sell(rs, ro2, sell_out, fee_bps).unwrap();
        client.sell(&trader, &market_id, &Outcome::Yes, &sell_out, &qs.shares_in);
        let unrecovered = qb.net - qs.gross;
        assert!(unrecovered > 0);
        assert_eq!(position_total(&client, market_id, &trader), 0);
        assert!(!has_entry(
            &env,
            &client,
            DataKey::CostBasis(market_id, trader.clone())
        ));

        client.void_market(&market_id);
        let snapshot = client.get_void_snapshot(&market_id).unwrap();
        assert_eq!(snapshot.basis_total, TEST_SEED);
        assert_eq!(snapshot.pot, TEST_SEED + unrecovered);

        // The LP claims FIRST: the snapshot formula does not read live
        // balances, so it cannot take the creator's own holder refund either.
        let token = soroban_sdk::token::TokenClient::new(&env, &collateral);
        let before = token.balance(&creator);
        assert_eq!(client.claim_pool_remainder(&market_id), unrecovered);
        assert_eq!(token.balance(&creator), before + unrecovered);
        assert_eq!(client.redeem(&creator, &market_id), TEST_SEED);
    }

    #[test]
    fn cost_basis_void_solvent_under_random_sequences() {
        // Same tiny LCG as `math::tests::k_never_decreases_and_round_trip_never_profits`
        // so the sequence is reproducible. 5 holders, 500 random buys and sells,
        // then a void. The solvency proof is partly structural: a payout the
        // contract cannot fund would trap the host and fail this test, so
        // reaching the assertions at all already shows every transfer settled.
        let (env, client, creator, trader, _, collateral) = setup_market();
        let holders = [
            trader.clone(),
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
            Address::generate(&env),
        ];
        let bank = StellarAssetClient::new(&env, &collateral);
        for holder in holders.iter().skip(1) {
            bank.mint(holder, &(10_000 * 10_000_000_i128));
        }
        let market_id = new_market_policy(&env, &client, &creator, 6800, VoidPolicy::CostBasis, 28);

        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (x >> 33) as i128
        };
        let mut basis = [0_i128; 5];
        for _ in 0..500 {
            let i = (next() % 5) as usize;
            let outcome = if next() % 2 == 0 {
                Outcome::Yes
            } else {
                Outcome::No
            };
            let (r_bought, r_other, fee_bps) = quote(&client, market_id, &outcome);
            if next() % 3 == 0 {
                let held = match outcome {
                    Outcome::Yes => client.get_position(&market_id, &holders[i]).yes,
                    Outcome::No => client.get_position(&market_id, &holders[i]).no,
                };
                if held <= 1 {
                    continue;
                }
                let shares = 1 + (next() % held);
                let Ok(sell_out) =
                    math::collateral_out_for_shares(r_bought, r_other, shares, fee_bps)
                else {
                    continue;
                };
                let qs = math::calc_sell(r_bought, r_other, sell_out, fee_bps).unwrap();
                match client.try_sell(&holders[i], &market_id, &outcome, &sell_out, &qs.shares_in) {
                    Ok(Ok(_)) => {
                        basis[i] -= qs.gross;
                        if position_total(&client, market_id, &holders[i]) == 0 {
                            // mirrors `add_basis`: an emptied position takes its
                            // entry (and its positive part of the total) with it
                            basis[i] = 0;
                        }
                    }
                    _ => {}
                }
            } else {
                let amount = 1 + next() % (10 * 10_000_000);
                let qb = math::calc_buy(r_bought, r_other, amount, fee_bps).unwrap();
                match client.try_buy(&holders[i], &market_id, &outcome, &amount, &qb.shares_out) {
                    Ok(Ok(_)) => basis[i] += qb.net,
                    _ => {}
                }
            }
            // The on-chain sidecar must agree with the model at every step.
            assert_eq!(client.get_cost_basis(&market_id, &holders[i]), basis[i]);
        }

        let mut positive_total = TEST_SEED; // the creator's basis is the seed
        for holder_basis in basis.iter() {
            if *holder_basis > 0 {
                positive_total += *holder_basis;
            }
        }
        assert_eq!(client.get_basis_total(&market_id), positive_total);

        let pot = client.get_market(&market_id).sets_minted;
        client.void_market(&market_id);
        let snapshot = client.get_void_snapshot(&market_id).unwrap();
        assert_eq!(snapshot.pot, pot);
        assert_eq!(snapshot.basis_total, positive_total);

        let mut payouts = [0_i128; 5];
        let mut paid = 0_i128;
        for i in 0..5 {
            if position_total(&client, market_id, &holders[i]) == 0 {
                continue;
            }
            payouts[i] = client.redeem(&holders[i], &market_id);
            assert!(payouts[i] >= 0 && payouts[i] <= basis[i].max(0));
            paid += payouts[i];
        }
        let creator_payout = client.redeem(&creator, &market_id);
        paid += creator_payout;
        paid += client.claim_pool_remainder(&market_id);

        // The invariant #21 exists to guarantee: holder refunds plus the LP
        // residual never exceed the collateral the market actually holds.
        assert!(paid <= pot, "void paid {paid} out of a pot of {pot}");
        assert!(creator_payout <= TEST_SEED);
    }

    // ----- #22: event-driven early close ------------------------------------

    /// 10 USDC, the size every #22 test trades.
    const BUY_10: i128 = 10 * 10_000_000;

    /// A market whose nominal close is `close_in` seconds away. `new_market`
    /// fixes it at 60_000s, which is shorter than `MAX_BACKDATE_SECS`; the
    /// backdating tests need a market that is still open days later.
    fn new_market_long_close(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        close_in: u64,
        salt: u8,
    ) -> u64 {
        client.create_market(
            creator,
            &BytesN::from_array(env, &[salt; 32]),
            &BytesN::from_array(env, &[salt.wrapping_add(100); 32]),
            &String::from_str(env, "ipfs://early-close"),
            &Category::Crypto,
            &(env.ledger().timestamp() + close_in),
            &TEST_SEED,
            &5000u32,
        )
    }

    #[test]
    fn halt_trading_blocks_buys_after_effective_time() {
        let (env, client, creator, trader, _, _) = setup_market();
        let start = env.ledger().timestamp();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(&trader, &market_id, &Outcome::Yes, &BUY_10, &0_i128);

        // The event happens 500s in; the resolver finalises its early-close
        // flow 500s after that, so the halt is recorded at now = start + 1_000
        // with effective_at = start + 500.
        env.ledger().set_timestamp(start + 1_000);
        client.halt_trading(&market_id, &(start + 500));

        assert_eq!(client.get_early_close(&market_id), Some(start + 500));
        assert_eq!(client.get_effective_close(&market_id), start + 500);
        // `close_time` is untouched: `Market`'s XDR is frozen, so the halt only
        // lives in the sidecar and the nominal close stays reportable.
        assert_eq!(client.get_market(&market_id).close_time, start + 60_000);
        // A halt closes trading, it does not resolve anything.
        assert_eq!(client.get_market(&market_id).status, MarketStatus::Open);

        // Every later trade is refused even though `close_time` is 59_000s away.
        assert_eq!(
            client.try_buy(&trader, &market_id, &Outcome::Yes, &BUY_10, &0_i128),
            Err(Ok(Error::MarketClosed))
        );
        assert_eq!(
            client.try_sell(&trader, &market_id, &Outcome::Yes, &BUY_10, &0_i128),
            Err(Ok(Error::MarketClosed))
        );
        // `buy_v2` / `sell_v2` share `do_buy` / `do_sell`, so they inherit it.
        assert_eq!(
            client.try_buy_v2(
                &trader,
                &market_id,
                &Outcome::Yes,
                &BUY_10,
                &0_i128,
                &0u32,
                &(start + 5_000u64)
            ),
            Err(Ok(Error::MarketClosed))
        );
    }

    #[test]
    fn halt_trading_rejects_future_or_after_close() {
        let (env, client, creator, trader, _, _) = setup_market();
        let start = env.ledger().timestamp();
        // 40 days out, so a 7-day backdate is still comfortably before the close.
        let close_in = 40 * 86_400;
        let market_id = new_market_long_close(&env, &client, &creator, close_in, 31);
        client.buy(&trader, &market_id, &Outcome::Yes, &BUY_10, &0_i128);
        env.ledger().set_timestamp(start + 1_000);
        let now = start + 1_000;

        // Never future-dated: a halt records a fact, it cannot schedule one.
        assert_eq!(
            client.try_halt_trading(&market_id, &(now + 1)),
            Err(Ok(Error::InvalidCloseTime))
        );
        // Cannot move the close later than itself: recorded after the nominal
        // close has passed, `effective_at` still has to be at or before it.
        let close_time = start + close_in;
        env.ledger().set_timestamp(close_time + 10);
        assert_eq!(
            client.try_halt_trading(&market_id, &(close_time + 5)),
            Err(Ok(Error::InvalidCloseTime))
        );
        // Backdating is bounded by MAX_BACKDATE_SECS.
        env.ledger().set_timestamp(start + 10 * 86_400);
        assert_eq!(
            client.try_halt_trading(&market_id, &(start + 1)),
            Err(Ok(Error::HaltTooOld))
        );
        // Exactly at the boundary is fine, and `effective_at == now` is too.
        let at = env.ledger().timestamp() - MAX_BACKDATE_SECS;
        client.halt_trading(&market_id, &at);
        assert_eq!(client.get_effective_close(&market_id), at);
        assert_eq!(
            client.try_halt_trading(&market_id, &at),
            Err(Ok(Error::AlreadyHalted))
        );
        // A halt is permanent: the effective close stays at the first one and
        // `close_time` still dominates the nominal view.
        assert_eq!(client.get_early_close(&market_id), Some(at));
        assert_eq!(client.get_market(&market_id).close_time, close_time);
    }

    #[test]
    fn resolve_allowed_after_early_close() {
        let (env, client, creator, trader, _, _) = setup_market();
        let start = env.ledger().timestamp();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(&trader, &market_id, &Outcome::Yes, &BUY_10, &0_i128);
        env.ledger().set_timestamp(start + 1_000);

        // Before the halt the original rule still bites.
        assert_eq!(
            client.try_resolve(&market_id, &Outcome::Yes),
            Err(Ok(Error::NotClosedYet))
        );

        client.halt_trading(&market_id, &(start + 500));
        // The halt is final the moment it is written (resolver-only, no lift),
        // so resolution unlocks immediately.
        client.resolve(&market_id, &Outcome::Yes);
        assert_eq!(
            client.get_market(&market_id).status,
            MarketStatus::Resolved(Outcome::Yes)
        );
        // A resolved market has nothing left to halt. `finalize_early_close`
        // racing a guardian void lands here too, which is why the resolver can
        // treat a failed halt as harmless.
        assert_eq!(
            client.try_halt_trading(&market_id, &(start + 500)),
            Err(Ok(Error::MarketNotOpen))
        );
    }

    #[test]
    fn void_market_still_works_after_a_halt() {
        let (env, client, creator, trader, _, _) = setup_market();
        let start = env.ledger().timestamp();
        let market_id = new_market(&env, &client, &creator, 5000);
        client.buy(&trader, &market_id, &Outcome::Yes, &BUY_10, &0_i128);
        env.ledger().set_timestamp(start + 1_000);
        client.halt_trading(&market_id, &(start + 500));

        // Halting is not resolving: the market stays Open, so the resolver can
        // still call it invalid afterwards.
        client.void_market(&market_id);
        assert_eq!(client.get_market(&market_id).status, MarketStatus::Void);
        let pos = client.get_position(&market_id, &trader);
        assert_eq!(client.redeem(&trader, &market_id), (pos.yes + pos.no) / 2);
    }

    #[test]
    fn wrong_caller_cannot_halt_trading() {
        let (env, client, creator, trader, resolver, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        let at = env.ledger().timestamp();
        let attacker = Address::generate(&env);

        // `halt_trading` authorises the *resolver address*, exactly like
        // `resolve`, so no other key can produce the auth it needs — not the
        // admin, not the creator, not a trader.
        env.set_auths(&[]);
        for signer in [
            attacker.clone(),
            trader.clone(),
            creator.clone(),
            resolver.clone(),
        ]
        .iter()
        .enumerate()
        {
            let (index, address) = signer;
            let result = client
                .mock_auths(&[MockAuth {
                    address,
                    invoke: &MockAuthInvoke {
                        contract: &client.address,
                        fn_name: "halt_trading",
                        args: (market_id, at).into_val(&env),
                        sub_invokes: &[],
                    },
                }])
                .try_halt_trading(&market_id, &at);
            if index == 3 {
                // The resolver key is the one path that must succeed.
                assert_eq!(result, Ok(Ok(())));
            } else {
                assert!(result.is_err(), "non-resolver {index} could halt trading");
                assert_eq!(client.get_early_close(&market_id), None);
            }
        }
    }

    #[test]
    fn last_trade_at_updated() {
        let (env, client, creator, trader, _, _) = setup_market();
        let start = env.ledger().timestamp();
        let market_id = new_market(&env, &client, &creator, 5000);
        // Seeding the pool is not a trade.
        assert_eq!(client.get_last_trade_at(&market_id), 0);

        env.ledger().set_timestamp(start + 10);
        client.buy(&trader, &market_id, &Outcome::Yes, &BUY_10, &0_i128);
        assert_eq!(client.get_last_trade_at(&market_id), start + 10);

        env.ledger().set_timestamp(start + 20);
        let held = client.get_position(&market_id, &trader).yes;
        let (r_sold, r_other, fee_bps) = quote(&client, market_id, &Outcome::Yes);
        let out = math::collateral_out_for_shares(r_sold, r_other, held / 2, fee_bps).unwrap();
        let qs = math::calc_sell(r_sold, r_other, out, fee_bps).unwrap();
        client.sell(&trader, &market_id, &Outcome::Yes, &out, &qs.shares_in);
        assert_eq!(client.get_last_trade_at(&market_id), start + 20);

        // A rejected trade must not move it: the market is closed by then, and
        // the write happens after every check that can fail.
        env.ledger().set_timestamp(start + 30);
        client.halt_trading(&market_id, &(start + 25));
        // `env.events().all()` only reports the *last* invocation, so this is
        // the halt's own event count: `TradingHalted` publishes the whole
        // disclosure window — effective_at, halted_at, close_time, last_trade_at
        // — in that single event, so an indexer never has to re-read the market.
        assert_eq!(env.events().all().events().len(), 1);
        assert_eq!(client.get_last_trade_at(&market_id), start + 20);
        assert_eq!(
            client.try_buy(&trader, &market_id, &Outcome::Yes, &BUY_10, &0_i128),
            Err(Ok(Error::MarketClosed))
        );
        assert_eq!(client.get_last_trade_at(&market_id), start + 20);
    }

    #[test]
    fn unhalted_markets_never_touch_the_early_close_keys() {
        let (env, client, creator, trader, _, _) = setup_market();
        let market_id = new_market(&env, &client, &creator, 5000);
        assert!(!has_entry(&env, &client, DataKey::EarlyClose(market_id)));
        assert_eq!(client.get_early_close(&market_id), None);
        // The compatibility claim in one line: an un-halted market's effective
        // close *is* its close_time, so `assert_tradable` and `resolve` compare
        // against the same number they did before this change.
        assert_eq!(
            client.get_effective_close(&market_id),
            client.get_market(&market_id).close_time
        );
        client.buy(&trader, &market_id, &Outcome::Yes, &BUY_10, &0_i128);
        assert!(has_entry(&env, &client, DataKey::LastTrade(market_id)));
        assert!(!has_entry(&env, &client, DataKey::EarlyClose(market_id)));
    // ----- #17: meta_uri length bound ---------------------------------------

    fn create_with_uri_len(
        env: &Env,
        client: &MarketCoreClient,
        creator: &Address,
        len: u32,
    ) -> u64 {
        client.create_market(
            creator,
            &BytesN::from_array(env, &[9u8; 32]),
            &BytesN::from_array(env, &[199u8; 32]),
            &String::from_bytes(env, &[b'u'; 512][..len as usize]),
            &Category::Other,
            &(env.ledger().timestamp() + 60_000),
            &(100 * 10_000_000_i128),
            &5000u32,
        )
    }

    #[test]
    fn create_market_accepts_meta_uri_at_cap() {
        let (env, client, creator, _, _, _) = setup_market();
        let id = create_with_uri_len(&env, &client, &creator, MAX_META_URI_LEN);
        let m = client.get_market(&id);
        assert_eq!(m.meta_uri.len(), MAX_META_URI_LEN);
    }

    #[test]
    fn create_market_rejects_meta_uri_over_cap() {
        let (env, client, creator, _, _, _) = setup_market();
        assert_eq!(
            client.try_create_market(
                &creator,
                &BytesN::from_array(&env, &[9u8; 32]),
                &BytesN::from_array(&env, &[199u8; 32]),
                &String::from_bytes(&env, &[b'u'; (MAX_META_URI_LEN + 1) as usize]),
                &Category::Other,
                &(env.ledger().timestamp() + 60_000),
                &(100 * 10_000_000_i128),
                &5000u32,
            ),
            Err(Ok(Error::MetaUriTooLong))
        );
        // No market id was consumed by the rejected call.
        assert_eq!(client.market_count(), 0);
    }

    // ----- #19: hot/cold split of the Market record -------------------------

    #[test]
    fn create_market_writes_split_entries_not_the_flat_record() {
        let (env, client, creator, _, _, _) = setup_market();
        let id = new_market(&env, &client, &creator, 5000);
        let (has_hot, has_cold, has_flat) = env.as_contract(&client.address, || {
            (
                env.storage().persistent().has(&DataKey::MarketHot(id)),
                env.storage().persistent().has(&DataKey::MarketCold(id)),
                env.storage().persistent().has(&DataKey::Market(id)),
            )
        });
        assert!(has_hot);
        assert!(has_cold);
        assert!(!has_flat);
        // The exported view is unchanged: same struct, all fields present.
        let m = client.get_market(&id);
        assert_eq!(m.meta_uri, String::from_str(&env, "ipfs://test-market"));
        assert_eq!(m.category, Category::Crypto);
        assert_eq!(m.status, MarketStatus::Open);
    }

    #[test]
    fn legacy_flat_record_trades_and_migrates_without_losing_metadata() {
        let (env, client, creator, trader, _, _) = setup_market();
        new_market(&env, &client, &creator, 5000);
        let id = 1u64;
        // Simulate a market written before the split: only the flat record.
        let flat = Market {
            creator: creator.clone(),
            question_hash: BytesN::from_array(&env, &[5u8; 32]),
            resolution_hash: BytesN::from_array(&env, &[150u8; 32]),
            meta_uri: String::from_str(&env, "ipfs://legacy-market"),
            category: Category::Sports,
            close_time: env.ledger().timestamp() + 60_000,
            fee_bps: 100,
            status: MarketStatus::Open,
            reserve_yes: 50 * 10_000_000,
            reserve_no: 50 * 10_000_000,
            sets_minted: 100 * 10_000_000,
            fees_accrued: 0,
            lp_claimed: false,
        };
        env.as_contract(&client.address, || {
            env.storage().persistent().set(&DataKey::Market(id), &flat);
        });

        // Readable through the assembled view.
        assert_eq!(client.get_market(&id), flat);

        // Tradeable through the hot path, which migrates on write.
        client.buy(&trader, &id, &Outcome::Yes, &(10 * 10_000_000), &0);

        let (has_hot, has_cold, has_flat, cold) = env.as_contract(&client.address, || {
            (
                env.storage().persistent().has(&DataKey::MarketHot(id)),
                env.storage().persistent().has(&DataKey::MarketCold(id)),
                env.storage().persistent().has(&DataKey::Market(id)),
                env.storage()
                    .persistent()
                    .get::<_, MarketCold>(&DataKey::MarketCold(id)),
            )
        });
        assert!(has_hot);
        assert!(has_cold);
        assert!(!has_flat);
        // The fields the trade path never read survived the migration.
        let cold = cold.unwrap();
        assert_eq!(
            cold.meta_uri,
            String::from_str(&env, "ipfs://legacy-market")
        );
        assert_eq!(cold.question_hash, BytesN::from_array(&env, &[5u8; 32]));
        assert_eq!(cold.resolution_hash, BytesN::from_array(&env, &[150u8; 32]));
        assert_eq!(cold.category, Category::Sports);
        let after = client.get_market(&id);
        // Gnosis-style pool: buying YES shrinks the YES reserve (price up).
        assert!(after.reserve_yes < flat.reserve_yes);
        assert_eq!(after.meta_uri, flat.meta_uri);
    }

    // ----- #17/#19: worst-case footprint proofs -------------------------------

    use soroban_sdk::xdr::ToXdr;

    #[test]
    fn hot_entry_strictly_smaller_than_flat_record_at_cap() {
        let (env, client, creator, _, _, _) = setup_market();
        let id = create_with_uri_len(&env, &client, &creator, MAX_META_URI_LEN);
        // `Market` is exactly the record every trade read AND rewrote before
        // the split; `MarketHot` is what a trade reads and rewrites now.
        let flat = client.get_market(&id);
        let hot = MarketHot::from(&flat);
        let flat_bytes = flat.clone().to_xdr(&env).len();
        let hot_bytes = hot.clone().to_xdr(&env).len();
        let cold_bytes = MarketCold::from(&flat).to_xdr(&env).len();
        std::println!(
            "per-trade record at max meta_uri ({}B): flat Market = {} B, MarketHot = {} B; cold = {} B, worst-case total = {} B",
            MAX_META_URI_LEN, flat_bytes, hot_bytes, cold_bytes,
            hot_bytes + cold_bytes,
        );
        assert!(hot_bytes < flat_bytes);
        // Worst-case per-market storage: both entries are bounded because
        // `meta_uri` is capped (#17) and every other field is fixed-size.
        assert!(hot_bytes + cold_bytes <= 1_024);
    }

    #[test]
    fn trade_footprint_at_cap_within_budget() {
        let (env, client, creator, trader, _, _) = setup_market();
        let id = create_with_uri_len(&env, &client, &creator, MAX_META_URI_LEN);
        env.cost_estimate().budget().reset_unlimited();
        client.buy(
            &trader,
            &id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        let used = env.cost_estimate().resources();
        std::println!(
            "buy on a worst-case market (meta_uri at the {}B cap): {} instructions, {} mem_bytes, {} disk reads",
            MAX_META_URI_LEN, used.instructions, used.mem_bytes,
            used.disk_read_entries
        );
        // Network budget is 400M instructions / 40 MiB per transaction;
        // a single trade must stay orders of magnitude under it even with a
        // market created at the largest legal metadata size.
        assert!(used.instructions <= 100_000_000);
        assert!(used.mem_bytes <= 5_000_000);
    }

    #[test]
    fn trade_path_never_touches_the_cold_record() {
        let (env, client, creator, trader, _, _) = setup_market();
        let id = create_with_uri_len(&env, &client, &creator, MAX_META_URI_LEN);
        // Delete the metadata entry entirely. If any trade, resolution or
        // settlement path still needed the flat record, it would fail here.
        remove_side_entry(&env, &client, DataKey::MarketCold(id));
        client.buy(
            &trader,
            &id,
            &Outcome::Yes,
            &(10 * 10_000_000_i128),
            &0_i128,
        );
        client.sell(
            &trader,
            &id,
            &Outcome::Yes,
            &(5 * 10_000_000_i128),
            &10_000_000_000_i128,
        );
        client.sweep_fees(&id);
        env.ledger()
            .set_timestamp(env.ledger().timestamp() + 60_001);
        client.resolve(&id, &Outcome::Yes);
        client.redeem(&trader, &id);
        // `get_market` — the one view that assembles metadata — fails loudly
        // rather than serving a record that silently lost the cold fields.
        assert_eq!(client.try_get_market(&id), Err(Ok(Error::MarketNotFound)));
        // ...and the surviving hot entry still holds the post-trade state.
        let hot = env.as_contract(&client.address, || {
            env.storage()
                .persistent()
                .get::<_, MarketHot>(&DataKey::MarketHot(id))
                .unwrap()
        });
        assert_eq!(hot.status, MarketStatus::Resolved(Outcome::Yes));
    }

    // ----- #25: on-chain market directories ---------------------------------
    // Open / category / holder directories must stay consistent with the
    // ground-truth `Market` / `Position` entries on every mutation path
    // (create, buy, sell, resolve, void, redeem, transfer, rebuild).

    const UNIT: i128 = 10_000_000;

    fn pget_u64(env: &Env, client: &MarketCoreClient, key: &DataKey) -> Option<u64> {
        let contract = client.address.clone();
        env.as_contract(&contract, || {
            env.storage().persistent().get::<DataKey, u64>(key)
        })
    }

    fn pget_u32(env: &Env, client: &MarketCoreClient, key: &DataKey) -> Option<u32> {
        let contract = client.address.clone();
        env.as_contract(&contract, || {
            env.storage().persistent().get::<DataKey, u32>(key)
        })
    }

    /// `Vec<u64>` (contract side) to a sorted std Vec for set comparisons.
    fn ids_of(v: &Vec<u64>) -> std::vec::Vec<u64> {
        let mut out = std::vec::Vec::new();
        let mut i = 0u32;
        while i < v.len() {
            out.push(v.get(i).unwrap());
            i += 1;
        }
        out
    }

    /// Directory slots in storage order (NOT sorted): this is what clients
    /// page through, and the swap-remove tests pin its exact shape.
    fn raw_dir<F>(env: &Env, client: &MarketCoreClient, count: u32, at: F) -> std::vec::Vec<u64>
    where
        F: Fn(u32) -> DataKey,
    {
        let mut out = std::vec::Vec::new();
        let mut i = 0u32;
        while i < count {
            out.push(
                pget_u64(env, client, &at(i))
                    .expect("directory slot missing while count covers it"),
            );
            i += 1;
        }
        out
    }

    /// Ground truth by raw scan: ids with `Market(id)` in `Open` status.
    fn open_by_status_scan(env: &Env, client: &MarketCoreClient) -> std::vec::Vec<u64> {
        let contract = client.address.clone();
        let mut expected = std::vec::Vec::new();
        let n = client.market_count();
        let mut id = 0u64;
        while id < n {
            let m = env.as_contract(&contract, || {
                env.storage()
                    .persistent()
                    .get::<DataKey, Market>(&DataKey::Market(id))
            });
            if let Some(m) = m {
                if m.status == MarketStatus::Open {
                    expected.push(id);
                }
            }
            id += 1;
        }
        expected.sort();
        expected
    }

    /// Cross-check the open directory against the ground truth: same set of
    /// ids, exact count, dense `OpenAt` slots, and matching `OpenIndex`
    /// back-pointers for every entry.
    fn assert_open_consistent(env: &Env, client: &MarketCoreClient) {
        let raw = raw_dir(env, client, client.open_count(), DataKey::OpenAt);
        let mut got = raw.clone();
        got.sort();
        got.dedup();
        assert_eq!(
            got,
            open_by_status_scan(env, client),
            "open directory mismatch"
        );
        let mut i = 0usize;
        while i < raw.len() {
            assert_eq!(
                pget_u32(env, client, &DataKey::OpenIndex(raw[i])),
                Some(i as u32),
                "stale OpenIndex back-pointer for market {}",
                raw[i]
            );
            i += 1;
        }
    }

    /// Same cross-check for one holder's directory against its positions.
    fn assert_holder_consistent(env: &Env, client: &MarketCoreClient, holder: &Address) {
        let contract = client.address.clone();
        let n = client.market_count();
        let mut expected = std::vec::Vec::new();
        let mut id = 0u64;
        while id < n {
            let p = env.as_contract(&contract, || {
                env.storage()
                    .persistent()
                    .get::<DataKey, Position>(&DataKey::Position(id, holder.clone()))
            });
            if let Some(p) = p {
                if p.yes > 0 || p.no > 0 {
                    expected.push(id);
                }
            }
            id += 1;
        }
        expected.sort();
        let raw = raw_dir(env, client, client.holder_count(&holder), |i| {
            DataKey::HolderAt(holder.clone(), i)
        });
        let mut got = raw.clone();
        got.sort();
        got.dedup();
        assert_eq!(got, expected, "holder directory mismatch");
        let mut i = 0usize;
        while i < raw.len() {
            assert_eq!(
                pget_u32(env, client, &DataKey::HolderIndex(holder.clone(), raw[i])),
                Some(i as u32),
                "stale HolderIndex back-pointer for market {}",
                raw[i]
            );
            i += 1;
        }
    }

    /// Largest `collateral_out` whose `quote_sell` still consumes at most
    /// `have` shares. A quote that fails as `InvalidAmount` means the floor
    /// rounds the consumed share count to zero — i.e. the amount is too
    /// *small*, so it counts as feasible; that makes feasibility a clean
    /// true..true,false..false predicate over the search range.
    fn max_fitable_sell(
        client: &MarketCoreClient,
        market_id: u64,
        outcome: &Outcome,
        have: i128,
    ) -> i128 {
        let feasible = |co: i128| -> bool {
            match client.try_quote_sell(&market_id, outcome, &co) {
                Ok(Ok(shares)) => shares <= have,
                Err(Ok(Error::InvalidAmount)) => true,
                _ => false,
            }
        };
        let mut lo: i128 = 1;
        let mut hi: i128 = 100_000 * UNIT; // far above any pool used in tests
        assert!(feasible(lo), "1-lamport sell must always fit");
        while lo < hi {
            let mid = lo + (hi - lo + 1) / 2;
            if feasible(mid) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        lo
    }

    /// Smallest `collateral_out` whose `quote_sell` consumes at least
    /// `want` shares, and the consumed count at that collateral. `None`
    /// when the search bound is too small to consume `want` at all.
    fn min_covering_sell(
        client: &MarketCoreClient,
        market_id: u64,
        outcome: &Outcome,
        want: i128,
    ) -> Option<(i128, i128)> {
        let covers = |co: i128| -> bool {
            matches!(client.try_quote_sell(&market_id, outcome, &co), Ok(Ok(s)) if s >= want)
        };
        let mut hi: i128 = 100_000 * UNIT; // far above any pool used in tests
        if !covers(hi) {
            return None;
        }
        let mut lo: i128 = 1;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if covers(mid) {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        Some((lo, client.quote_sell(&market_id, outcome, &lo)))
    }

    /// Smallest `collateral_in` whose `quote_buy` mints at least `want`
    /// shares (the buy staircase is dense at the bottom, so the first
    /// collateral that covers 1 share mints exactly 1).
    fn min_covering_buy(
        client: &MarketCoreClient,
        market_id: u64,
        outcome: &Outcome,
        want: i128,
    ) -> i128 {
        let covers = |co: i128| -> bool {
            matches!(client.try_quote_buy(&market_id, outcome, &co), Ok(Ok(s)) if s >= want)
        };
        let mut lo: i128 = 1;
        let mut hi: i128 = 10 * UNIT;
        assert!(covers(hi), "10 UNIT must mint a share");
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if covers(mid) {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        lo
    }

    /// Sell the trader's whole `outcome` position through the AMM. The AMM
    /// is collateral-driven (`sell` computes the consumed shares from
    /// `collateral_out` with ceil rounding), and near the top of a
    /// convex sell curve one lamport can jump past the exact share count,
    /// so a naive maximal sell can strand a 1-share tail that no
    /// collateral amount can consume on its own (the minimum sell consumes
    /// two shares). Selling *exact* chunks — the smallest collateral whose
    /// quote covers the target, halving the target whenever the staircase
    /// skips it — always lands on zero. Bounded number of rounds.
    fn sell_position_entirely(
        _env: &Env,
        client: &MarketCoreClient,
        trader: &Address,
        market_id: u64,
        outcome: Outcome,
    ) {
        let mut left = match outcome {
            Outcome::Yes => client.get_position(&market_id, trader).yes,
            Outcome::No => client.get_position(&market_id, trader).no,
        };
        assert!(left > 0, "nothing to sell");
        let mut rounds = 0;
        while left > 0 {
            rounds += 1;
            assert!(rounds < 64, "sell-to-empty did not converge");
            // Try to sell the whole remainder in one exact step; if the
            // staircase skips `left`, aim at progressively smaller exact
            // chunks until one lands.
            let mut target = left;
            let mut sold_now = 0i128;
            while target >= 2 {
                if let Some((co, got)) = min_covering_sell(client, market_id, &outcome, target) {
                    if got == target {
                        client.sell(trader, &market_id, &outcome, &co, &target);
                        sold_now = got;
                        break;
                    }
                }
                target /= 2;
            }
            if sold_now == 0 && left > 16 {
                // No exact chunk within the search bound (position larger
                // than one maximal sell): shrink with the biggest sell that
                // fits, then re-aim at an exact finish next round.
                let co = max_fitable_sell(client, market_id, &outcome, left);
                client.sell(trader, &market_id, &outcome, &co, &left);
            } else if sold_now == 0 {
                // Tiny tail. The minimum sell consumes 2 shares (ceil on
                // gross + liquidity-curve bump) and the share staircase at
                // this scale skips some counts, so a leftover of e.g. 1
                // share has no collateral that clears it. Try small exact
                // collateral sells; if none hits, top the position up by
                // the minimum 1-share buy and retry.
                let mut attempts = 0;
                while sold_now == 0 {
                    attempts += 1;
                    assert!(attempts <= 8, "small-tail sell did not converge");
                    assert!(left >= 1, "position already empty");
                    let mut co = 1i128;
                    while co <= 64 && sold_now == 0 {
                        if let Ok(Ok(s)) = client.try_quote_sell(&market_id, &outcome, &co) {
                            if s == left {
                                client.sell(trader, &market_id, &outcome, &co, &s);
                                sold_now = s;
                            }
                        }
                        co += 1;
                    }
                    if sold_now == 0 {
                        let co_b = min_covering_buy(client, market_id, &outcome, 1);
                        client.buy(trader, &market_id, &outcome, &co_b, &0_i128);
                        left = match outcome {
                            Outcome::Yes => client.get_position(&market_id, trader).yes,
                            Outcome::No => client.get_position(&market_id, trader).no,
                        };
                    }
                }
            }
            left = match outcome {
                Outcome::Yes => client.get_position(&market_id, trader).yes,
                Outcome::No => client.get_position(&market_id, trader).no,
            };
        }
        assert_eq!(left, 0, "full sell must empty the position");
    }

    #[test]
    fn open_directory_tracks_create_resolve_void() {
        let (env, client, creator, _, _, _) = setup_market();
        let m0 = new_market(&env, &client, &creator, 5000);
        let m1 = new_market(&env, &client, &creator, 5000);
        let m2 = new_market(&env, &client, &creator, 5000);

        assert_eq!(client.open_count(), 3);
        assert_eq!(ids_of(&client.open_markets(&0, &10)), std::vec![m0, m1, m2]);

        // resolve removes from the open directory only after close_time
        let close = client.get_market(&m1).close_time;
        assert_eq!(
            client.try_resolve(&m1, &Outcome::Yes),
            Err(Ok(Error::NotClosedYet))
        );
        env.ledger().set_timestamp(close + 1);
        client.resolve(&m1, &Outcome::Yes);
        assert_eq!(client.open_count(), 2);
        assert_eq!(ids_of(&client.open_markets(&0, &10)), std::vec![m0, m2]);
        assert_open_consistent(&env, &client);

        // void removes too, and removal is idempotent-safe (double final fails)
        client.void_market(&m2);
        assert_eq!(ids_of(&client.open_markets(&0, &10)), std::vec![m0]);
        assert!(client.try_void_market(&m2).is_err());
        assert_open_consistent(&env, &client);

        client.void_market(&m0);
        assert_eq!(client.open_count(), 0);
        assert_eq!(client.open_markets(&0, &10).len(), 0);
        assert_open_consistent(&env, &client);
    }

    #[test]
    fn swap_remove_first_middle_last() {
        let (env, client, creator, _, _, _) = setup_market();
        let ids: std::vec::Vec<u64> = (0..5)
            .map(|_| new_market(&env, &client, &creator, 5000))
            .collect();
        assert_eq!(
            raw_dir(&env, &client, client.open_count(), DataKey::OpenAt),
            ids
        );

        // remove FIRST (index 0 of 5): the last entry moves into slot 0
        client.void_market(&ids[0]);
        assert_eq!(
            raw_dir(&env, &client, client.open_count(), DataKey::OpenAt),
            std::vec![4, 1, 2, 3]
        );
        assert_eq!(pget_u32(&env, &client, &DataKey::OpenIndex(4)), Some(0));
        assert_eq!(pget_u32(&env, &client, &DataKey::OpenIndex(0)), None);
        assert_open_consistent(&env, &client);

        // remove MIDDLE (market 2 sits at index 2 of 4): last entry (3) moves in
        client.void_market(&ids[2]);
        assert_eq!(
            raw_dir(&env, &client, client.open_count(), DataKey::OpenAt),
            std::vec![4, 1, 3]
        );
        assert_eq!(pget_u32(&env, &client, &DataKey::OpenIndex(3)), Some(2));
        assert_open_consistent(&env, &client);

        // remove LAST (market 3 is at the final index): no moved entry at all
        client.void_market(&ids[3]);
        assert_eq!(
            raw_dir(&env, &client, client.open_count(), DataKey::OpenAt),
            std::vec![4, 1]
        );
        assert_eq!(pget_u64(&env, &client, &DataKey::OpenAt(2)), None);
        assert_eq!(pget_u32(&env, &client, &DataKey::OpenCount), Some(2));

        // drain the rest, both directions of the index shrink covered
        client.void_market(&ids[4]);
        client.void_market(&ids[1]);
        assert_eq!(client.open_count(), 0);
        assert_eq!(pget_u64(&env, &client, &DataKey::OpenAt(0)), None);
        assert_eq!(pget_u32(&env, &client, &DataKey::OpenCount), Some(0));
        for id in &ids {
            assert_eq!(pget_u32(&env, &client, &DataKey::OpenIndex(*id)), None);
        }
    }

    #[test]
    fn category_directory_append_only() {
        let (env, client, creator, _, _, _) = setup_market();
        let mk = |category: Category, bps: u32, env: &Env, client: &MarketCoreClient| {
            client.create_market(
                &creator,
                &BytesN::from_array(env, &[7u8; 32]),
                &BytesN::from_array(env, &[17u8; 32]),
                &String::from_str(env, "ipfs://categories"),
                &category,
                &(env.ledger().timestamp() + 60_000),
                &(100 * UNIT),
                &bps,
            )
        };
        let c0 = mk(Category::Crypto, 5000, &env, &client);
        let m0 = mk(Category::Macro, 5000, &env, &client);
        let c1 = mk(Category::Crypto, 5000, &env, &client);
        let c2 = mk(Category::Crypto, 5000, &env, &client);

        assert_eq!(client.category_count(&Category::Crypto), 3);
        assert_eq!(client.category_count(&Category::Macro), 1);
        assert_eq!(client.category_count(&Category::Sports), 0);
        assert_eq!(
            ids_of(&client.markets_by_category(&Category::Crypto, &0, &50)),
            std::vec![c0, c1, c2]
        );
        assert_eq!(
            ids_of(&client.markets_by_category(&Category::Macro, &0, &50)),
            std::vec![m0]
        );
        assert_eq!(
            client.markets_by_category(&Category::Sports, &0, &50).len(),
            0
        );

        // finality does NOT touch category directories: append-only, keeps
        // resolved/voided markets (they remain browsable history).
        let close = client.get_market(&c1).close_time;
        env.ledger().set_timestamp(close + 1);
        client.resolve(&c1, &Outcome::No);
        client.void_market(&c2);
        assert_eq!(client.category_count(&Category::Crypto), 3);
        assert_eq!(
            ids_of(&client.markets_by_category(&Category::Crypto, &0, &50)),
            std::vec![c0, c1, c2]
        );
        assert_eq!(client.open_count(), 2);
        assert_open_consistent(&env, &client);
    }

    #[test]
    fn holder_directory_add_on_first_buy_remove_on_full_sell() {
        let (env, client, creator, trader, _, _) = setup_market();
        let m = new_market(&env, &client, &creator, 5000);
        let m2 = new_market(&env, &client, &creator, 5000);

        assert_eq!(client.holder_count(&trader), 0);
        assert_holder_consistent(&env, &client, &trader);

        // first buy in `m` adds the market to the holder directory
        client.buy(&trader, &m, &Outcome::Yes, &(10 * UNIT), &0_i128);
        assert_eq!(client.holder_count(&trader), 1);
        assert_eq!(ids_of(&client.markets_of(&trader, &0, &50)), std::vec![m]);
        assert_holder_consistent(&env, &client, &trader);

        // first buy in a second market appends
        client.buy(&trader, &m2, &Outcome::Yes, &(2 * UNIT), &0_i128);
        assert_eq!(client.holder_count(&trader), 2);
        assert_eq!(
            ids_of(&client.markets_of(&trader, &0, &50)),
            std::vec![m, m2]
        );

        // full sell in `m` removes it (swap-remove: `m2` moves into slot 0)
        sell_position_entirely(&env, &client, &trader, m, Outcome::Yes);
        assert_eq!(client.holder_count(&trader), 1);
        assert_eq!(ids_of(&client.markets_of(&trader, &0, &50)), std::vec![m2]);
        assert_eq!(
            pget_u32(&env, &client, &DataKey::HolderIndex(trader.clone(), m)),
            None
        );
        assert_holder_consistent(&env, &client, &trader);

        // and fully selling the last market empties the directory
        sell_position_entirely(&env, &client, &trader, m2, Outcome::Yes);
        assert_eq!(client.holder_count(&trader), 0);
        assert_eq!(client.markets_of(&trader, &0, &50).len(), 0);
        assert_holder_consistent(&env, &client, &trader);
    }

    #[test]
    fn holder_directory_unchanged_on_additional_buy() {
        let (env, client, creator, trader, _, _) = setup_market();
        let m = new_market(&env, &client, &creator, 5000);

        // first buy: the holder directory grows by three written entries
        // (HolderAt, HolderIndex, HolderCount) on top of the position work.
        client.buy(&trader, &m, &Outcome::Yes, &(10 * UNIT), &0_i128);
        let first_buy_writes = env.cost_estimate().resources().write_entries;

        let snapshot = raw_dir(&env, &client, client.holder_count(&trader), |i| {
            DataKey::HolderAt(trader.clone(), i)
        });

        // additional buy into the same market (other outcome): position work
        // only, ZERO directory writes and a byte-identical directory.
        client.buy(&trader, &m, &Outcome::No, &(5 * UNIT), &0_i128);
        let more_buy_writes = env.cost_estimate().resources().write_entries;

        assert_eq!(
            raw_dir(&env, &client, client.holder_count(&trader), |i| {
                DataKey::HolderAt(trader.clone(), i)
            }),
            snapshot
        );
        assert_eq!(client.holder_count(&trader), 1);
        assert_eq!(
            first_buy_writes - more_buy_writes,
            3,
            "an additional buy must not write any directory entry"
        );

        // selling down within the position (still non-empty) also leaves the
        // directory untouched.
        client.sell(&trader, &m, &Outcome::Yes, &(1 * UNIT), &i128::MAX);
        assert_eq!(
            raw_dir(&env, &client, client.holder_count(&trader), |i| {
                DataKey::HolderAt(trader.clone(), i)
            }),
            snapshot
        );
        assert_holder_consistent(&env, &client, &trader);
    }

    #[test]
    fn redeem_removes_from_holder_directory() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let loser = Address::generate(&env);
        soroban_sdk::token::StellarAssetClient::new(&env, &collateral).mint(&loser, &(1000 * UNIT));

        let m = new_market(&env, &client, &creator, 5000);
        client.buy(&trader, &m, &Outcome::Yes, &(10 * UNIT), &0_i128);
        client.buy(&loser, &m, &Outcome::No, &(5 * UNIT), &0_i128);
        assert_eq!(client.holder_count(&trader), 1);
        assert_eq!(client.holder_count(&loser), 1);

        let close = client.get_market(&m).close_time;
        env.ledger().set_timestamp(close + 1);
        client.resolve(&m, &Outcome::Yes);

        // winning holder redeems and leaves the directory
        assert!(client.redeem(&trader, &m) > 0);
        assert_eq!(client.holder_count(&trader), 0);
        assert_eq!(
            pget_u32(&env, &client, &DataKey::HolderIndex(trader.clone(), m)),
            None
        );

        // losing holder redeems a zero payout and also leaves
        assert_eq!(client.redeem(&loser, &m), 0);
        assert_eq!(client.holder_count(&loser), 0);
        assert_holder_consistent(&env, &client, &trader);
        assert_holder_consistent(&env, &client, &loser);
    }

    #[test]
    fn creator_seed_position_listed() {
        let (env, client, creator, _, _, _) = setup_market();
        // asymmetric seed: the creator keeps the leftover YES shares
        let m = new_market(&env, &client, &creator, 6800);
        assert_eq!(client.holder_count(&creator), 1);
        assert_eq!(ids_of(&client.markets_of(&creator, &0, &50)), std::vec![m]);
        assert!(client.get_position(&m, &creator).yes > 0);
        assert_holder_consistent(&env, &client, &creator);

        // a 50/50 seed leaves the creator no position, so nothing is listed
        let m2 = new_market(&env, &client, &creator, 5000);
        assert_eq!(client.holder_count(&creator), 1);
        assert_eq!(ids_of(&client.markets_of(&creator, &0, &50)), std::vec![m]);
        assert_eq!(client.get_position(&m2, &creator).yes, 0);
        assert_eq!(client.get_position(&m2, &creator).no, 0);
        assert_holder_consistent(&env, &client, &creator);
    }

    #[test]
    fn pagination_limits_and_out_of_range() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        soroban_sdk::token::StellarAssetClient::new(&env, &collateral)
            .mint(&creator, &(20_000 * UNIT));

        // 52 open markets: more than one MAX_PAGE (50)
        let mut ids = std::vec::Vec::new();
        for _ in 0..52 {
            ids.push(new_market(&env, &client, &creator, 5000));
        }
        assert_eq!(client.open_count(), 52);

        // `limit` is capped at MAX_PAGE no matter how large the request is
        let page = client.open_markets(&0, &100);
        assert_eq!(page.len(), MAX_PAGE);
        assert_eq!(ids_of(&page), ids[..50].to_vec());
        let rest = client.open_markets(&MAX_PAGE, &100);
        assert_eq!(ids_of(&rest), ids[50..].to_vec());
        // paging with limit 0 returns nothing
        assert_eq!(client.open_markets(&0, &0).len(), 0);
        // start beyond the end is an empty page, never a trap
        assert_eq!(client.open_markets(&52, &10).len(), 0);
        assert_eq!(client.open_markets(&1_000_000, &10).len(), 0);

        // same behaviour for the other two directories
        assert_eq!(
            client
                .markets_by_category(&Category::Crypto, &0, &100)
                .len(),
            MAX_PAGE
        );
        assert_eq!(
            client
                .markets_by_category(&Category::Crypto, &50, &100)
                .len(),
            2
        );
        assert_eq!(
            client
                .markets_by_category(&Category::Crypto, &52, &10)
                .len(),
            0
        );
        assert_eq!(
            client.markets_by_category(&Category::Sports, &0, &10).len(),
            0
        );

        for m in ids.iter().take(51) {
            client.buy(&trader, m, &Outcome::Yes, &(10 * UNIT), &0_i128);
        }
        assert_eq!(client.holder_count(&trader), 51);
        assert_eq!(client.markets_of(&trader, &0, &100).len(), MAX_PAGE);
        assert_eq!(client.markets_of(&trader, &MAX_PAGE, &100).len(), 1);
        assert_eq!(client.markets_of(&trader, &51, &10).len(), 0);
        assert_open_consistent(&env, &client);
        assert_holder_consistent(&env, &client, &trader);
    }

    /// Deterministic LCG (no rand dependency in a `no_std` test module).
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (self.0 >> 33) as u64
        }
    }

    #[test]
    fn directory_consistency_random_sequences() {
        let (env, client, creator, trader, _, collateral) = setup_market();
        let token_admin = soroban_sdk::token::StellarAssetClient::new(&env, &collateral);
        let mut holders = std::vec::Vec::new();
        holders.push(trader);
        for _ in 1..4 {
            let h = Address::generate(&env);
            token_admin.mint(&h, &(100_000 * UNIT));
            holders.push(h);
        }
        token_admin.mint(&creator, &(100_000 * UNIT));

        let mut rng = Lcg(0x9E37_79B9_7F4A_7C15);
        let mut created: std::vec::Vec<u64> = std::vec::Vec::new();
        let cats = [
            Category::Crypto,
            Category::Macro,
            Category::Geopolitics,
            Category::Sports,
            Category::Culture,
            Category::Other,
        ];

        for step in 0..90u64 {
            let r = rng.next();
            match r % 7 {
                0 | 1 => {
                    let id = client.create_market(
                        &creator,
                        &BytesN::from_array(&env, &[step as u8; 32]),
                        &BytesN::from_array(&env, &[step as u8; 32]),
                        &String::from_str(&env, "ipfs://lcg"),
                        &cats[(r >> 7) as usize % cats.len()],
                        &(env.ledger().timestamp() + 60_000),
                        &(100 * UNIT),
                        &(5000u32 + ((r >> 13) as u32 % 4000)),
                    );
                    created.push(id);
                }
                2 | 3 => {
                    // trade one of two outcomes in a random market; failed
                    // trades (closed/not open/liquidity) are skipped, matching
                    // what a live deployment would see
                    if created.is_empty() {
                        continue;
                    }
                    let m = created[(r >> 19) as usize % created.len()];
                    let h = &holders[(r >> 25) as usize % holders.len()];
                    let o = if r & (1 << 30) != 0 {
                        Outcome::Yes
                    } else {
                        Outcome::No
                    };
                    let amount = (1 + ((r >> 37) % 4)) as i128 * UNIT;
                    if !client.try_buy(h, &m, &o, &amount, &0_i128).is_ok() {
                        let _ = client.try_sell(h, &m, &o, &amount, &i128::MAX);
                    }
                }
                4 => {
                    if !created.is_empty() {
                        let m = created[(r >> 19) as usize % created.len()];
                        let _ = client.try_void_market(&m);
                    }
                }
                5 => {
                    // move time past every market's close so resolves/redeems
                    // below become legal (later creates get fresh close times)
                    env.ledger()
                        .set_timestamp(env.ledger().timestamp() + 60_001);
                }
                _ => {
                    if !created.is_empty() {
                        let m = created[(r >> 19) as usize % created.len()];
                        let h = &holders[(r >> 25) as usize % holders.len()];
                        let _ = client.try_redeem(h, &m);
                    }
                }
            }
        }

        // after the whole sequence, all three directories must agree with the
        // ground truth
        assert_open_consistent(&env, &client);
        for h in &holders {
            assert_holder_consistent(&env, &client, h);
        }
        assert_holder_consistent(&env, &client, &creator);

        // category directories: dense slots, exact counts, correct membership
        let contract = client.address.clone();
        let mut per_cat = std::vec::Vec::new();
        for cat in cats {
            let count = client.category_count(&cat);
            let raw = raw_dir(&env, &client, count, |i| DataKey::CategoryAt(cat, i));
            let mut expected = std::vec::Vec::new();
            let mut id = 0u64;
            while id < client.market_count() {
                if let Some(m) = env.as_contract(&contract, || {
                    env.storage()
                        .persistent()
                        .get::<DataKey, Market>(&DataKey::Market(id))
                }) {
                    if m.category == cat {
                        expected.push(id);
                    }
                }
                id += 1;
            }
            assert_eq!(raw, expected, "category directory {cat:?} drifted");
            assert_eq!(
                pget_u64(&env, &client, &DataKey::CategoryAt(cat, count)),
                None,
                "category directory {cat:?} has a hole past its count"
            );
            per_cat.push(raw.len() as u32);
        }
        assert_eq!(
            per_cat.iter().sum::<u32>(),
            client.market_count() as u32,
            "every created market is in exactly one category directory"
        );
    }

    #[test]
    fn rebuild_open_index_admin_only() {
        let (env, client, creator, trader, _, _) = setup_market();
        let m0 = new_market(&env, &client, &creator, 5000);

        // Simulate a legacy market: written straight into storage (as an
        // upgraded deployment's pre-existing markets would look) with no
        // open-directory entry at all.
        let legacy = Market {
            creator: creator.clone(),
            question_hash: BytesN::from_array(&env, &[9u8; 32]),
            resolution_hash: BytesN::from_array(&env, &[19u8; 32]),
            meta_uri: String::from_str(&env, "ipfs://legacy"),
            category: Category::Crypto,
            close_time: env.ledger().timestamp() + 60_000,
            fee_bps: 100,
            status: MarketStatus::Open,
            reserve_yes: 50 * UNIT,
            reserve_no: 50 * UNIT,
            sets_minted: 100 * UNIT,
            fees_accrued: 0,
            lp_claimed: false,
        };
        let contract = client.address.clone();
        env.as_contract(&contract, || {
            env.storage().persistent().set(&DataKey::Market(7), &legacy);
            // Move NextId past the legacy id so `market_count()` covers it
            // (an upgraded deployment would already be counting past its
            // pre-existing markets).
            env.storage().instance().set(&DataKey::NextId, &8u64);
        });
        assert_eq!(client.open_count(), 1);

        // Only the admin may rebuild.
        env.set_auths(&[]);
        assert!(client
            .mock_auths(&[MockAuth {
                address: &trader,
                invoke: &MockAuthInvoke {
                    contract: &client.address,
                    fn_name: "rebuild_open_index",
                    args: (0u64, 10u64).into_val(&env),
                    sub_invokes: &[],
                },
            }])
            .try_rebuild_open_index(&0, &10)
            .is_err());

        // admin backfill: adds market 7, skips already-indexed m0, ignores
        // absent ids and non-open markets.
        env.mock_all_auths();
        let added = client.rebuild_open_index(&0, &10);
        assert_eq!(added, 1);
        assert_eq!(client.open_count(), 2);
        let mut expect = std::vec![m0, 7u64];
        expect.sort();
        assert_eq!(ids_of(&client.open_markets(&0, &10)), expect);
        assert_open_consistent(&env, &client);

        // idempotent: re-running the same batch adds nothing
        assert_eq!(client.rebuild_open_index(&0, &10), 0);
        assert_eq!(client.open_count(), 2);

        // voiding the backfilled market removes it normally (the rebuild gave
        // it the reverse index the swap-remove needs)
        client.void_market(&7);
        assert_eq!(client.open_count(), 1);
        assert_open_consistent(&env, &client);

        // batch bounds: end < start, or more than MAX_BACKFILL_BATCH ids
        assert_eq!(
            client.try_rebuild_open_index(&10, &5),
            Err(Ok(Error::InvalidAmount))
        );
        assert_eq!(
            client.try_rebuild_open_index(&0, &(MAX_BACKFILL_BATCH + 2)),
            Err(Ok(Error::InvalidAmount))
        );
    }

    #[test]
    #[should_panic(expected = "Error(Contract, #41)")]
    fn directory_remove_traps_on_archived_slot() {
        // A swap-remove whose reverse index exists but whose last `OpenAt`
        // slot was archived by rent must trap (Error #27) instead of silently
        // corrupting the directory; the entry has to be restored first (see
        // the directory notes in docs/architecture.md) before the transition.
        let (env, client, creator, _, _, _) = setup_market();
        let m0 = new_market(&env, &client, &creator, 5000);
        let _m1 = new_market(&env, &client, &creator, 5000);
        assert_eq!(
            raw_dir(&env, &client, client.open_count(), DataKey::OpenAt),
            std::vec![m0, 1]
        );
        // simulate the rent-loss of the LAST directory slot only
        remove_side_entry(&env, &client, DataKey::OpenAt(1));
        client.void_market(&m0); // swap-remove would move slot 1 into slot 0
    }

    #[test]
    fn directory_write_costs() {
        // Measurements for docs/architecture.md: ledger-entry writes per
        // mutation path with and without the directories (#25). Run with
        // `cargo test -p market-core directory_write_costs -- --nocapture`.
        let (env, client, creator, trader, _, collateral) = setup_market();
        soroban_sdk::token::StellarAssetClient::new(&env, &collateral)
            .mint(&trader, &(100_000 * UNIT));
        let mut rows: std::vec::Vec<(std::string::String, u32, u32)> = std::vec::Vec::new();
        let record =
            |name: &str, env: &Env, rows: &mut std::vec::Vec<(std::string::String, u32, u32)>| {
                let r = env.cost_estimate().resources();
                rows.push((
                    std::string::String::from(name),
                    r.write_entries,
                    r.write_bytes,
                ));
            };

        let m = new_market(&env, &client, &creator, 5000);
        record("create_market", &env, &mut rows);
        let m2 = new_market(&env, &client, &creator, 5000);
        let _ = m2;

        client.buy(&trader, &m, &Outcome::Yes, &(10 * UNIT), &0_i128);
        record("buy (first position: +3 dir entries)", &env, &mut rows);
        client.buy(&trader, &m, &Outcome::Yes, &(5 * UNIT), &0_i128);
        record("buy (additional, no dir write)", &env, &mut rows);
        sell_position_entirely(&env, &client, &trader, m, Outcome::Yes);
        record("sell to empty (-dir removal)", &env, &mut rows);

        client.buy(&trader, &m, &Outcome::No, &(5 * UNIT), &0_i128);
        let close = client.get_market(&m).close_time;
        env.ledger().set_timestamp(close + 1);
        client.resolve(&m, &Outcome::No);
        record("resolve (open-dir swap-remove)", &env, &mut rows);
        client.redeem(&trader, &m);
        record("redeem (holder-dir removal)", &env, &mut rows);

        let mut out = std::string::String::from("\n#25 directory write footprint:\n");
        for (name, entries, bytes) in rows {
            out += &std::format!("  {name:<40} write_entries={entries:<4} write_bytes={bytes}\n");
        }
        std::println!("{out}");
    }
}

// ---------------------------------------------------------------------------
// Test-only custom account: a weighted ed25519 multisig. It exists to prove
// that `require_admin` really works when the admin is a contract account (the
// `__check_auth` path), not just an `Address::generate` account that
// `mock_all_auths` approves unconditionally.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod multisig_account {
    extern crate std;

    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use soroban_sdk::{
        auth::{Context, CustomAccountInterface},
        crypto::Hash,
        testutils::Address as _,
        xdr::{
            Hash as XdrHash, HashIdPreimage, HashIdPreimageSorobanAuthorization,
            InvokeContractArgs, Limits, ScAddress, ScVal, SorobanAddressCredentials,
            SorobanAuthorizationEntry, SorobanAuthorizedFunction, SorobanAuthorizedInvocation,
            SorobanCredentials, StringM, VecM, WriteXdr,
        },
        Bytes, IntoVal, TryFromVal, Vec,
    };

    #[contracterror]
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    #[repr(u32)]
    pub enum AccountError {
        BelowThreshold = 1,
    }

    #[contracttype]
    #[derive(Clone)]
    pub struct WeightedSig {
        pub key: BytesN<32>,
        pub signature: BytesN<64>,
    }

    #[contracttype]
    enum AccountKey {
        Signers,
        Threshold,
    }

    #[contract]
    pub struct MultisigAccount;

    #[contractimpl]
    impl MultisigAccount {
        pub fn __constructor(env: Env, signers: Vec<(BytesN<32>, u32)>, threshold: u32) {
            env.storage().instance().set(&AccountKey::Signers, &signers);
            env.storage()
                .instance()
                .set(&AccountKey::Threshold, &threshold);
        }
    }

    #[contractimpl]
    impl CustomAccountInterface for MultisigAccount {
        type Signature = Vec<WeightedSig>;
        type Error = AccountError;

        fn __check_auth(
            env: Env,
            signature_payload: Hash<32>,
            signatures: Vec<WeightedSig>,
            _auth_contexts: Vec<Context>,
        ) -> Result<(), AccountError> {
            let signers: Vec<(BytesN<32>, u32)> =
                env.storage().instance().get(&AccountKey::Signers).unwrap();
            let threshold: u32 = env
                .storage()
                .instance()
                .get(&AccountKey::Threshold)
                .unwrap();
            let message = Bytes::from_array(&env, &signature_payload.to_array());
            let mut weight = 0u32;
            // Each configured signer contributes at most once, so replaying
            // the same signature cannot reach the threshold on its own.
            for (key, key_weight) in signers.iter() {
                for sig in signatures.iter() {
                    if sig.key == key {
                        env.crypto().ed25519_verify(&key, &message, &sig.signature);
                        weight += key_weight;
                        break;
                    }
                }
            }
            if weight < threshold {
                return Err(AccountError::BelowThreshold);
            }
            Ok(())
        }
    }

    fn signing_key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn account_with(
        env: &Env,
        weights: &[(u8, u32)],
        threshold: u32,
    ) -> (Address, std::vec::Vec<SigningKey>) {
        let mut keys = std::vec::Vec::new();
        let mut signers = Vec::new(env);
        for (seed, weight) in weights {
            let sk = signing_key(*seed);
            signers.push_back((
                BytesN::from_array(env, &sk.verifying_key().to_bytes()),
                *weight,
            ));
            keys.push(sk);
        }
        let account = env.register(MultisigAccount, (signers, threshold));
        (account, keys)
    }

    /// Builds the address-credential auth entry a wallet would produce for
    /// `market_core.set_paused(true)`, signing the host's payload with the
    /// supplied keys.
    fn auth_entry(
        env: &Env,
        account: &Address,
        core: &Address,
        nonce: i64,
        keys: &[SigningKey],
    ) -> SorobanAuthorizationEntry {
        let expiration = 1_000u32;
        let invocation = SorobanAuthorizedInvocation {
            function: SorobanAuthorizedFunction::ContractFn(InvokeContractArgs {
                contract_address: ScAddress::from(core.clone()),
                function_name: StringM::try_from("set_paused").unwrap().into(),
                args: std::vec![ScVal::Bool(true)].try_into().unwrap(),
            }),
            sub_invocations: VecM::default(),
        };
        let preimage = HashIdPreimage::SorobanAuthorization(HashIdPreimageSorobanAuthorization {
            network_id: XdrHash(env.ledger().network_id().to_array()),
            invocation: invocation.clone(),
            nonce,
            signature_expiration_ledger: expiration,
        });
        let payload = env
            .crypto()
            .sha256(&Bytes::from_slice(
                env,
                &preimage.to_xdr(Limits::none()).unwrap(),
            ))
            .to_array();

        let mut signatures = Vec::new(env);
        for sk in keys {
            signatures.push_back(WeightedSig {
                key: BytesN::from_array(env, &sk.verifying_key().to_bytes()),
                signature: BytesN::from_array(env, &sk.sign(&payload).to_bytes()),
            });
        }
        let signature_val: soroban_sdk::Val = signatures.into_val(env);
        let signature = ScVal::try_from_val(env, &signature_val).unwrap();

        SorobanAuthorizationEntry {
            credentials: SorobanCredentials::Address(SorobanAddressCredentials {
                address: ScAddress::from(account.clone()),
                nonce,
                signature_expiration_ledger: expiration,
                signature,
            }),
            root_invocation: invocation,
        }
    }

    fn core_with_admin(
        env: &Env,
        admin: &Address,
    ) -> (MarketCoreClient<'static>, Address, Address) {
        let collateral = env.register_stellar_asset_contract_v2(Address::generate(env));
        let treasury = Address::generate(env);
        let resolver = Address::generate(env);
        let core = env.register(
            MarketCore,
            MarketCoreArgs::__constructor(
                admin,
                &collateral.address(),
                &treasury,
                &resolver,
                &100u32,
                &10_000u32,
            ),
        );
        let client = MarketCoreClient::new(env, &core);
        (client, core, collateral.address())
    }

    #[test]
    fn require_admin_accepts_weighted_multisig() {
        let env = Env::default();
        // Weight 1 + weight 2, threshold 2: the weight-2 key alone suffices.
        let (account, keys) = account_with(&env, &[(1, 1), (2, 2)], 2);
        let (client, core, _) = core_with_admin(&env, &account);

        // Only the weight-1 key: below threshold, rejected through the real
        // __check_auth path (no mock_all_auths, no mocked auth entries).
        env.set_auths(&[auth_entry(
            &env,
            &account,
            &core,
            1,
            &[keys.first().unwrap().clone()],
        )]);
        assert!(client.try_set_paused(&true).is_err());

        // The weight-2 key alone reaches threshold.
        env.set_auths(&[auth_entry(
            &env,
            &account,
            &core,
            2,
            &[keys.get(1).unwrap().clone()],
        )]);
        client.set_paused(&true);
        assert!(client.get_config().paused);
    }

    #[test]
    fn require_admin_accepts_both_multisig_keys() {
        let env = Env::default();
        let (account, keys) = account_with(&env, &[(3, 1), (4, 1)], 2);
        let (client, core, _) = core_with_admin(&env, &account);

        env.set_auths(&[auth_entry(
            &env,
            &account,
            &core,
            7,
            &[keys.first().unwrap().clone(), keys.get(1).unwrap().clone()],
        )]);
        client.set_paused(&true);
        assert!(client.get_config().paused);
    }

    #[test]
    fn require_admin_rejects_bad_multisig_signature() {
        let env = Env::default();
        let (account, keys) = account_with(&env, &[(5, 2)], 2);
        let (client, core, _) = core_with_admin(&env, &account);

        let mut entry = auth_entry(&env, &account, &core, 9, &[keys.first().unwrap().clone()]);
        // Corrupt the signature bytes: the ed25519 check inside __check_auth
        // must reject it.
        let bad_sig = WeightedSig {
            key: BytesN::from_array(&env, &keys.first().unwrap().verifying_key().to_bytes()),
            signature: BytesN::from_array(&env, &[0u8; 64]),
        };
        let bad = Vec::from_array(&env, [bad_sig]);
        if let SorobanCredentials::Address(creds) = &mut entry.credentials {
            let bad_val: soroban_sdk::Val = bad.into_val(&env);
            creds.signature = ScVal::try_from_val(&env, &bad_val).unwrap();
        }
        env.set_auths(&[entry]);
        assert!(client.try_set_paused(&true).is_err());
    }

    // -----------------------------------------------------------------------
    // Issue #137: Adversarial hostile SEP-41 token suite
    // -----------------------------------------------------------------------

    mod adversarial {
        use super::*;
        use adversarial_mocks::harness::{deploy_token, mint_hostile, snapshot, TokenKind};
        use adversarial_mocks::{
            BudgetBurnerTokenClient, FlipFlopTokenClient, LyingBalanceTokenClient,
            PanicTokenClient, ReentrantTokenClient, ShortTokenClient,
        };
        use soroban_sdk::testutils::{Address as _, Ledger as _, MockAuth, MockAuthInvoke};
        use soroban_sdk::{vec, IntoVal, Symbol, Val};

        struct AdvFixture {
            env: Env,
            client: MarketCoreClient<'static>,
            core_id: Address,
            token_id: Address,
            creator: Address,
            trader: Address,
            treasury: Address,
            resolver: Address,
        }

        fn setup_hostile(kind: TokenKind) -> AdvFixture {
            let env = Env::default();
            env.mock_all_auths();
            env.ledger().set_timestamp(1_000);
            let admin = Address::generate(&env);
            let creator = Address::generate(&env);
            let trader = Address::generate(&env);
            let treasury = Address::generate(&env);
            let resolver = Address::generate(&env);
            let token_id = deploy_token(&env, kind);
            mint_hostile(&env, kind, &token_id, &creator, 10_000 * 10_000_000);
            mint_hostile(&env, kind, &token_id, &trader, 10_000 * 10_000_000);
            let core_id = env.register(
                MarketCore,
                (
                    admin,
                    token_id.clone(),
                    treasury.clone(),
                    resolver.clone(),
                    100u32,
                    10_000u32,
                ),
            );
            let client = MarketCoreClient::new(&env, &core_id);
            AdvFixture {
                env,
                client,
                core_id,
                token_id,
                creator,
                trader,
                treasury,
                resolver,
            }
        }

        fn create_default(
            f: &AdvFixture,
        ) -> Result<Result<u64, soroban_sdk::Error>, Result<Error, soroban_sdk::InvokeError>> {
            f.client.try_create_market(
                &f.creator,
                &BytesN::from_array(&f.env, &[1u8; 32]),
                &BytesN::from_array(&f.env, &[2u8; 32]),
                &String::from_str(&f.env, "ipfs://adv"),
                &Category::Crypto,
                &5_000u64,
                &(100 * 10_000_000_i128),
                &5_000u32,
            )
        }

        #[test]
        fn adversarial_create_market_with_panic_token_leaves_no_market() {
            let f = setup_hostile(TokenKind::Panic);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.market_count(),
            );
            assert!(create_default(&f).is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.market_count(),
            );
            assert_eq!(before, after);
            assert_eq!(f.client.market_count(), 0);
        }

        #[test]
        fn adversarial_create_market_with_short_token_reverts_with_collateral_shortfall() {
            let f = setup_hostile(TokenKind::Short);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.market_count(),
            );
            let err = create_default(&f).unwrap_err();
            assert_eq!(err.unwrap(), Error::CollateralShortfall);
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.market_count(),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_buy_with_short_token_reverts_with_collateral_shortfall() {
            let f = setup_hostile(TokenKind::Short);
            let short = ShortTokenClient::new(&f.env, &f.token_id);
            short.set_fee_bps(&0);
            let id = create_default(&f).unwrap().unwrap();

            short.set_fee_bps(&100);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            let err = f
                .client
                .try_buy(&f.trader, &id, &Outcome::Yes, &(10 * 10_000_000_i128), &0)
                .unwrap_err();
            assert_eq!(err.unwrap(), Error::CollateralShortfall);
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_buy_with_panic_token_preserves_state() {
            let f = setup_hostile(TokenKind::Panic);
            let tok = PanicTokenClient::new(&f.env, &f.token_id);
            tok.set_panic(&false);
            let id = create_default(&f).unwrap().unwrap();
            tok.set_panic(&true);

            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert!(f
                .client
                .try_buy(&f.trader, &id, &Outcome::Yes, &(10 * 10_000_000_i128), &0)
                .is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_create_market_with_lying_balance_succeeds_exact() {
            let f = setup_hostile(TokenKind::LyingBalance);
            let id = create_default(&f).unwrap().unwrap();
            let real = LyingBalanceTokenClient::new(&f.env, &f.token_id).real_balance(&f.core_id);
            assert_eq!(real, 100 * 10_000_000_i128);
            assert_eq!(f.client.get_market(&id).sets_minted, 100 * 10_000_000_i128);
        }

        #[test]
        fn adversarial_sweep_fees_ignores_lying_balance() {
            let f = setup_hostile(TokenKind::LyingBalance);
            let id = create_default(&f).unwrap().unwrap();
            f.client
                .buy(&f.trader, &id, &Outcome::Yes, &(50 * 10_000_000_i128), &0);
            let expected_fees = f.client.get_market(&id).fees_accrued;
            assert!(expected_fees > 0);
            let swept = f.client.sweep_fees(&id);
            assert_eq!(swept, expected_fees);
            let real_treasury =
                LyingBalanceTokenClient::new(&f.env, &f.token_id).real_balance(&f.treasury);
            assert_eq!(real_treasury, expected_fees);
        }

        #[test]
        fn adversarial_sell_with_flipflop_token_preserves_position_on_revert() {
            let f = setup_hostile(TokenKind::FlipFlop);
            let id = create_default(&f).unwrap().unwrap();
            f.client
                .buy(&f.trader, &id, &Outcome::Yes, &(20 * 10_000_000_i128), &0);

            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert!(f
                .client
                .try_sell(
                    &f.trader,
                    &id,
                    &Outcome::Yes,
                    &(5 * 10_000_000_i128),
                    &(50 * 10_000_000_i128),
                )
                .is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_redeem_with_budget_burner_reverts_cleanly() {
            let f = setup_hostile(TokenKind::BudgetBurner);
            let burn = BudgetBurnerTokenClient::new(&f.env, &f.token_id);
            burn.set_burn(&false, &0);
            let id = create_default(&f).unwrap().unwrap();
            f.client
                .buy(&f.trader, &id, &Outcome::Yes, &(20 * 10_000_000_i128), &0);
            f.env.ledger().set_timestamp(6_000);
            f.client.resolve(&id, &Outcome::Yes);

            burn.set_burn(&true, &50_000);
            f.env.cost_estimate().budget().reset_default();
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                f.client.get_position(&id, &f.trader),
            );
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                f.client.try_redeem(&f.trader, &id)
            }));
            f.env.cost_estimate().budget().reset_unlimited();
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                f.client.get_position(&id, &f.trader),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_redeem_with_frozen_flipflop_preserves_position() {
            let f = setup_hostile(TokenKind::FlipFlop);
            let id = create_default(&f).unwrap().unwrap();
            f.client
                .buy(&f.trader, &id, &Outcome::Yes, &(20 * 10_000_000_i128), &0);
            f.env.ledger().set_timestamp(6_000);
            f.client.resolve(&id, &Outcome::Yes);

            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                f.client.get_position(&id, &f.trader),
            );
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                f.client.try_redeem(&f.trader, &id)
            }));
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                f.client.get_position(&id, &f.trader),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_claim_pool_remainder_with_flipflop_preserves_lp_state() {
            let f = setup_hostile(TokenKind::FlipFlop);
            let id = create_default(&f).unwrap().unwrap();
            f.env.ledger().set_timestamp(6_000);
            f.client.resolve(&id, &Outcome::Yes);

            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.get_market(&id),
            );
            assert!(f.client.try_claim_pool_remainder(&id).is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.creator, &f.core_id],
                f.client.get_market(&id),
            );
            assert_eq!(before, after);
            assert!(!f.client.get_market(&id).lp_claimed);
        }

        #[test]
        fn adversarial_sweep_fees_with_flipflop_preserves_fees() {
            let f = setup_hostile(TokenKind::FlipFlop);
            let id = create_default(&f).unwrap().unwrap();
            f.client
                .buy(&f.trader, &id, &Outcome::Yes, &(20 * 10_000_000_i128), &0);

            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.treasury, &f.core_id],
                f.client.get_market(&id),
            );
            assert!(f.client.try_sweep_fees(&id).is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.treasury, &f.core_id],
                f.client.get_market(&id),
            );
            assert_eq!(before, after);
        }

        #[test]
        fn adversarial_create_market_with_budget_burner_reverts_cleanly() {
            let f = setup_hostile(TokenKind::BudgetBurner);
            BudgetBurnerTokenClient::new(&f.env, &f.token_id).set_burn(&true, &50_000);
            f.env.cost_estimate().budget().reset_default();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                create_default(&f)
            }));
            f.env.cost_estimate().budget().reset_unlimited();
            assert_eq!(f.client.market_count(), 0);
        }

        #[test]
        fn adversarial_buy_with_budget_burner_reverts_cleanly() {
            let f = setup_hostile(TokenKind::BudgetBurner);
            let burn = BudgetBurnerTokenClient::new(&f.env, &f.token_id);
            burn.set_burn(&false, &0);
            let id = create_default(&f).unwrap().unwrap();
            burn.set_burn(&true, &50_000);
            f.env.cost_estimate().budget().reset_default();
            let before = f.client.get_market(&id);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                f.client
                    .try_buy(&f.trader, &id, &Outcome::Yes, &(10 * 10_000_000_i128), &0)
            }));
            f.env.cost_estimate().budget().reset_unlimited();
            assert_eq!(f.client.get_market(&id), before);
        }

        #[test]
        fn adversarial_create_market_with_flipflop_token_reverts_when_frozen() {
            let f = setup_hostile(TokenKind::FlipFlop);
            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            assert!(create_default(&f).is_err());
            assert_eq!(f.client.market_count(), 0);
        }

        #[test]
        fn adversarial_buy_with_flipflop_token_reverts_when_frozen() {
            let f = setup_hostile(TokenKind::FlipFlop);
            let id = create_default(&f).unwrap().unwrap();
            FlipFlopTokenClient::new(&f.env, &f.token_id).set_frozen(&true);
            let before = f.client.get_market(&id);
            assert!(f
                .client
                .try_buy(&f.trader, &id, &Outcome::Yes, &(10 * 10_000_000_i128), &0)
                .is_err());
            assert_eq!(f.client.get_market(&id), before);
        }

        #[test]
        fn adversarial_reentrant_token_cannot_reenter_buy() {
            let f = setup_hostile(TokenKind::Reentrant);
            let id = create_default(&f).unwrap().unwrap();

            let buy_amount = 10 * 10_000_000_i128;
            let cb_args: Vec<Val> = vec![
                &f.env,
                f.trader.clone().into_val(&f.env),
                id.into_val(&f.env),
                Outcome::Yes.into_val(&f.env),
                buy_amount.into_val(&f.env),
                0i128.into_val(&f.env),
            ];
            ReentrantTokenClient::new(&f.env, &f.token_id).arm_callback(
                &f.core_id,
                &Symbol::new(&f.env, "buy"),
                &cb_args,
            );

            // Targeted mock_auths (never mock_all_auths) for the outer buy + its
            // nested transfer only; the reentrant callback must fail.
            f.env.set_auths(&[]);
            let before = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            let res = f
                .client
                .mock_auths(&[MockAuth {
                    address: &f.trader,
                    invoke: &MockAuthInvoke {
                        contract: &f.core_id,
                        fn_name: "buy",
                        args: (f.trader.clone(), id, Outcome::Yes, buy_amount, 0i128)
                            .into_val(&f.env),
                        sub_invokes: &[MockAuthInvoke {
                            contract: &f.token_id,
                            fn_name: "transfer",
                            args: (f.trader.clone(), f.core_id.clone(), buy_amount)
                                .into_val(&f.env),
                            sub_invokes: &[],
                        }],
                    },
                }])
                .try_buy(&f.trader, &id, &Outcome::Yes, &buy_amount, &0);
            assert!(res.is_err());
            let after = snapshot(
                &f.env,
                &f.token_id,
                &[&f.trader, &f.core_id],
                (
                    f.client.get_market(&id),
                    f.client.get_position(&id, &f.trader),
                ),
            );
            assert_eq!(before, after);
            let _ = f.resolver;
        }
    }
}
