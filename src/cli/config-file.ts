import { readFile } from "node:fs/promises";

import type { NativeNodeOptions } from "../../binding.js";
import type { ListenOptions } from "../listener.js";
import { CliUsageError } from "./errors.js";

export interface CliConfig {
  node: NativeNodeOptions;
  listen: ListenOptions;
}

export function configObject(
  value: unknown,
  field: string,
): Record<string, unknown> {
  if (value == null) return {};
  if (typeof value !== "object" || Array.isArray(value)) {
    throw new CliUsageError(`${field} must be an object.`);
  }
  return value as Record<string, unknown>;
}

export async function readConfigFile(path?: string): Promise<CliConfig> {
  if (path === undefined) return { node: {}, listen: {} };

  let content: string;
  try {
    content = await readFile(path, "utf8");
  } catch {
    throw new CliUsageError("Unable to read --config file.");
  }

  let parsed: unknown;
  try {
    parsed = JSON.parse(content);
  } catch {
    throw new CliUsageError("--config file must contain valid JSON.");
  }
  if (parsed === null) {
    throw new CliUsageError(
      "--config file must contain a { node, listen } object.",
    );
  }

  const file = configObject(parsed, "config");
  // Native conversion owns field validation; JSON input has no getters.
  return {
    node: { ...configObject(file.node, "node") },
    listen: { ...configObject(file.listen, "listen") },
  };
}
