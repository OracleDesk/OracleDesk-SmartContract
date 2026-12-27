# ADR 0008: Governance timelock owns the admin role

## Status

Accepted.

## Context

ADR 0007 gives each contract a rotatable admin, but a single admin key is
still an instant, unilateral actor: it can set fees, move the resolver and
treasury wiring, pause markets, register agents and sweep the protocol's
share. Worse, the same key that decides *what* happens also decides *who*
holds the keys — nothing slows down a bad or compromised admin, and users get
no warning before a configuration change lands.

Putting a delay between proposal and execution is the standard mitigation: a
change becomes visible on-chain before it can take effect, so users can exit
and the canceller can stop a malicious operation.

## Decision

Add a `timelock` contract (`contracts/timelock`) and point the core contracts'
admin at it.

### Roles

The timelock separates powers, so no single key can both act and stop an
action:

- **admin** — the ultimate authority; may `set_roles`, `set_delay` and
  `set_default_delay` (decrease). Delays for existing operations cannot be
  shortened, and the global delay **cannot be increased** by the admin alone —
  that must be a scheduled self-call, so an operator cannot silently extend
  in-flight operations.
- **proposer** — calls `schedule`.
- **canceller** — calls `cancel`. Meant to be a watchdog, not the proposer.
- **executor** (optional) — calls `execute`; when unset, anyone may execute.
- **emergency** (optional) — may call `emergency` to bypass the delay for a
  small allow-list.

Roles are addresses, so each can independently be a multisig account
(ADR 0007).

### Scheduling and execution

Operations are content-addressed. A single call id is
`sha256(OP_DOMAIN || network_id || timelock_address || Call_XDR ||
predecessor_XDR || salt)`; batch ids use the separate `BATCH_DOMAIN` and the
ordered calls XDR. `hash_operation` and `hash_batch` expose deployment-bound
ids, while the `*_portable` views omit network and contract identity for
cross-network review only. A portable id must never be submitted for execution.

`schedule_op(call, predecessor, salt)` and
`schedule_batch(calls, predecessor, salt)` require proposer auth. A batch is
bounded to `MAX_BATCH_CALLS` (8), each encoded call is capped at 4 KiB, and
its delay is the **maximum** effective delay of its calls. The persistent
`OpById(id)` record stores the ordered calls, predecessor, eta and expiry.
Each call emits an `OperationScheduled` event containing its id, index,
target, function, args, predecessor and eta. Reusing an id is rejected.

`execute_op(id)` returns `Vec<Val>`, so target calls may return unit, integers
or structs. It requires a pending operation, an elapsed eta, an unexpired
window, and a predecessor in the `Done` state. The operation is marked
`Done(now)` before invoking calls. Each result is emitted in
`CallExecuted`. A failed call reverts the entire invocation, including the
Done mark and every earlier call in a batch, so batches are atomic.

`cancel_op(id)` marks the operation `Cancelled(now)` rather than deleting
its identity. Done and Cancelled tombstones prevent a cancelled or completed
id from being scheduled again and allow predecessor checks after execution.
`expire_op(id)` is permissionless and succeeds only after the execution grace
period; it marks the operation Cancelled and emits `OperationExpired`. An
expired operation cannot execute. Tombstones are retained with a bounded TTL.

Self-calls are dispatched in-process for the supported timelock administration
entrypoints; malformed argument lists return `InvalidArgs` rather than
trapping. New self-governed methods must be added explicitly to that dispatch.

Bounds: `MIN_DELAY = 1 day`, `MAX_DELAY = 30 days`,
`EXECUTION_GRACE = 7 days`. Batch limits and encoded argument bounds are
contract constants; the budget-test suite must be run against the merge build
before changing them.

### Wiring it in

