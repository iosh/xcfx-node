import { writeFile } from "node:fs/promises";
import { constants } from "node:os";

import type { CreateNodeResult, Node } from "../node.js";
import type { CliArguments } from "./arguments.js";
import type { CliConfig } from "./config.js";
import { withCleanupError } from "./errors.js";
import { formatStartup, startupOutput } from "./output.js";

type OutputOptions = Pick<CliArguments, "silent" | "configOut">;

/** Owns signal handlers and the close operation started by the first signal. */
class Signals {
  readonly #node: Node;
  readonly #received = Promise.withResolvers<void>();
  #shutdown: Promise<void> | undefined;

  constructor(node: Node) {
    this.#node = node;
    process.on("SIGINT", this.#interrupt);
    process.on("SIGTERM", this.#terminate);
  }

  get received(): Promise<void> {
    return this.#received.promise;
  }

  get interrupted(): boolean {
    return this.#shutdown !== undefined;
  }

  close(): Promise<void> {
    return this.#shutdown ?? this.#node.close();
  }

  dispose(): void {
    process.removeListener("SIGINT", this.#interrupt);
    process.removeListener("SIGTERM", this.#terminate);
  }

  readonly #interrupt = () => this.#onSignal("SIGINT");
  readonly #terminate = () => this.#onSignal("SIGTERM");

  #onSignal(name: "SIGINT" | "SIGTERM"): void {
    if (this.interrupted) process.exit(128 + constants.signals[name]);

    this.#shutdown = this.#node.close();
    // A signal can arrive before the serving operation reaches its cleanup wait.
    void this.#shutdown.catch(() => {});
    this.#received.resolve();
  }
}

export async function runNode(
  config: CliConfig,
  options: OutputOptions,
  version: string,
): Promise<void> {
  // Help and version work without loading a platform-specific native module.
  const { createNodeResult } = await import("../node.js");
  const created = await createNodeResult(config.node);
  const node = created.node;
  const signals = new Signals(node);
  let failure: { error: unknown } | undefined;

  try {
    await serve(created, version, config, options, signals);
  } catch (error) {
    failure = { error };
  } finally {
    try {
      await signals.close();
    } catch (error) {
      failure = {
        error:
          failure === undefined
            ? error
            : withCleanupError(failure.error, error),
      };
    } finally {
      signals.dispose();
    }
  }

  if (failure !== undefined) throw failure.error;
}

async function serve(
  created: CreateNodeResult,
  version: string,
  config: CliConfig,
  options: OutputOptions,
  signals: Signals,
): Promise<void> {
  const node = created.node;
  const listener = await Promise.race([
    node.listen(config.listen),
    signals.received.then(() => undefined),
  ]);
  if (listener === undefined || signals.interrupted) return;

  const urls = listener.urls;
  const output = startupOutput(version, created, urls, config.node.accounts);
  if (options.configOut !== undefined) {
    await writeFile(options.configOut, `${JSON.stringify(output, null, 2)}\n`);
  }
  if (signals.interrupted) return;
  if (options.silent !== true) console.log(formatStartup(output));

  if (urls.core === undefined && urls.espace === undefined) return;
  await Promise.race([
    signals.received,
    listener.closed.then(() => {
      if (!signals.interrupted)
        throw new Error("RPC listeners stopped unexpectedly.");
    }),
  ]);
}
