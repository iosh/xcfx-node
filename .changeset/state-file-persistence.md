---
"@xcfx/node": minor
"@xcfx/node-darwin-arm64": minor
"@xcfx/node-linux-arm64-gnu": minor
"@xcfx/node-linux-arm64-musl": minor
"@xcfx/node-linux-x64-gnu": minor
"@xcfx/node-linux-x64-musl": minor
"@xcfx/node-win32-x64-msvc": minor
---

Add state file loading, dumping, and periodic saving for local and forked nodes
(including offline fork restore and `.gz` compression) via CLI flags,
`createNode()` options, and `node.dumpState()`.
