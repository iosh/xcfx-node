import type {
  NativeListener,
  NativeListenerUrls,
  NativeListenOptions,
  NativeNode,
} from "../binding.js";

export type ListenOptions = NativeListenOptions;
export type ListenerUrls = NativeListenerUrls;

/** One HTTP/WS listener group, independent of the node's in-process providers. */
export class Listener {
  readonly #native: NativeListener;
  readonly closed: Promise<void>;

  constructor(node: NativeNode, native: NativeListener) {
    this.#native = native;

    // The completion wait pins the owners while the listener is active,
    // including when the caller no longer retains the returned wrapper.
    const owners: { node?: NativeNode; listener?: NativeListener } = {
      node,
      listener: native,
    };

    this.closed = native.closed().finally(() => {
      owners.node = undefined;
      owners.listener = undefined;
    });

    // Failure remains observable through closed without forcing an unhandled rejection.
    void this.closed.catch(() => {});
  }

  get urls(): ListenerUrls {
    return this.#native.urls();
  }

  /** Stops this group's network connections and waits for resource cleanup. */
  async close(): Promise<void> {
    await this.#native.close();
  }
}
