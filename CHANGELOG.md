# @xcfx/node

## 0.9.1

### Patch Changes

- b01b198: Fix RPC, tracing, and fork reset issues, and improve speed and memory usage:
  
  - Return errors instead of crashing on invalid RPC inputs (such as block hashes in `debug_traceBlockByNumber` or oversized gas limits), and list `debug` and `trace` in `rpc_modules`.
  - Keep CIP-37 address prefixes, log filters, and subscriptions in sync after `xcfx_reset` / `anvil_reset` changes the fork network or epoch.
  - Align Core Space `trace_*` output with Conflux Core by filtering out eSpace sub-traces and reporting self-destructs as `"suicide"`.
  - Improve startup speed, block production, fork caching, and state file memory usage.

## 0.9.0

### Minor Changes

- 69a4ce2: Start a local Conflux node in your Node.js app or tests with `createNode()`.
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
- d3cac56: Add state file loading, dumping, and periodic saving for local and forked nodes
  (including offline fork restore and `.gz` compression) via CLI flags,
  `createNode()` options, and `node.dumpState()`.

## 0.8.0

### Minor Changes

- f0877b0: Drop Intel macOS (darwin-x64 / x86_64-apple-darwin) support. Only Apple Silicon (arm64) macOS builds are provided.

### Patch Changes

- 227e208: Bump conflux-rust version to v3.0.2

## 0.7.0

### Minor Changes

- d4430b3: Bump conflux-rust version to v3.0.1

## 0.6.0

### Minor Changes

- be6b286: Added aarch64-unknown-linux-gnu support
- 058782e: Bump conflux-rust version to v2.5.0

## 0.5.1

### Patch Changes

- 2a4defa: Added type exports

## 0.5.0

### Minor Changes

- 63b8773: Refactored Conflux node now runs via child_process
- cbba2df: Added support for configuration via external config file
- eb8e6f4: Added support for confluxDataDir to configure the data storage location

### Patch Changes

- 4c46a34: Added poll_lifetime_in_seconds default value
- bbea078: Added exit-hook package to handle process exit
- 061f568: Remove the log_file config
- 0c7b18f: Added `cip112_transition_height` parameter to the configuration"
- 9372280: Set `posReferenceEnableHeight` default value to 0, which enables POS by node start

## 0.4.0

### Minor Changes

- 5424c0a: Updated conflux-rust 2.4.1

## 0.3.2

### Patch Changes

- 8b0f478: Added pollLifetimeInSeconds and getLogsFilterMaxLimit to config

## 0.3.1

### Patch Changes

- e18c3e2: Added config files update cive version

## 0.3.0

### Minor Changes

- 34f5028: Update version Number(no changes)

## 0.2.0

### Minor Changes

- c1ab144: Use napi-rs to create a conflux-rust binding
