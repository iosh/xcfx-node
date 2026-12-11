import yargs from "yargs";

import { CliUsageError } from "./errors.js";

function lastArgument<T>(value: T | T[]): T {
  return Array.isArray(value) ? value[value.length - 1] : value;
}

function numberArgument(value: number | number[]): number {
  const number = lastArgument(value);
  if (!Number.isFinite(number)) {
    throw new CliUsageError("Expected a finite numeric option value.");
  }
  return number;
}

const textOption = {
  type: "string" as const,
  requiresArg: true,
  coerce: lastArgument<string>,
};
const numberOption = {
  type: "number" as const,
  requiresArg: true,
  coerce: numberArgument,
};

const miningModes = ["auto", "manual"] as const;
const colorModes = ["auto", "always", "never"] as const;

export function parseArguments(argv: string[], version: string) {
  return yargs(argv)
    .scriptName("xcfx-node")
    .usage("$0 [options]")
    .locale("en")
    .parserConfiguration({
      "boolean-negation": false,
      "dot-notation": false,
      "greedy-arrays": false,
    })
    .option("host", {
      ...textOption,
      group: "Listener options:",
      describe: "Listening address",
    })
    .option("core-port", {
      ...numberOption,
      group: "Listener options:",
      describe: "Core HTTP/WS port; 0 selects a free port",
    })
    .option("espace-port", {
      ...numberOption,
      group: "Listener options:",
      describe: "eSpace HTTP/WS port; 0 selects a free port",
    })
    .option("no-core", {
      type: "boolean",
      group: "Listener options:",
      describe: "Disable Core listeners",
    })
    .option("no-espace", {
      type: "boolean",
      group: "Listener options:",
      describe: "Disable eSpace listeners",
    })
    .option("cors", {
      type: "string",
      group: "Listener options:",
      array: true,
      requiresArg: true,
      describe: "Allowed origin; may be repeated",
    })
    .option("no-cors", {
      type: "boolean",
      group: "Listener options:",
      describe: "Disable CORS",
    })
    .option("no-request-size-limit", {
      type: "boolean",
      group: "Listener options:",
      describe: "Disable the default HTTP request body limit",
    })
    .option("chain-id", {
      ...numberOption,
      group: "Node options:",
      describe: "Core chain ID override",
    })
    .option("espace-chain-id", {
      ...numberOption,
      group: "Node options:",
      describe: "eSpace chain ID override",
    })
    .option("network-id", {
      ...numberOption,
      group: "Node options:",
      describe: "Core address network ID override",
    })
    .option("mining", {
      ...textOption,
      coerce: lastArgument<(typeof miningModes)[number]>,
      choices: miningModes,
      group: "Mining options:",
      describe: "Block production mode",
    })
    .option("block-time", {
      ...numberOption,
      group: "Mining options:",
      alias: "b",
      describe: "Interval mining period in seconds",
    })
    .option("no-mining", {
      type: "boolean",
      group: "Mining options:",
      describe: "Mine only on explicit requests",
    })
    .option("mnemonic", {
      ...textOption,
      group: "Account options:",
      alias: "m",
      describe: "BIP-39 mnemonic for development accounts",
    })
    .option("accounts", {
      ...numberOption,
      group: "Account options:",
      alias: "a",
      describe: "Number of accounts to derive; 0 creates none",
    })
    .option("balance", {
      ...textOption,
      group: "Account options:",
      describe: "Initial balance per account in CFX, with up to 18 decimals",
    })
    .option("derivation-path", {
      ...textOption,
      group: "Account options:",
      describe: "BIP-32 parent derivation path",
    })
    .option("fork-core", {
      ...textOption,
      group: "Fork options:",
      describe: "Core HTTP fork endpoint",
    })
    .option("fork-espace", {
      ...textOption,
      group: "Fork options:",
      describe: "eSpace HTTP fork endpoint",
    })
    .option("fork-epoch", {
      ...numberOption,
      group: "Fork options:",
      describe: "Fixed fork epoch; omitted uses latest_state",
    })
    .option("fork-timeout", {
      ...numberOption,
      group: "Fork options:",
      describe: "Fork HTTP timeout in seconds",
    })
    .option("fork-retries", {
      ...numberOption,
      group: "Fork options:",
      describe: "Fork HTTP retry count",
    })
    .option("fork-retry-backoff", {
      ...numberOption,
      group: "Fork options:",
      describe: "Fork HTTP retry backoff in milliseconds",
    })
    .option("confirmed-depth", {
      ...numberOption,
      group: "Node options:",
      describe: "Local confirmation depth in epochs",
    })
    .option("finalized-depth", {
      ...numberOption,
      group: "Node options:",
      describe: "Local finality depth in epochs",
    })
    .option("state-history-limit", {
      ...numberOption,
      group: "Node options:",
      describe:
        "Recent queryable state epochs to retain; default 4096, 0 keeps all",
    })
    .option("state", {
      ...textOption,
      group: "State file options:",
      describe: "Load if present and save to the same path",
    })
    .option("load-state", {
      ...textOption,
      group: "State file options:",
      describe: "Load a state file at startup",
    })
    .option("dump-state", {
      ...textOption,
      group: "State file options:",
      describe: "Save periodically and at shutdown",
    })
    .option("state-interval", {
      ...numberOption,
      group: "State file options:",
      describe: "Periodic save interval in seconds; 0 saves only at shutdown",
    })
    .option("preserve-historical-states", {
      type: "boolean",
      group: "State file options:",
      describe: "Save all available historical state versions",
    })
    .option("config", {
      ...textOption,
      group: "Output options:",
      describe:
        "JSON file containing { node, listen }; API units are Drip and milliseconds",
    })
    .option("config-out", {
      ...textOption,
      group: "Output options:",
      describe: "Write startup information as JSON",
    })
    .option("silent", {
      type: "boolean",
      group: "Output options:",
      describe: "Disable the startup banner and runtime logs",
    })
    .option("color", {
      ...textOption,
      coerce: lastArgument<(typeof colorModes)[number]>,
      choices: colorModes,
      group: "Output options:",
      describe: "Runtime log colors: auto, always, or never",
    })
    .conflicts({
      "no-core": "core-port",
      "no-espace": "espace-port",
      "no-cors": "cors",
      "no-mining": ["mining", "block-time"],
      mining: "block-time",
      state: ["load-state", "dump-state"],
    })
    .help("help", "Show help")
    .alias("help", "h")
    .version("version", "Show version", version)
    .strictOptions()
    .check((args) => {
      // Positionals are not listed: they are often an unquoted mnemonic.
      if (args._.length !== 0)
        throw new CliUsageError("Unexpected positional arguments.");
      return true;
    })
    .showHelpOnFail(false)
    .exitProcess(false)
    .fail((message, error) => {
      if (error instanceof CliUsageError) throw error;
      throw new CliUsageError(message);
    })
    .parseSync();
}

export type CliArguments = ReturnType<typeof parseArguments>;
