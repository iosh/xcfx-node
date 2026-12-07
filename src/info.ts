type Hex = `0x${string}`;

/** Current local identifiers, available accounts, mining mode and fixed fork baseline. */
export interface NodeInfo {
  readonly instanceId: Hex;
  readonly networkId: bigint;
  readonly chainIds: { readonly core: number; readonly espace: number };
  readonly accounts: {
    readonly core: readonly string[];
    readonly espace: readonly Hex[];
  };
  readonly mining: MiningInfo;
  readonly fork: ForkInfo | null;
}

/** Monotonic block-production scheduling, independent of block timestamp controls. */
export type MiningInfo =
  | { readonly mode: "auto" }
  | { readonly mode: "manual" }
  | {
      readonly mode: "interval";
      readonly interval: {
        readonly seconds: bigint;
        /** Fractional remainder, from zero to 999,999,999 nanoseconds. */
        readonly nanoseconds: number;
      };
    };

/** Fixed source identity and baseline, before local chain identifier overrides. */
export interface ForkInfo {
  readonly networkId: bigint;
  readonly chainIds: { readonly core: number; readonly espace: number };
  readonly genesisHash: Hex;
  readonly epochNumber: bigint;
  readonly pivotHash: Hex;
  readonly coreBlockNumber: bigint;
}

/** The subset of the native RPC result used by the in-process information query. */
export interface RpcNodeInfo {
  readonly instanceId: Hex;
  readonly networkId: Hex;
  readonly chainIds: { readonly core: Hex; readonly espace: Hex };
  readonly accounts: NodeInfo["accounts"];
  readonly mining:
    | { readonly mode: "auto" }
    | { readonly mode: "manual" }
    | {
        readonly mode: "interval";
        readonly intervalSeconds: Hex;
        readonly intervalNanoseconds: Hex;
      };
  readonly fork: {
    readonly networkId: Hex;
    readonly chainIds: { readonly core: Hex; readonly espace: Hex };
    readonly genesisHash: Hex;
    readonly epochNumber: Hex;
    readonly pivotHash: Hex;
    readonly coreBlockNumber: Hex;
  } | null;
}

/** Projects one trusted native response without retaining its diagnostic fields. */
export function nodeInfoFromRpc(info: RpcNodeInfo): NodeInfo {
  const mining: MiningInfo =
    info.mining.mode === "interval"
      ? {
          mode: "interval",
          interval: {
            seconds: BigInt(info.mining.intervalSeconds),
            nanoseconds: Number(info.mining.intervalNanoseconds),
          },
        }
      : { mode: info.mining.mode };

  return {
    instanceId: info.instanceId,
    networkId: BigInt(info.networkId),
    chainIds: {
      core: Number(info.chainIds.core),
      espace: Number(info.chainIds.espace),
    },
    accounts: info.accounts,
    mining,
    fork:
      info.fork === null
        ? null
        : {
            networkId: BigInt(info.fork.networkId),
            chainIds: {
              core: Number(info.fork.chainIds.core),
              espace: Number(info.fork.chainIds.espace),
            },
            genesisHash: info.fork.genesisHash,
            epochNumber: BigInt(info.fork.epochNumber),
            pivotHash: info.fork.pivotHash,
            coreBlockNumber: BigInt(info.fork.coreBlockNumber),
          },
  };
}
