<div align="center">

# xcfx-node

**Run a local Conflux node natively in Node.js — in-process or via CLI.**

[Documentation](https://xcfx-node.zyx.ee/docs) · [Quickstart](#quickstart) · [CLI](https://xcfx-node.zyx.ee/docs/reference/cli) · [Dev RPC](https://xcfx-node.zyx.ee/docs/reference/dev-rpc)

</div>

---

```text
┌───────────────────────────┐       ┌───────────────────────────┐
│   Node.js (in-process)    │       │      CLI / RPC Server     │
│        createNode()       │       │ npx @xcfx/node · listen() │
└─────────────┬─────────────┘       └─────────────┬─────────────┘
              └─────────────────┬─────────────────┘
                                ▼
                       @xcfx/node (N-API)
              ┌─────────────────┴─────────────────┐
              ▼                                   ▼
┌───────────────────────────┐       ┌───────────────────────────┐
│        Core Space         │       │          eSpace           │
│  cfx_* · :12537 · 201029  │       │   eth_* · :8545 · 31337   │
└─────────────┬─────────────┘       └─────────────┬─────────────┘
              └─────────────────┬─────────────────┘
                                ▼
┌───────────────────────────────────────────────────────────────┐
│                  Single Conflux Rust Runtime                  │
│    Mining · Forking · Snapshots · State Overrides · Reorgs    │
└───────────────────────────────────────────────────────────────┘
```

## Quickstart

Requires **Node.js >= 22.13.0** (ESM).

### CLI

```bash
# Start a local node (Core Space :12537, eSpace :8545)
npx @xcfx/node

# Fork Conflux mainnet
npx @xcfx/node \
  --fork-core https://main.confluxrpc.com \
  --fork-espace https://evm.confluxrpc.com
```

### Node.js

```bash
npm install @xcfx/node
```

Run in memory without opening any network ports:

```ts
import { createNode } from "@xcfx/node";

const node = await createNode();
const epoch = await node.core.request({ method: "cfx_epochNumber" });
const block = await node.espace.request({ method: "eth_blockNumber" });

await node.close();
```

To expose HTTP and WebSocket endpoints for a wallet or frontend, call `listen()` on the same instance (`0` picks a free port):

```ts
const listener = await node.listen({ core: 0, espace: 0 });
console.log(listener.urls);
await listener.close();
```

## Highlights

- **Dual Space** — Core Space (`cfx_*`) and eSpace (`eth_*`) share one chain and advance together.
- **In-process & Server** — Embed in tests without opening ports, or serve HTTP/WS via `node.listen()` and the CLI.
- **Network Forking** — Fork Conflux mainnet or testnet on demand via CLI flags or `NodeConfig`.
- **State Persistence** — Save and restore local or forked node state (including offline fork restore and `.gz` compression) via `--state` / `--load-state` / `--dump-state` or `node.dumpState()`.
- **Dev Controls** — Auto/interval/manual mining, time travel, impersonation, snapshots, state overrides, reorgs, and subscriptions.
- **Native Runtime** — Powered by Conflux Rust via prebuilt N-API binaries, with fast startup and no external daemon or Docker required.

<details>
<summary><strong>Defaults & Prebuilt Platforms</strong></summary>

### Defaults

| Setting | Default |
| --- | --- |
| Core Space | `http://127.0.0.1:12537` / `ws://127.0.0.1:12537` · Chain ID `201029` · Network ID `201029` |
| eSpace | `http://127.0.0.1:8545` / `ws://127.0.0.1:8545` · Chain ID `31337` |
| Accounts | 10 public development accounts, `10,000 CFX` per account in each Space |
| Mining | `auto` (mines immediately on transaction submission) |

### Prebuilt Binaries

| OS | Architecture | Target |
| --- | --- | --- |
| macOS | arm64 | `aarch64-apple-darwin` |
| Linux (GNU) | x64, arm64 | `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` |
| Linux (musl) | x64, arm64 | `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` |
| Windows | x64 | `x86_64-pc-windows-msvc` |

</details>

<details>
<summary><strong>Building from Source</strong></summary>

Requires Rust (pinned in `rust-toolchain.toml`), Node.js >= 22.13.0, and pnpm.

```bash
pnpm install
pnpm run build        # build native addon (or build:debug)
pnpm test             # compile TypeScript and run tests
```

</details>

## Documentation

See the [documentation](https://xcfx-node.zyx.ee/docs) for guides and full API references:

- [How It Works](https://xcfx-node.zyx.ee/docs/how-it-works) — dual-space architecture, mining, and lifecycle
- [Node & Configuration](https://xcfx-node.zyx.ee/docs/reference/node) — programmatic API and configuration options
- [CLI Reference](https://xcfx-node.zyx.ee/docs/reference/cli) — flags, config files, and forking options
- [RPC Reference](https://xcfx-node.zyx.ee/docs/reference/dev-rpc) — development controls, [Core Space](https://xcfx-node.zyx.ee/docs/reference/core-rpc), and [eSpace](https://xcfx-node.zyx.ee/docs/reference/espace-rpc)

## License

[MIT](https://github.com/iosh/xcfx-node/blob/main/LICENSE)
