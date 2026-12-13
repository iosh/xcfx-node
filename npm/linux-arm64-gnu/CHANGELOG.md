# @xcfx/node-linux-arm64-gnu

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