`scripts/deploy-testnet.sh --timelock` (or `USE_TIMELOCK=1`) deploys the
timelock first and passes its address as `--admin` to the governed contracts.
`scripts/wire-timelock.sh` uses deterministic per-contract salts, schedules
content-addressed batches, stores operation ids under `.timelock_ops`, and
reconciles pending operations on reruns. It hands over market-core, resolver,
treasury and reasoning-registry through their two-step admin proposals.

Operators should use `scripts/governance/timelock-cli.ts` (see
`docs/governance-cli.md`) to encode calls from contract specs, simulate them
as the timelock and review the content-addressed proposal before scheduling.
## Consequences

- No single key can reconfigure a live market instantly; every change is
  announced `MIN_DELAY` or more before it lands.
- A watchdog (canceller) can veto a scheduled operation; the risk-reducing
  calls remain fast through `emergency`.
- The admin role is now the timelock, so the deployer EOA cannot act after
  handover. Operators must go through schedule/execute for every admin call,
  which is slower but auditable.
- The timelock itself has a two-step, expiring admin transfer like the other
  contracts, so controlling it can also be moved to a multisig.

## Formal model

The timelock is model-checked in
[`docs/formal/governance.tla`](../formal/README.md#governance-model): `eta`,
expiry, cancel-wins and the emergency allow-list hold. The model also documents
the residual trust in the timelock **admin** (finding G4): `set_roles`,
`set_delay` and lowering `set_default_delay` are instant, so one compromised
admin key can make itself proposer and canceller, move the watchdog out of the
way, and execute a configuration change after only the minimum delay
(`governance_single_key.cfg`, `model_trace_timelock_admin_set_roles_instant`).
With the timelock as its own admin and `execute` handling the `set_roles` /
`accept_admin` self-calls, no single key has instant power
(`governance_selfadmin.cfg`); today `execute` supports only `set_default_delay`,
so that handover cannot happen yet
(`model_trace_timelock_cannot_accept_its_own_admin`).

## Addendum: the resolver guardian (#344)

The resolver's guardian powers (`cancel_proposal`, `guardian_void_market`,
`settle_dispute` for `Escalation::Guardian`) used to belong to whoever held
`DataKey::Admin`. Under this ADR that admin is the timelock, which is too
slow for a dispute window that can be an hour long, and an admin handover
moved guardian power over every open market at once.

- **Separate role.** `DataKey::Guardian` holds a `GuardianRef`: an address or
  a committee of the resolver's registry (acting with its threshold through
  the `_v2` entrypoints, which take `signers`). It changes only through
  `propose_guardian` (admin, i.e. scheduled through the timelock) and
  `accept_guardian`/`accept_guardian_v2` by the guardian-elect within 7 days;
  `cancel_guardian_transfer` withdraws a proposal. Once a guardian is set the
  admin can no longer act as guardian.
- **Migration default.** The constructor is unchanged. Until a guardian is
  accepted the admin keeps acting as guardian, exactly as before.
  `deploy-testnet.sh` proposes `RESOLVER_GUARDIAN` when set and warns loudly
  when it is not.
- **Per-market snapshot.** Every reveal path (`store_rule`,
  `store_scaled_rule`, `store_twap_rule`) pins the current guardian in
  `MarketGuardian(market_id)`. A later guardian change affects only markets
  revealed afterwards. Markets revealed before any guardian was set fall back
  to the global guardian (then the admin).
- **Delay and veto for large markets.** With `set_veto_config(Some(cfg))`
  (admin, through the timelock), a guardian act on a market whose
  `sets_minted >= cfg.threshold_sets` is not performed: after the usual
  reason checks it is stored as a `PendingGuardianAct` with
  `eta = now + cfg.delay_secs`. Members of `cfg.committee_id` can
  `veto_guardian_act`; at the committee threshold the act is deleted. After
  `eta` anyone may `execute_guardian_act`, which re-checks the reason (a
  recovered feed or a reappeared proposal drops the act instead) and then
  performs it. Acts scheduled inside a dispute window may execute after it.
  While an act is pending, `finalize_signers` returns `DisputeWindowOpen`, so
  `delay_secs` is bounded by `MAX_GUARDIAN_DELAY` (3 days). Dispute bonds
  are refunded only on execution.
