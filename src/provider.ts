import { EventEmitter } from "node:events";
import type { NativeNode } from "../binding.js";
import { RpcError } from "./errors.js";

type Space = "core" | "espace";

export interface RequestArguments {
  readonly method: string;
  readonly params?: readonly unknown[] | object;
}

export interface ProviderMessage {
  readonly type: string;
  readonly data: unknown;
}

export type MessageListener = (message: ProviderMessage) => void;

interface PendingRequest {
  resolve(result: unknown): void;
  reject(error: RpcError): void;
}

interface MessageTarget {
  receive(message: ProviderMessage): void;
}

interface IncomingNotification {
  readonly method: string;
  readonly params: unknown;
}

type IncomingResponse =
  | { readonly id: unknown; readonly result: unknown }
  | {
      readonly id: unknown;
      readonly error: {
        readonly code: number;
        readonly message: string;
        readonly data?: unknown;
      };
    };

type Incoming = IncomingNotification | IncomingResponse;

/**
 * Response state retained by the native callback. User listeners are reached
 * weakly, so their closures cannot retain an otherwise unreachable node.
 */
export class Connection {
  readonly #space: Space;
  readonly #pendingRequests = new Map<string, PendingRequest>();
  #nextId = 1n;
  #ended = false;
  #messageTarget: WeakRef<MessageTarget> | undefined;
  // Keeps a temporary provider's native node alive until its requests settle.
  #retainedNode: NativeNode | undefined;

  constructor(space: Space) {
    this.#space = space;
  }

  setMessageTarget(target: MessageTarget): void {
    this.#messageTarget = new WeakRef(target);
  }

  request(node: NativeNode, args: RequestArguments): Promise<unknown> {
    return new Promise((resolve, reject) => {
      if (this.#ended) {
        throw disconnected();
      }
      const id = (this.#nextId++).toString();
      const text = JSON.stringify({
        jsonrpc: "2.0",
        id,
        method: args.method,
        params: args.params,
      });
      // Registration precedes submission, including immediately available responses.
      this.#pendingRequests.set(id, { resolve, reject });
      this.#submit(node, text);
    });
  }

  /** Native output is ordered; null marks its end. */
  readonly receive = (text: string | null): void => {
    if (text === null) {
      this.#end();
      return;
    }
    if (this.#ended) {
      return;
    }
    const message = JSON.parse(text) as Incoming;
    if ("method" in message) {
      this.#forwardNotification(message);
    } else {
      this.#settleResponse(message);
    }
  };

  #submit(node: NativeNode, text: string): void {
    try {
      this.#retainNode(node);
      node.send(this.#space, text);
    } catch (error) {
      try {
        this.#end(disconnected(error));
      } finally {
        // A broken native boundary must not leave a referenced callback alive.
        void node.close().catch(reportError);
      }
    }
  }

  #forwardNotification(message: IncomingNotification): void {
    this.#messageTarget
      ?.deref()
      ?.receive({ type: message.method, data: message.params });
  }

  #settleResponse(response: IncomingResponse): void {
    if (typeof response.id !== "string") {
      return;
    }
    const request = this.#pendingRequests.get(response.id);
    if (request === undefined) {
      return;
    }
    this.#pendingRequests.delete(response.id);
    try {
      if ("error" in response) {
        const { code, message, data } = response.error;
        request.reject(new RpcError(code, message, data));
      } else {
        request.resolve(response.result);
      }
    } finally {
      if (this.#pendingRequests.size === 0) {
        this.#releaseNode();
      }
    }
  }

  #end(error = disconnected()): void {
    if (this.#ended) {
      return;
    }
    this.#ended = true;
    const pending = [...this.#pendingRequests.values()];
    this.#pendingRequests.clear();
    try {
      for (const request of pending) {
        request.reject(error);
      }
    } finally {
      this.#releaseNode();
    }
  }

  #retainNode(node: NativeNode): void {
    if (this.#retainedNode !== undefined) {
      return;
    }
    this.#retainedNode = node;
    node.setKeepAlive(this.#space, true);
  }

  #releaseNode(): void {
    const node = this.#retainedNode;
    this.#retainedNode = undefined;
    if (node !== undefined) {
      node.setKeepAlive(this.#space, false);
    }
  }
}

function disconnected(cause?: unknown): RpcError {
  return new RpcError(4900, "Provider is disconnected", cause);
}

function reportError(error: unknown): void {
  queueMicrotask(() => {
    throw error;
  });
}

/** JSON-RPC requests and subscription messages for one Space of a node. */
export class Provider {
  readonly #node: NativeNode;
  readonly #connection: Connection;
  readonly #events = new EventEmitter<{
    message: [ProviderMessage];
  }>().setMaxListeners(0);
  readonly #messageTarget: MessageTarget = {
    receive: (message) => this.#emit(message),
  };

  constructor(node: NativeNode, connection: Connection) {
    this.#node = node;
    this.#connection = connection;
    connection.setMessageTarget(this.#messageTarget);
  }

  /** Rejects with RpcError for node errors or disconnection; encoding errors reject locally. */
  request(args: RequestArguments): Promise<unknown> {
    return this.#connection.request(this.#node, args);
  }

  /** Emits subscription notifications as message events. */
  on(event: "message", listener: MessageListener): this {
    if (event === "message") {
      this.#events.on(event, listener);
    }
    return this;
  }

  removeListener(event: "message", listener: MessageListener): this {
    if (event === "message") {
      this.#events.removeListener(event, listener);
    }
    return this;
  }

  #emit(message: ProviderMessage): void {
    for (const listener of this.#events.listeners("message")) {
      try {
        listener.call(this, message);
      } catch (error) {
        reportError(error);
      }
    }
  }
}
