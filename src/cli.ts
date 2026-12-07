#!/usr/bin/env node

import { readFile } from "node:fs/promises";
import { parseArguments } from "./cli/arguments.js";
import { loadConfig } from "./cli/config.js";
import { errorMessage, exitCode } from "./cli/errors.js";
import { runNode } from "./cli/run.js";

async function main(): Promise<void> {
  const metadata: { version: string } = JSON.parse(
    await readFile(new URL("../package.json", import.meta.url), "utf8"),
  );
  const args = parseArguments(process.argv.slice(2), metadata.version);
  if (args.help === true || args.version === true) return;
  const config = await loadConfig(args);
  await runNode(config, args, metadata.version);
}

main().catch((error: unknown) => {
  console.error(errorMessage(error));
  process.exitCode = exitCode(error);
});
