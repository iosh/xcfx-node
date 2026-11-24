import {
  createNode as createNativeNode,
  type NativeNode,
  type NativeNodeInfo,
  type NativeNodeOptions,
} from "../binding.js";
import { DEFAULT_ACCOUNTS } from "./accounts.js";
import { Listener, type ListenOptions } from "./listener.js";
import { Connection, Provider } from "./provider.js";

export type NodeConfig = NativeNodeOptions;
export type NodeInfo = NativeNodeInfo;

export class Node {
  readonly core: Provider;
  readonly espace: Provider;
  readonly #native: NativeNode;

  constructor(native: NativeNode, core: Connection, espace: Connection) {
    this.#native = native;
    this.core = new Provider(native, core);
    this.espace = new Provider(native, espace);
  }

  /** Effective settings and chain positions captured at startup. */
  get info(): NodeInfo {
    return this.#native.info();
  }

  /** Starts the selected HTTP/WS endpoints; binding errors carry a string code. */
  async listen(options?: ListenOptions): Promise<Listener> {
    const native = await this.#native.listen(options);

    try {
      return new Listener(this.#native, native);
    } catch (error) {
      await native.close().catch(() => {});
      throw error;
    }
  }

  /** Stops admission and waits for native cleanup. Repeated calls share the result. */
  async close(): Promise<void> {
    await this.#native.close();
  }
}

/** Starts a node with public development accounts unless an account source is supplied. */
export async function createNode(config?: NodeConfig): Promise<Node> {
  const core = new Connection("core");
  const espace = new Connection("espace");
  const native = await createNativeNode(
    config,
    core.receive,
    espace.receive,
    DEFAULT_ACCOUNTS.privateKeys.slice(),
  );
  return new Node(native, core, espace);
}