- **Tightening vs loosening.** All `set_veto_config` calls go through the
  timelock. Operators should treat tightening (a lower threshold, a longer
  delay) as routine and loosening (a higher threshold, a shorter delay, or
  `None`) as a change that needs the full review window, since it widens what
  one guardian signature can do at once.
- **Timelock emergency path.** `emergency` may call `cancel_proposal`, but
  the resolver now authenticates the guardian, so that path works only if the
  timelock itself is the guardian. Scoping the emergency allow-list by target
  remains #255.
- **Audit.** `GuardianTransferProposed`, `GuardianChanged`,
  `GuardianTransferCancelled`, `VetoConfigChanged`, `GuardianActScheduled`,
  `GuardianActVetoed` and `GuardianActExecuted` are emitted; `GuardianAction`
  is still emitted when an act is actually performed.
- **Model.** `docs/formal/resolver.tla` adds `pendingAct`/`actAge`,
  `ScheduleAct`, `VetoAct`, `ExecuteAct` and the action properties
  `NoLargeVoidWithoutDelay` and `NoLargeCancelWithoutDelay`, checked by
  `resolver_veto.cfg`.


## Expired operation cleanup

Expired operations are retired through the permissionless `expire_op(id)` entrypoint. `execute(id)` only reports `OperationExpired`; because returning an error rolls back storage writes, it does not attempt cleanup. `expire_op` removes the pending record and emits `OperationExpiredEvent` in a successful invocation, so the cleanup persists.


## Addendum: content-addressed operations and atomic batches (#348)

The hash-based API is the preferred interface for new governance operations:

- `hash_operation(call, predecessor, salt)` uses SHA-256 over
  `oracledesk.timelock.op.v1 || network_id[32] || XDR(timelock Address) ||
  XDR(Call) || XDR(Option<BytesN<32>>) || XDR(salt)`. The
  `hash_operation_portable` view omits network and timelock identity for
  cross-deployment review only; its result is not accepted by scheduling.
- `hash_batch(calls, predecessor, salt)` uses the separate
  `oracledesk.timelock.batch.v1` domain and the XDR of the ordered
  `Vec<Call>`. Call order is part of the id.
- `schedule_op` and `schedule_batch` store records under the hash. Each call
  is emitted in `OperationByIdScheduled`, including its arguments, index,
  predecessor and ETA. The batch ETA uses the **maximum** effective delay
  across all calls. Current hard bounds are eight calls and 4 KiB encoded XDR
  per call; the eight-call ceiling remains provisional until the dedicated
  budget scenario is measured against the built timelock WASM.
- `execute_op` requires the predecessor, if any, to be in `Done` state.
  It writes `Done` before invoking the calls and returns a `Vec<Val>`, so
  unit and non-unit return values are supported. Soroban transaction rollback
  makes a failed call revert the tombstone and every earlier call in the
  batch. Each return is emitted in `CallExecuted`.
- `cancel_op` and `expire_op` leave `Cancelled` tombstones for 365 days;
  a previously used hash cannot be scheduled again while its tombstone
  exists. Expiry is a successful permissionless state transition, not a
  cleanup followed by an error.

The SDK helper in `agents/core/timelock-ops.ts` builds the same ScVal
struct/map representation and computes deployment-bound and portable ids.
Its argument values must use the exact Soroban ScVal types the target expects
(for example, `i128` is not interchangeable with `u64`). The legacy
sequential `schedule/execute/cancel` surface remains available during
migration; deployments must not mix legacy numeric ids with hash ids.
Bindings, the governance wiring script, and the budget baseline must be
regenerated/updated before this addendum is considered fully rolled out.
