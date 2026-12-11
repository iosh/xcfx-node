import type {
  NativeAccountOptions,
  NativeForkOptions,
  NativeHttpRpcOptions,
  NativeNodeOptions,
} from "../../binding.js";
import type { ListenOptions } from "../listener.js";
import type { CliArguments } from "./arguments.js";
import { type CliConfig, configObject, readConfigFile } from "./config-file.js";
import { CliUsageError } from "./errors.js";

export type { CliConfig } from "./config-file.js";

export async function loadConfig(args: CliArguments): Promise<CliConfig> {
  const file = await readConfigFile(args.config);
  return {
    node: mergeNodeOptions(file.node, args),
    listen: mergeListenOptions(file.listen, args),
  };
}

function mergeListenOptions(
  file: ListenOptions,
  args: CliArguments,
): ListenOptions {
  const listen = { ...file };
  if (args.host !== undefined) listen.host = args.host;
  if (args.corePort !== undefined) listen.core = args.corePort;
  if (args.espacePort !== undefined) listen.espace = args.espacePort;
  if (args.noCore === true) listen.core = false;
  if (args.noEspace === true) listen.espace = false;

  if (args.cors !== undefined) listen.cors = args.cors;
  if (args.noCors === true) listen.cors = false;
  if (args.noRequestSizeLimit !== undefined)
    listen.noRequestSizeLimit = args.noRequestSizeLimit;

  return listen;
}

function mergeNodeOptions(
  file: NativeNodeOptions,
  args: CliArguments,
): NativeNodeOptions {
  const node = { ...file };
  if (args.chainId !== undefined) node.chainId = args.chainId;
  if (args.espaceChainId !== undefined) node.espaceChainId = args.espaceChainId;
  if (args.networkId !== undefined) node.networkId = args.networkId;
  if (args.confirmedDepth !== undefined)
    node.confirmedDepth = args.confirmedDepth;
  if (args.finalizedDepth !== undefined)
    node.finalizedDepth = args.finalizedDepth;
  if (args.stateHistoryLimit !== undefined)
    node.stateHistoryLimit = args.stateHistoryLimit;
  if (args.state !== undefined) node.state = args.state;
  if (args.loadState !== undefined) node.loadState = args.loadState;
  if (args.dumpState !== undefined) node.dumpState = args.dumpState;
  if (args.stateInterval !== undefined)
    node.stateIntervalMs = secondsToMs(
      args.stateInterval,
      "--state-interval",
      true,
    );
  if (args.preserveHistoricalStates !== undefined)
    node.preserveHistoricalStates = args.preserveHistoricalStates;
  if (
    node.state !== undefined &&
    (node.loadState !== undefined || node.dumpState !== undefined)
  )
    throw new CliUsageError(
      "--state conflicts with --load-state and --dump-state.",
    );
  if (
    node.stateIntervalMs !== undefined &&
    node.state === undefined &&
    node.dumpState === undefined
  )
    throw new CliUsageError(
      "--state-interval requires --state or --dump-state.",
    );
  if (
    node.preserveHistoricalStates === true &&
    node.state === undefined &&
    node.dumpState === undefined
  )
    throw new CliUsageError(
      "--preserve-historical-states requires --state or --dump-state.",
    );

  node.accounts = mergeAccounts(file.accounts, args);
  node.mining = mergeMining(file.mining, args);
  node.fork = mergeFork(file.fork, args);
  node.logging = args.silent === true ? false : (file.logging ?? true);
  node.logColor = args.color ?? file.logColor;
  return node;
}

function secondsToMs(
  seconds: number,
  flag: string,
  allowZero: boolean,
): number {
  const validRange = allowZero ? seconds >= 0 : seconds > 0;
  if (!Number.isFinite(seconds) || !validRange) {
    throw new CliUsageError(
      allowZero
        ? `${flag} expects a nonnegative number of seconds.`
        : `${flag} expects a positive number of seconds.`,
    );
  }
  const scaled = seconds * 1000;
  const ms = Math.round(scaled);
  if (
    !Number.isSafeInteger(ms) ||
    (!allowZero && ms === 0) ||
    Math.abs(scaled - ms) >= 1e-6
  ) {
    throw new CliUsageError(
      `${flag} must be representable in whole milliseconds.`,
    );
  }
  return ms;
}

