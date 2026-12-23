#!/usr/bin/env bash
# Move an existing testnet deployment's admin role to the governance timelock.
# Hash-based operation ids make reruns safe: the deterministic salt and id are
# persisted in the deployment JSON before execution is attempted.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

NETWORK=${NETWORK:-testnet}
IDENTITY_PREFIX=${IDENTITY_PREFIX:-oracledesk}
DEPLOYER_KEY=${DEPLOYER_KEY:-${IDENTITY_PREFIX}-deployer}
EXECUTOR_KEY=${EXECUTOR_KEY:-$DEPLOYER_KEY}
OUT=${OUT:-deployments/$NETWORK.json}

log() { printf '==> %s\n' "$*"; }
json_get() { jq -r "$1 // empty" "$OUT"; }
invoke() {
  stellar contract invoke --id "$1" --source-account "$DEPLOYER_KEY" --network "$NETWORK" -- "${@:2}"
}
invoke_executor() {
  stellar contract invoke --id "$1" --source-account "$EXECUTOR_KEY" --network "$NETWORK" -- "${@:2}"
}

if [ ! -f "$OUT" ]; then
  echo "error: $OUT not found; run deploy-testnet.sh first" >&2
  exit 1
fi
TIMELOCK=$(json_get .contracts.timelock)
if [ -z "$TIMELOCK" ]; then
  echo "error: no timelock in $OUT; deploy with USE_TIMELOCK=1 first" >&2
  exit 1
fi
log "timelock: $TIMELOCK"

persist_operation() {
  local name=$1 op_id=$2 tmp
  tmp=$(mktemp "${OUT}.XXXXXX")
  jq --arg name "$name" --arg id "$op_id" '
    .timelock_ops = (.timelock_ops // {}) |
    .timelock_ops[$name] = $id
  ' "$OUT" > "$tmp"
  mv "$tmp" "$OUT"
}

retire_expired_operation() {
  local name=$1 tmp
  tmp=$(mktemp "${OUT}.XXXXXX")
  jq --arg name "$name" '
    .timelock_ops = (.timelock_ops // {}) |
    del(.timelock_ops[$name]) |
    .timelock_attempts = (.timelock_attempts // {}) |
    .timelock_attempts[$name] = ((.timelock_attempts[$name] // 0) + 1)
  ' "$OUT" > "$tmp"
  mv "$tmp" "$OUT"
}

hand_over() {
  local name=$1 id=$2 current salt calls op_id state output
  if [ -z "$id" ]; then log "$name: no address recorded, skipping"; return 0; fi
  current=$(invoke "$id" admin)
  if [ "$current" = "$TIMELOCK" ]; then log "$name: already governed by the timelock"; return 0; fi

  # Do not restart the seven-day pending-admin window on every rerun.
  local pending
  pending=$(invoke "$id" pending_admin 2>/dev/null || true)
  if ! printf '%s' "$pending" | grep -q "$TIMELOCK"; then
    log "$name: proposing timelock as admin (current: $current)"
    invoke "$id" propose_admin --new_admin "$TIMELOCK"
  else
    log "$name: timelock admin proposal already pending"
  fi

  op_id=$(jq -r --arg name "$name" '.timelock_ops[$name] // empty' "$OUT")
  if [ -z "$op_id" ]; then
    local attempt
    attempt=$(jq -r --arg name "$name" '.timelock_attempts[$name] // 0' "$OUT")
    salt=$(printf '%s' "$NETWORK:$TIMELOCK:$name:$id:accept_admin:v1:$attempt" | sha256sum | awk '{print $1}')
    calls=$(jq -cn --arg target "$id" '[{target:$target,fn_name:"accept_admin",args:[]}]')

    # Compute first, then schedule with exactly the same content-addressed id.
    op_id=$(invoke "$TIMELOCK" hash_batch --calls "$calls" --predecessor null --salt "0x$salt" | tail -n 1 | tr -d '"')
    op_id=${op_id#0x}
    state=$(invoke "$TIMELOCK" operation_state --id "0x$op_id" 2>/dev/null || true)
    while printf '%s' "$state" | grep -q "Cancelled"; do
      log "$name: prior operation was cancelled; deriving a fresh salted id"
      retire_expired_operation "$name"
      attempt=$(jq -r --arg name "$name" '.timelock_attempts[$name] // 0' "$OUT")
      salt=$(printf '%s' "$NETWORK:$TIMELOCK:$name:$id:accept_admin:v1:$attempt" | sha256sum | awk '{print $1}')
      op_id=$(invoke "$TIMELOCK" hash_batch --calls "$calls" --predecessor null --salt "0x$salt" | tail -n 1 | tr -d '"')
      op_id=${op_id#0x}
      state=$(invoke "$TIMELOCK" operation_state --id "0x$op_id" 2>/dev/null || true)
    done
    if [ -z "$state" ] || [ "$state" = "null" ] || printf '%s' "$state" | grep -q "None"; then
      invoke "$TIMELOCK" schedule_batch --calls "$calls" --predecessor null --salt "0x$salt" >/dev/null
    fi
    persist_operation "$name" "$op_id"
  fi

  log "$name: content-addressed operation $op_id (executor: $EXECUTOR_KEY)"
  if output=$(invoke_executor "$TIMELOCK" execute_op --id "0x$op_id" 2>&1); then
    log "$name: admin handover executed"
  elif printf '%s' "$output" | grep -q "OperationExpired"; then
    log "$name: operation expired; recording permissionless expiry"
    invoke "$TIMELOCK" expire_op --id "0x$op_id"
    retire_expired_operation "$name"
  elif printf '%s' "$output" | grep -q "OperationNotReady"; then
    log "$name: timelock delay has not elapsed; rerun this script later"
  else
    log "$name: execution not completed: $output"
    log "  retry after checking the executor role and pending-admin expiry"
  fi
}

hand_over market-core "$(json_get .contracts.market_core)"
hand_over resolver "$(json_get .contracts.resolver)"
hand_over treasury "$(json_get .contracts.treasury)"
hand_over reasoning-registry "$(json_get .contracts.reasoning_registry)"
log "done. Re-run after each delay; operation ids are recorded in $OUT."
