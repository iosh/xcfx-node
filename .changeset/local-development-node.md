---
"@xcfx/node": minor
---

Start a local Conflux node in your Node.js app or tests with `createNode()`.
Run `npx @xcfx/node` to start the node from the command line. Core Space
(`cfx_*`) and eSpace (`eth_*`) use the same chain.

- Start a local chain with test accounts that already have CFX. You can also
  fork Conflux Mainnet or Testnet at a fixed epoch. Use an RPC URL from that
  network for each Space.
- Mine blocks automatically, on a timer, or by calling `xcfx_mine`.
- Use `xcfx_*` methods to set block times, change account state, and take or
  restore snapshots. You can also send transactions as another account.
- Build branches in the Conflux Tree-Graph and test chain reorganizations
  (reorgs).
  [Development RPC](https://xcfx-node.zyx.ee/docs/reference/dev-rpc)
- Subscribe to chain events through `node.core`, `node.espace`, or WebSocket.
  Use RPC filters to check for changes over HTTP.
- Check Core Space block rewards with `cfx_getBlockRewardInfo`.
- Install on Linux systems that use musl, such as Alpine Linux. Prebuilt
  binaries are available for x64 and arm64.

**Upgrading from 0.8.x**

- Use Node.js 22.13.0 or later. Load `@xcfx/node` with an ES module `import`.
- Start the node with `await createNode(config)`. This replaces `createServer()`
  and `server.start()`. Replace `server.stop()` with `await node.close()`.
- Use `node.core.request()` or `node.espace.request()` to make RPC calls
  directly. Call `await node.listen()` to open HTTP and WebSocket ports.
  Each Space uses one port for both. The defaults are `12537` for Core Space
  and `8545` for eSpace. Set other ports with the `core` and `espace` options.
- Use `NodeConfig` for node settings. Rename `evmChainId` to `espaceChainId`.
  Set a one-second mining interval with
  `mining: { mode: "interval", intervalMs: 1000 }` in place of
  `devBlockIntervalMs: 1000`.
  [Node.js API](https://xcfx-node.zyx.ee/docs/reference/node)
- For a new local chain, the default Core Space chain ID and network ID are
  both `201029`. The default eSpace chain ID is `31337`.
- Pass a JSON file to `--config` when you use the CLI. Put node settings under
  `node` and listener settings under `listen`.
  [CLI reference](https://xcfx-node.zyx.ee/docs/reference/cli)
- By default, the node stores local chain state in memory and clears it on
  close. Use the state file options or `node.dumpState()` to persist and restore
  state across restarts.
