/**
 * Contexts, bounded session leases, and resumable authentication.
 *
 * Activation and resume credentials remain inside opaque native handles.
 */

import { call, native } from "./native.js";
import { Session, type ConnectOptions } from "./index.js";
import { DEFAULT_ACTIVATION_TIMEOUT_US, MAX_ACTIVATION_TIMEOUT_US } from "./constants.js";

export { DEFAULT_ACTIVATION_TIMEOUT_US, MAX_ACTIVATION_TIMEOUT_US };

/** A lease that is cleaned up as soon as the holder disconnects uncleanly. */
export { CLEANUP_IMMEDIATE } from "./constants.js";
/** A lease that may be resumed within its disconnect grace instead. */
export { CLEANUP_SUSPEND_ON_UNCLEAN_LOSS } from "./constants.js";

/** Inputs also accept exactly represented, nonnegative JavaScript integers. */
export type LeaseInteger = number | bigint;

function integer(value: LeaseInteger): bigint {
  if (typeof value !== "bigint" && (typeof value !== "number" || !Number.isSafeInteger(value))) {
    throw new RangeError("lease value must be a safe integer or bigint");
  }
  return BigInt(value);
}

interface NativeLeaseConnection {
  readonly contextId: bigint;
  readonly leaseId: bigint;
  readonly sessionId: bigint | null;
  readonly resumeGeneration: bigint | null;
  prepare(options: ConnectOptions, timeoutMs: number): Promise<void>;
  connect(): Promise<unknown>;
}

/** Retains the same authenticated attempt when a transport failure requires a retry. */
export class LeaseConnection {
  readonly #raw: NativeLeaseConnection;
  /** @internal */
  constructor(raw: NativeLeaseConnection) { this.#raw = raw; }
  get contextId(): bigint { return this.#raw.contextId; }
  get leaseId(): bigint { return this.#raw.leaseId; }
  get sessionId(): bigint | undefined { return this.#raw.sessionId ?? undefined; }
  get resumeGeneration(): bigint | undefined { return this.#raw.resumeGeneration ?? undefined; }
  async prepare(options: Omit<ConnectOptions, "rootSecret"> = {}, timeoutMs = 30_000): Promise<void> {
    if (!Number.isInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 300_000) throw new RangeError("timeoutMs must be 1 through 300000");
    await call(this.#raw.prepare(options, timeoutMs));
  }
  async connect(): Promise<Session> { return Session.wrap(await call(this.#raw.connect())); }
}

/** A created child context and the authority it was actually granted. */
export interface ContextReady {
  readonly contextId: bigint;
  readonly operationClasses: bigint;
  readonly contract: readonly bigint[];
  readonly lifetimeUs: bigint;
  readonly revision: bigint;
}

/** A minted session lease. */
export interface SessionLeaseReady {
  readonly contextId: bigint;
  readonly leaseId: bigint;
  readonly state: number;
  readonly activationTimeoutUs: bigint;
  readonly disconnectGraceUs: bigint;
  readonly cleanupPolicy: number;
  readonly permittedProfiles: readonly string[];
  readonly contract: readonly bigint[];
  readonly revision: bigint;
  readonly activation: LeaseConnection;
}

/** Create a child context scoped to the operation classes and contract given. */
export async function createContext(
  session: Session,
  options: {
    readonly contextId: LeaseInteger;
    readonly parentContextId: LeaseInteger;
    readonly operationClasses: LeaseInteger;
    readonly label?: string;
    readonly lifetimeUs?: LeaseInteger;
    readonly contract?: readonly LeaseInteger[];
  },
): Promise<ContextReady> {
  return (await call(
    session.raw.createContext(
      integer(options.contextId),
      integer(options.parentContextId),
      integer(options.operationClasses),
      options.label ?? undefined,
      options.lifetimeUs === undefined ? undefined : integer(options.lifetimeUs),
      options.contract === undefined ? null : options.contract.map(integer),
    ),
  )) as ContextReady;
}

/** Mint a bounded session lease for a worker. */
export async function createSessionLease(
  session: Session,
  options: {
    readonly contextId: LeaseInteger;
    readonly leaseId: LeaseInteger;
    readonly permittedProfiles: readonly string[];
    readonly activationTimeoutUs?: LeaseInteger;
    readonly disconnectGraceUs?: LeaseInteger;
    readonly cleanupPolicy?: number;
    readonly contract?: readonly LeaseInteger[];
  },
): Promise<SessionLeaseReady> {
  const ready = (await call(
    session.raw.createSessionLease(
      integer(options.contextId),
      integer(options.leaseId),
      [...new Set(options.permittedProfiles)].sort(),
      options.activationTimeoutUs === undefined ? undefined : integer(options.activationTimeoutUs),
      options.disconnectGraceUs === undefined ? undefined : integer(options.disconnectGraceUs),
      options.cleanupPolicy ?? undefined,
      options.contract === undefined ? null : options.contract.map(integer),
    ),
  )) as Omit<SessionLeaseReady, "activation"> & { activation: NativeLeaseConnection };
  return { ...ready, activation: new LeaseConnection(ready.activation) };
}

/** Revoke a lease, releasing everything scoped to it. */
export async function revokeSessionLease(
  session: Session,
  contextId: LeaseInteger,
  leaseId: LeaseInteger,
): Promise<void> {
  await call(session.raw.revokeSessionLease(integer(contextId), integer(leaseId)));
}

/**
 * Choose which observation classes the presenter should report.
 *
 * Asking for fewer is a privacy choice as much as a bandwidth one, so the mask is explicit
 * rather than a default.
 */
export async function setObservation(session: Session, mask: LeaseInteger): Promise<void> {
  await call(session.raw.setObservation(integer(mask)));
}

/** Prepare resume authentication before aborting or losing the old leased session. */
export async function prepareResume(session: Session): Promise<LeaseConnection> {
  return new LeaseConnection(await call(session.raw.prepareResume()));
}

/** The constant table, re-exported so callers can read a value by its SDK name. */
export const table = (): ReturnType<ReturnType<typeof native>["constantTable"]> =>
  native().constantTable();