function mergeMining(
  file: NativeNodeOptions["mining"],
  args: CliArguments,
): NativeNodeOptions["mining"] {
  if (args.blockTime !== undefined) {
    return {
      mode: "interval",
      intervalMs: secondsToMs(args.blockTime, "--block-time", false),
    };
  }
  if (args.noMining === true) return { mode: "manual" };
  if (args.mining !== undefined) return { mode: args.mining };
  return file;
}

function mergeAccounts(
  file: NativeAccountOptions | undefined,
  args: CliArguments,
): NativeAccountOptions | undefined {
  if (
    args.mnemonic === undefined &&
    args.accounts === undefined &&
    args.balance === undefined &&
    args.derivationPath === undefined
  ) {
    return file;
  }

  const accounts: NativeAccountOptions = {
    ...configObject(file, "node.accounts"),
  };
  if (args.mnemonic !== undefined) {
    delete accounts.privateKeys;
    accounts.mnemonic = args.mnemonic;
  }
  if (args.accounts !== undefined) accounts.count = args.accounts;
  if (args.balance !== undefined) accounts.balance = cfxToDrip(args.balance);
  if (args.derivationPath !== undefined)
    accounts.derivationPath = args.derivationPath;
  return accounts;
}

function cfxToDrip(value: string): string {
  const match = /^(\d+)(?:\.(\d{0,18}))?$/.exec(value);
  if (match === null) {
    throw new CliUsageError(
      "--balance expects a nonnegative decimal CFX amount with up to 18 decimals.",
    );
  }
  return (
    BigInt(match[1]) * 10n ** 18n +
    BigInt((match[2] ?? "").padEnd(18, "0"))
  ).toString();
}

function mergeFork(
  file: NativeForkOptions | undefined,
  args: CliArguments,
): NativeForkOptions | undefined {
  if (
    args.forkCore === undefined &&
    args.forkEspace === undefined &&
    args.forkEpoch === undefined &&
    args.forkTimeout === undefined &&
    args.forkRetries === undefined &&
    args.forkRetryBackoff === undefined
  ) {
    return file;
  }

  const fork: Partial<NativeForkOptions> = {
    ...configObject(file, "node.fork"),
  };
  if (args.forkCore !== undefined) fork.coreUrl = args.forkCore;
  if (args.forkEspace !== undefined) fork.espaceUrl = args.forkEspace;
  if (fork.coreUrl === undefined || fork.espaceUrl === undefined) {
    throw new CliUsageError(
      "Fork mode requires both Core and eSpace HTTP endpoints.",
    );
  }
  if (args.forkEpoch !== undefined) fork.epoch = args.forkEpoch;
  fork.http = mergeForkHttp(fork.http, args);
  return { ...fork, coreUrl: fork.coreUrl, espaceUrl: fork.espaceUrl };
}

function mergeForkHttp(
  file: NativeHttpRpcOptions | undefined,
  args: CliArguments,
): NativeHttpRpcOptions | undefined {
  if (
    args.forkTimeout === undefined &&
    args.forkRetries === undefined &&
    args.forkRetryBackoff === undefined
  ) {
    return file;
  }

  const http: NativeHttpRpcOptions = {
    ...configObject(file, "node.fork.http"),
  };
  if (args.forkTimeout !== undefined) {
    http.requestTimeoutMs = secondsToMs(
      args.forkTimeout,
      "--fork-timeout",
      true,
    );
  }
  if (args.forkRetries !== undefined) http.maxRetries = args.forkRetries;
  if (args.forkRetryBackoff !== undefined)
    http.retryBackoffMs = args.forkRetryBackoff;
  return http;
}
