# agy-intel — Rust AST & Live LSP Routing (`ServerName: "agy-intel_intel"`)

Complements `agy-fast` without overlap: keep `agy-fast` for raw text/regex search, file edits, and shell checks; call `agy-intel_intel` (via `call_mcp_tool` when lazy) for real Tree-sitter AST & compiler-backed LSP queries:

- `ast_symbols({ cwd, paths, kinds?, includeSignatures?, includeImports?, includeErrors? })`: True Tree-sitter AST symbol hierarchy + syntax error check across 1–40 files (`rust`, `typescript`, `tsx`, `javascript`, `python`, `java`, `c`, `cpp`, `go`, `dart`). Prefer over regex `quick_outline` on Rust/C/C++/Java/Dart/TS or macro/generic/nested code.
- `ast_query({ cwd, mode, symbols?, paths?, language?, query?, maxResults? })`: Structural `definitions`, comment/string-free `references` (with enclosing scope), `calls` (`caller -> callee`), `imports`, or `tree_sitter_query` S-expressions.
- `lsp_query({ cwd, requests: [{ op, file?, line?, column?, symbol?, language? }], timeoutSec? })`: Batch 1–15 live LSP ops (`definition`, `references`, `hover`, `type_definition`, `implementation`, `diagnostics`, `document_symbols`, `workspace_symbols`, `incoming_calls`, `outgoing_calls`). Pass 1-based `line` + `symbol` to auto-resolve UTF-16 columns.
- `intel_status({ shutdownLsp? })`: Check local LSP binaries or free warm LSP sessions.

Always pass explicit project `cwd` and inspect any `Full output saved: <path>` spill file on truncation.
