
/**
 * What a client names a request by, and a response names its request by: a
 * whole number or a string.
 */
export type RequestId = number | string;

/**
 * A call: a JSON-RPC 2.0 request. It gets exactly one response, which
 * carries its `id`. A method that takes no params is sent `{}`.
 */
export type RequestFrame<M extends MethodName = MethodName> = {
  [K in M]: { jsonrpc: "2.0"; id: RequestId; method: K; params: MethodMap[K]["params"] };
}[M];

/**
 * The answer to a call: its result, or why there is none. The `id` is the
 * request's, and is `null` only when the request was too broken to read one
 * from.
 */
export type ResponseFrame<M extends MethodName = MethodName> =
  | { jsonrpc: "2.0"; id: RequestId; result: MethodMap[M]["result"]; error?: never }
  | { jsonrpc: "2.0"; id: RequestId | null; error: RpcError; result?: never };

/**
 * An event: a notification, which gets no response. A client ignores one
 * whose topic it does not know.
 */
export type EventFrame = { jsonrpc: "2.0"; method: typeof EVENT_METHOD; params: Event };

/** A frame a server sends a client. */
export type ServerFrame = ResponseFrame | EventFrame;

const MAX_CONTRACT_VERSION = 0xffff_ffff;

function isValidContractVersion(value: number): boolean {
  return Number.isInteger(value) && value >= 1 && value <= MAX_CONTRACT_VERSION;
}

/** Whether two peers share an overlapping supported contract version range. */
export function contractsCompatible(
  aVersion: number,
  aMin: number,
  bVersion: number,
  bMin: number,
): boolean {
  return (
    isValidContractVersion(aVersion) &&
    isValidContractVersion(aMin) &&
    isValidContractVersion(bVersion) &&
    isValidContractVersion(bMin) &&
    aMin <= aVersion &&
    bMin <= bVersion &&
    aVersion >= bMin &&
    bVersion >= aMin
  );
}

/**
 * Whether this client can call `method` against a server described by `descriptor`.
 *
 * For single-player `playback.*` and `queue.*` calls (`playerRouted: true`),
 * this checks local playback capability (`"playback"`); callers targeting a
 * remote player via `params.player` gate on `canFeature(descriptor, "players")`.
 */
export function can(descriptor: Descriptor, method: MethodName, link = false): boolean {
  const row = METHODS[method];
  if (!row) return false;
  if (row.linkOnly && !link) return false;
  if (link) {
    if (descriptor.role === "hub") {
      if (row.linkAccess !== "satellite_to_hub" && row.linkAccess !== "bidirectional") return false;
    } else if (descriptor.role === "satellite") {
      if (row.linkAccess !== "hub_to_satellite" && row.linkAccess !== "bidirectional") return false;
    } else {
      return false;
    }
  }
  if (row.requiresHub && descriptor.role !== "hub") return false;
  const supports = (version: number, minVersion: number, permissions: readonly Permission[]) =>
    contractsCompatible(CONTRACT_VERSION, MIN_CONTRACT_VERSION, version, minVersion) &&
    version >= row.since &&
    row.needs.every((need) => permissions.includes(need));
  const requiredCapability =
    link && descriptor.role === "hub" && row.playerRouted ? CAPABILITIES.players : row.requiresCapability;
  const hasCapability = (capabilities: readonly string[]) =>
    requiredCapability === null || capabilities.includes(requiredCapability);
  if (!supports(descriptor.contractVersion, descriptor.minContractVersion, descriptor.permissions)) {
    return false;
  }
  if (descriptor.role !== "satellite") return hasCapability(descriptor.capabilities);
  if (row.onSatellite === "local") return hasCapability(descriptor.capabilities);
  if (row.onSatellite === "refused") return false;
  return (
    descriptor.hubContractVersion !== undefined &&
    descriptor.hubMinContractVersion !== undefined &&
    descriptor.hubPermissions !== undefined &&
    descriptor.hubCapabilities !== undefined &&
    supports(descriptor.hubContractVersion, descriptor.hubMinContractVersion, descriptor.hubPermissions) &&
    hasCapability(descriptor.hubCapabilities)
  );
}

/** Whether a server described by `descriptor` (and its hub, when hub-served) supports `capability`. */
export function canFeature(descriptor: Descriptor, capability: Capability): boolean {
  const info = CAPABILITY_INFO[capability];
  if (!info) return false;
  if (
    !contractsCompatible(
      CONTRACT_VERSION,
      MIN_CONTRACT_VERSION,
      descriptor.contractVersion,
      descriptor.minContractVersion,
    ) ||
    descriptor.contractVersion < info.since
  ) {
    return false;
  }
  if (descriptor.role !== "satellite" || !info.forwarded) {
    return descriptor.capabilities.includes(capability);
  }
  return (
    descriptor.hubContractVersion !== undefined &&
    descriptor.hubMinContractVersion !== undefined &&
    descriptor.hubCapabilities !== undefined &&
    contractsCompatible(
      CONTRACT_VERSION,
      MIN_CONTRACT_VERSION,
      descriptor.hubContractVersion,
      descriptor.hubMinContractVersion,
    ) &&
    descriptor.hubContractVersion >= info.since &&
    descriptor.hubCapabilities.includes(capability)
  );
}

/** Applies a `servers` event for this server, returning an updated descriptor. */
export function applyServersEvent(descriptor: Descriptor, event: ServersEvent): Descriptor {
  if (event.server.serverId !== descriptor.serverId || event.server.revision < descriptor.revision) {
    return descriptor;
  }
  const next: Descriptor = {
    ...descriptor,
    revision: event.server.revision,
    name: event.server.name,
    role: event.server.role,
    capabilities: [...event.capabilities],
  };
  if (event.hubPermissions !== undefined) next.hubPermissions = event.hubPermissions;
  else delete next.hubPermissions;
  if (event.hubContractVersion !== undefined) next.hubContractVersion = event.hubContractVersion;
  else delete next.hubContractVersion;
  if (event.hubMinContractVersion !== undefined) {
    next.hubMinContractVersion = event.hubMinContractVersion;
  } else {
    delete next.hubMinContractVersion;
  }
  if (event.hubCapabilities !== undefined) next.hubCapabilities = event.hubCapabilities;
  else delete next.hubCapabilities;
  return next;
}
