# agy-intel

Native Rust **Tree-sitter AST** and **Live LSP Bridge** MCP plugin for Google Antigravity, designed to run alongside `agy-fast` with zero tool overlap and compact context rules.

## Features

- **10 Compiled Tree-sitter Dialects (100% Offline, Zero External Runtime):**
  `rust`, `typescript`, `tsx`, `javascript`, `python`, `java`, `c`, `cpp`, `go`, `dart`.
- **4 Batched, Flat-Schema Read-Only MCP Tools (`agy-intel_intel`):**
  1. `ast_symbols` — Hierarchical AST symbol trees, concise signatures, imports, and real syntax error (`ERROR`/`MISSING`) diagnostics across up to 40 files per call.
  2. `ast_query` — Structural AST queries across a project (`definitions`, comment/string-free `references` with enclosing declaration scope, `calls` with `caller -> callee`, `imports`, and `tree_sitter_query` S-expression captures).
  3. `lsp_query` — Persistent live Language Server client pool supporting 1–15 batched semantic operations (`definition`, `references`, `hover`, `type_definition`, `implementation`, `diagnostics`, `document_symbols`, `workspace_symbols`, `incoming_calls`, `outgoing_calls`) with automatic project-root discovery and automatic `symbol` -> UTF-16 column resolution.
  4. `intel_status` — Introspects compiled Tree-sitter ABIs, verifies local LSP binaries (detecting broken `rustup` proxy shims), lists warm LSP sessions, and optionally shuts them down (`shutdownLsp: true`).
- **Antigravity Desktop Compatible:**
  - Configured in `lazy` mode by default (avoiding Desktop `hub-2.43.1` eager tool drops).
  - Enforces `<= 8,800` UTF-8 byte tool output cap with automatic spill files in `%USERPROFILE%\.gemini\cache\agy-intel\spills\`.

## Supported Local LSP Servers

| Language Family | Checked Binaries | Environment Override | Install Command |
| :--- | :--- | :--- | :--- |
| Rust | `rust-analyzer` | `AGY_INTEL_LSP_RUST` | `rustup component add rust-analyzer` |
| Dart / Flutter | `dart language-server --protocol=lsp` | `AGY_INTEL_LSP_DART` | Included with Flutter / Dart SDK |
| TypeScript / JS | `vtsls --stdio`, `typescript-language-server --stdio` | `AGY_INTEL_LSP_TS` | `npm i -g typescript-language-server typescript` |
| Python | `basedpyright-langserver --stdio`, `pyright-langserver --stdio`, `pylsp` | `AGY_INTEL_LSP_PYTHON` | `pip install basedpyright` |
| C / C++ | `clangd` | `AGY_INTEL_LSP_CPP` | Install LLVM / `clangd` |
| Go | `gopls serve` | `AGY_INTEL_LSP_GO` | `go install golang.org/x/tools/gopls@latest` |
| Java | `jdtls` | `AGY_INTEL_LSP_JAVA` | Install Eclipse JDT.LS |

## Build & Install

```powershell
cd C:\agy-intel-rust
cargo test
.\install.ps1
```
