# agy-intel — Rust AST & Live LSP Routing (`ServerName: "agy-intel_intel"`)

Complements `agy-fast` without overlap: keep `agy-fast` for text/regex search, file edits, and shell checks; call `agy-intel_intel` via `call_mcp_tool` for Tree-sitter AST & live LSP queries:

- `ast_symbols({ cwd, paths, kinds?, includeSignatures?, includeImports?, includeErrors? })`: Tree-sitter AST symbol hierarchy + syntax error check across 1–40 files (`rust`, `typescript`, `tsx`, `javascript`, `python`, `java`, `c`, `cpp`, `go`, `dart`). Prefer over `quick_outline` on macro/generic/nested code.
- `ast_query({ cwd, mode, symbols?, paths?, language?, query?, maxResults? })`: `definitions`, comment/string-free `references` (with scope), `calls` (`caller -> callee`), `imports`, or `tree_sitter_query`.
- `lsp_query({ cwd, requests: [{ op, file?, line?, column?, symbol?, language? }], timeoutSec? })`: Batch 1–15 live LSP ops (`definition`, `references`, `hover`, `type_definition`, `implementation`, `diagnostics`, `document_symbols`, `workspace_symbols`, `incoming_calls`, `outgoing_calls`). Pass 1-based `line` + `symbol` to auto-resolve columns.
- `intel_status({ shutdownLsp? })`: Check local LSP binaries or free warm LSP sessions.

Pass explicit project `cwd` and inspect any `Full output saved: <path>` spill file on truncation.
