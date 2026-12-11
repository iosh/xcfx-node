import {
  createNode as createNativeNode,
  type NativeCreateNodeResult,
  type NativeNode,
  type NativeNodeOptions,
} from "../binding.js";
import { DEFAULT_ACCOUNTS } from "./accounts.js";
import { type NodeInfo, nodeInfoFromRpc, type RpcNodeInfo } from "./info.js";
import { Listener, type ListenOptions } from "./listener.js";
import { Connection, Provider } from "./provider.js";

/** Account configuration: either explicit private keys or mnemonic derivation. */
export type AccountConfig =
  | {
      privateKeys: string[];
      mnemonic?: never;
      count?: never;
      derivationPath?: never;
      balance?: string;
    }
  | {
      privateKeys?: never;
      mnemonic?: string;
      count?: number;
      derivationPath?: string;
      balance?: string;
    };

export type NodeConfig = Omit<NativeNodeOptions, "accounts"> & {
  accounts?: AccountConfig;
};
export type { NodeInfo } from "./info.js";

/** Internal creation output shared by the public factory and CLI. */
export type CreateNodeResult = Omit<NativeCreateNodeResult, "node"> & {
  readonly node: Node;
};

export class Node {
  readonly core: Provider;
  readonly espace: Provider;
  readonly #native: NativeNode;

  constructor(native: NativeNode, core: Connection, espace: Connection) {
    this.#native = native;
    this.core = new Provider(native, core);
    this.espace = new Provider(native, espace);
  }

  /** Captures current instance information; later changes do not update the returned value. */
  async info(): Promise<NodeInfo> {
    const result = await this.core.request({ method: "xcfx_nodeInfo" });
    return nodeInfoFromRpc(result as RpcNodeInfo);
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

  /** Atomically saves the current state, using the configured path when omitted. */
  async dumpState(path?: string): Promise<string> {
    return this.#native.dumpState(path);
  }
}

/** Starts a node with public development accounts unless an account source is supplied. */
export async function createNode(config?: NodeConfig): Promise<Node> {
  return (await createNodeResult(config)).node;
}

/** Prepares the node and its creation output before exposing either to callers. */
export async function createNodeResult(
  config?: NativeNodeOptions,
): Promise<CreateNodeResult> {
  const core = new Connection("core");
  const espace = new Connection("espace");
  const created = await createNativeNode(
    config,
    core.receive,
    espace.receive,
    DEFAULT_ACCOUNTS.privateKeys.slice(),
  );
  try {
    return {
      ...created,
      node: new Node(created.node, core, espace),
    };
  } catch (error) {
    await created.node.close().catch(() => {});
    throw error;
  }
}
