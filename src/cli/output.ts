import type {
  NativeAccountOptions,
  NativeCreateNodeResult,
} from "../../binding.js";
import { getDefaultAccountDisplay } from "../accounts.js";
import type { ListenerUrls } from "../listener.js";

export function startupOutput(
  version: string,
  info: Omit<NativeCreateNodeResult, "node">,
  urls: ListenerUrls,
  accounts: NativeAccountOptions | undefined,
) {
  const credentials = getDefaultAccountDisplay(accounts);
  return {
    version,
    instanceId: info.instanceId,
    chainId: info.chainId,
    espaceChainId: info.espaceChainId,
    networkId: info.networkId,
    mining: info.mining,
    // Both spaces enumerate startup signing keys in the same registration order.
    accounts: info.coreAccounts.map((core, index) => ({
      core,
      espace: info.espaceAccounts[index],
      ...(info.initialAccountBalance === undefined
        ? {}
        : { balance: info.initialAccountBalance }),
    })),
    urls,
    ...(info.fork === undefined ? {} : { fork: info.fork }),
    ...(credentials === undefined ? {} : credentials),
  };
}

export type StartupOutput = ReturnType<typeof startupOutput>;

function formatCfx(drip: string): string {
  const value = BigInt(drip);
  const whole = value / 10n ** 18n;
  const fraction = (value % 10n ** 18n)
    .toString()
    .padStart(18, "0")
    .replace(/0+$/, "");
  return fraction === "" ? whole.toString() : `${whole}.${fraction}`;
}

export function formatStartup(output: StartupOutput): string {
  const lines = [`xcfx-node v${output.version}`, "", "Accounts", "========"];
  for (const [index, account] of output.accounts.entries()) {
    lines.push(`(${index}) Core:   ${account.core}`);
    const balance =
      account.balance === undefined
        ? ""
        : ` (${formatCfx(account.balance)} CFX per Space)`;
    lines.push(`    eSpace: ${account.espace}${balance}`);
  }
  if (output.mnemonic !== undefined) {
    const privateKeys = output.privateKeys ?? [];
    lines.push("", "Public development keys", "=======================");
    for (const [index, key] of privateKeys.entries())
      lines.push(`(${index}) ${key}`);
    lines.push(
      `Mnemonic: ${output.mnemonic}`,
      `Derivation path: ${output.derivationPath}`,
    );
    if (privateKeys.length < output.accounts.length)
      lines.push("Keys not listed derive from the mnemonic and path.");
  }
  lines.push(
    "",
    `Core chain ID: ${output.chainId}`,
    `eSpace chain ID: ${output.espaceChainId}`,
    `Network ID: ${output.networkId}`,
  );
  const mining =
    output.mining.mode === "interval"
      ? `interval (${output.mining.intervalMs} ms)`
      : output.mining.mode;
  lines.push(`Mining: ${mining}`);
  if (output.fork !== undefined) {
    const fork = output.fork;
    if (fork.coreOrigin !== undefined && fork.espaceOrigin !== undefined) {
      lines.push(
        "",
        `Fork Core: ${fork.coreOrigin}`,
        `Fork eSpace: ${fork.espaceOrigin}`,
      );
    } else {
      lines.push("", "Fork mode: offline (cached state)");
    }
    lines.push(
      `Fork epoch: ${fork.epochHeight}`,
      `Fork pivot: ${fork.pivotHash}`,
    );
    lines.push(
      `Source chain IDs: ${fork.chainId} / ${fork.espaceChainId}; network ID: ${fork.networkId}`,
    );
  }
  const endpoints = [
    ["Core", output.urls.core],
    ["eSpace", output.urls.espace],
  ] as const;
  for (const [space, urls] of endpoints) {
    if (urls === undefined) continue;
    lines.push("", `${space} HTTP: ${urls.http}`, `${space} WS:   ${urls.ws}`);
  }
  return lines.join("\n");
}
