import { createHash } from "node:crypto";
import { Address, xdr } from "@stellar/stellar-sdk";

export interface TimelockCallInput {
  target: string;
  fnName: string;
  args: readonly xdr.ScVal[];
}
export type Hex32 = string;

const OP_DOMAIN = Buffer.from("oracledesk.timelock.op.v1", "utf8");
const BATCH_DOMAIN = Buffer.from("oracledesk.timelock.batch.v1", "utf8");
export const MAX_BATCH_CALLS = 8;
export const MAX_CALL_XDR_BYTES = 4_096;

function bytes32(value: Hex32, label: string): Buffer {
  const normalized = value.replace(/^0x/, "");
  if (!/^[0-9a-f]{64}$/i.test(normalized)) throw new TypeError(`${label} must be 32-byte hex`);
  return Buffer.from(normalized, "hex");
}
function sha256(value: Uint8Array): Buffer {
  return createHash("sha256").update(value).digest();
}
function optionBytes32(value: Hex32 | null): xdr.ScVal {
  return value === null ? xdr.ScVal.scvVoid() : xdr.ScVal.scvBytes(bytes32(value, "predecessor"));
}

/** Encode the Soroban contracttype Call struct as its canonical ScVal map. */
export function encodeCall(input: TimelockCallInput): xdr.ScVal {
  if (!/^[a-zA-Z0-9_]{1,32}$/.test(input.fnName)) throw new TypeError("function name must be a Soroban Symbol");
  const fields = [
    ["args", xdr.ScVal.scvVec([...input.args])],
    ["fn_name", xdr.ScVal.scvSymbol(input.fnName)],
    ["target", Address.fromString(input.target).toScVal()],
  ] as const;
  const encoded = xdr.ScVal.scvMap(fields.map(([key, value]) =>
    xdr.ScMapEntry.scMapEntry(xdr.ScVal.scvSymbol(key), value),
  ));
  if (encoded.toXDR().length > MAX_CALL_XDR_BYTES) throw new RangeError("call XDR exceeds 4 KiB");
  return encoded;
}

function operationPreimage(
  call: xdr.ScVal,
  predecessor: Hex32 | null,
  salt: Hex32,
  deployment?: { networkPassphrase: string; timelock: string },
): Buffer {
  const parts = [OP_DOMAIN];
  if (deployment) {
    parts.push(sha256(Buffer.from(deployment.networkPassphrase, "utf8")));
    parts.push(Address.fromString(deployment.timelock).toScVal().toXDR());
  }
  parts.push(call.toXDR(), optionBytes32(predecessor).toXDR(), xdr.ScVal.scvBytes(bytes32(salt, "salt")).toXDR());
  return Buffer.concat(parts);
}

/** Matches the on-chain hash_operation domain and deployment binding. */
export function hashOperation(
  networkPassphrase: string,
  timelock: string,
  call: TimelockCallInput | xdr.ScVal,
  predecessor: Hex32 | null,
  salt: Hex32,
): Hex32 {
  const encoded = "toXDR" in call ? call : encodeCall(call);
  return sha256(operationPreimage(encoded, predecessor, salt, { networkPassphrase, timelock })).toString("hex");
}

/** Portable id for off-chain review only; it is not accepted by schedule_op. */
export function hashOperationPortable(
  call: TimelockCallInput | xdr.ScVal,
  predecessor: Hex32 | null,
  salt: Hex32,
): Hex32 {
  const encoded = "toXDR" in call ? call : encodeCall(call);
  return sha256(operationPreimage(encoded, predecessor, salt)).toString("hex");
}

/** Matches on-chain hash_batch: Vec<Call> XDR, predecessor XDR and salt XDR. */
export function hashBatch(
  networkPassphrase: string,
  timelock: string,
  calls: readonly (TimelockCallInput | xdr.ScVal)[],
  predecessor: Hex32 | null,
  salt: Hex32,
): Hex32 {
  if (calls.length < 1 || calls.length > MAX_BATCH_CALLS) throw new RangeError(`batch must contain 1 to ${MAX_BATCH_CALLS} calls`);
  const encoded = calls.map((call) => "toXDR" in call ? call : encodeCall(call));
  if (encoded.some((call) => call.toXDR().length > MAX_CALL_XDR_BYTES)) throw new RangeError("call XDR exceeds 4 KiB");
  const vector = xdr.ScVal.scvVec(encoded);
  const preimage = Buffer.concat([
    BATCH_DOMAIN,
    sha256(Buffer.from(networkPassphrase, "utf8")),
    Address.fromString(timelock).toScVal().toXDR(),
    vector.toXDR(),
    optionBytes32(predecessor).toXDR(),
    xdr.ScVal.scvBytes(bytes32(salt, "salt")).toXDR(),
  ]);
  return sha256(preimage).toString("hex");
}
