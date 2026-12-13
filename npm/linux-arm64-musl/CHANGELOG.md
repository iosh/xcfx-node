# @xcfx/node-linux-arm64-musl

## 0.9.0

### Minor Changes

- 69a4ce2: Update the binary that `@xcfx/node` uses to run Core Space and eSpace directly
  in Node.js. The binary also supports RPC over HTTP and WebSocket.
- d3cac56: Add state file loading, dumping, and periodic saving for local and forked nodes
  (including offline fork restore and `.gz` compression) via CLI flags,
  `createNode()` options, and `node.dumpState()`.

### Patch Changes

- 0b35bed: Add x64 and arm64 builds for Linux systems that use musl, such as Alpine Linux.
