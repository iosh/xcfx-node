# @xcfx/node-linux-x64-gnu

## 0.9.1

### Patch Changes

- b01b198: Fix RPC, tracing, and fork reset issues, and improve speed and memory usage:
  
  - Return errors instead of crashing on invalid RPC inputs (such as block hashes in `debug_traceBlockByNumber` or oversized gas limits), and list `debug` and `trace` in `rpc_modules`.
  - Keep CIP-37 address prefixes, log filters, and subscriptions in sync after `xcfx_reset` / `anvil_reset` changes the fork network or epoch.
  - Align Core Space `trace_*` output with Conflux Core by filtering out eSpace sub-traces and reporting self-destructs as `"suicide"`.
  - Improve startup speed, block production, fork caching, and state file memory usage.

## 0.9.0

### Minor Changes

- 69a4ce2: Update the binary that `@xcfx/node` uses to run Core Space and eSpace directly
  in Node.js. The binary also supports RPC over HTTP and WebSocket.
- d3cac56: Add state file loading, dumping, and periodic saving for local and forked nodes
  (including offline fork restore and `.gz` compression) via CLI flags,
  `createNode()` options, and `node.dumpState()`.

### Patch Changes

- 0b35bed: Add x64 and arm64 builds for Linux systems that use musl, such as Alpine Linux.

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

## 0.3.1

### Patch Changes

- 8b0f478: Added pollLifetimeInSeconds and getLogsFilterMaxLimit to config

## 0.3.0

### Minor Changes

- 34f5028: Update version Number(no changes)

## 0.2.0

### Minor Changes

- c1ab144: Use napi-rs to create a conflux-rust binding
