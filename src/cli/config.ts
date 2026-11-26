import type {
  NativeAccountOptions,
  NativeForkOptions,
  NativeHttpRpcOptions,
} from "../../binding.js";
import type { ListenOptions } from "../listener.js";
import type { NodeConfig } from "../node.js";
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

function mergeNodeOptions(file: NodeConfig, args: CliArguments): NodeConfig {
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

  node.accounts = mergeAccounts(file.accounts, args);
  node.mining = mergeMining(file.mining, args);
  node.fork = mergeFork(file.fork, args);
  node.logging = args.silent === true ? false : (file.logging ?? true);
  node.logColor = args.color ?? file.logColor;
  return node;
}

function mergeMining(
  file: NodeConfig["mining"],
  args: CliArguments,
): NodeConfig["mining"] {
  if (args.blockTime !== undefined)
    return { mode: "interval", intervalMs: args.blockTime * 1000 };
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
  if (args.forkTimeout !== undefined)
    http.requestTimeoutMs = args.forkTimeout * 1000;
  if (args.forkRetries !== undefined) http.maxRetries = args.forkRetries;
  if (args.forkRetryBackoff !== undefined)
    http.retryBackoffMs = args.forkRetryBackoff;
  return http;
}
