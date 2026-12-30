# agy-intel (v0.4.1 — All-in-One Native Rust Edition)

Self-contained native Rust **Concurrent Task-Latency Accelerator**, **Multi-Threaded 10-Language Tree-sitter AST Engine**, and **Persistent Live LSP Bridge** for Google Antigravity — replacing Node-based `agy-fast` in a single ~15 MB standalone executable (~2–5 MB idle RAM, zero Node.js runtime).

## Included Components

### 1. Native `SessionStart` Hook (`agy-intel --hook session-start`)
- Injects a `<1.5 KB` repository snapshot (branch, clean/dirty count, top 3 commits, project manifests, zero-overhead Live LSP readiness hint, directory layout, and `>24,000 B` rule truncation warnings) in ~45ms with zero Node cold start.

### 2. 8 Concurrent Batched MCP Tools (`agy-intel_intel`)
1. `batch_search` — In-process Rust `ripgrep` (`grep-searcher` + `grep-regex` + `ignore` + `globset`) running 1–20 concurrent `text`, `regex`, `glob`, `fuzzy`, and strict read-only `git` queries per call, sharing a parallel multi-threaded directory walk across queries on the same root (with optional `includeIgnored: true` to search `.gitignore`'d files).
2. `read_slices` — Multi-file line-range (`path:10-40,80-110`) and Tree-sitter AST symbol-body (`path::fn_name,Type.method,Cache<K,V>.get,Trait.method`) reader.
3. `apply_edits` — Atomic / `bestEffort` multi-file, multi-hunk patcher & creator with duplicate-target rejection, full disk rollback on mid-batch write error, strict workspace `cwd` write boundary, binary/non-UTF-8 protection, CRLF & UTF-8 BOM preservation, `<=50`-line drift auto-recovery, automatic warm-LSP `didChangeWatchedFiles`/`didSave` sync, compact diff, and inline `verify`.
4. `run_checks` — Concurrent build/lint/test runner (1–12 commands, `concurrency` 1–8, `outputMode: "compact" | "full"`, `failFast`, `CI=1` default).
5. `ast_symbols` — Hierarchical Tree-sitter AST symbol trees, declaration headers, imports, and syntax error (`ERROR`/`MISSING`) diagnostics across 1–40 files (`rust`, `typescript`, `tsx`, `javascript`, `python`, `java`, `c`, `cpp`, `go`, `dart`), with automatic C vs C++ `.h` header classification.
6. `ast_query` — Multi-threaded structural AST queries across up to 4,000 files (`definitions`, comment/string-free `references` with enclosing declaration scope, `calls` with `caller -> callee`, `imports`, and `tree_sitter_query` S-expression captures) with explicit truncation reporting.
7. `lsp_query` — Persistent live Language Server client pool executing 1–15 parallel semantic operations (`definition`, `references`, `hover`, `type_definition`, `implementation`, `diagnostics`, `document_symbols`, `workspace_symbols`, `incoming_calls`, `outgoing_calls`, `rename_preview`) with singleflight cold-start protection, background idle TTL reaper (`AGY_INTEL_LSP_IDLE_SEC`, default `600`), LRU session cap (`AGY_INTEL_LSP_MAX_SESSIONS`, default `3`), `rust-analyzer` `experimental/serverStatus` quiescence tracking, and automatic `symbol` -> UTF-16 column resolution.
8. `intel_status` — Introspects compiled Tree-sitter ABIs, verifies local LSP binaries (unwrapping Windows `.cmd`/`.bat` shims directly to `node.exe`/`dart.exe` and rejecting broken `rustup` proxies), lists warm LSP sessions with idle timers and pool limits, and supports `shutdownLsp: true` to free RAM.

## Supported Local LSP Servers

| Language Family | Checked Binaries | Environment Override | Install Command |
| :--- | :--- | :--- | :--- |
| Rust | `rust-analyzer` | `AGY_INTEL_LSP_RUST` | `rustup component add rust-analyzer` |
| Dart / Flutter | `dart language-server --protocol=lsp` | `AGY_INTEL_LSP_DART` | Included with Flutter / Dart SDK |
| TypeScript / JS | `vtsls --stdio`, `typescript-language-server --stdio` | `AGY_INTEL_LSP_TS` | `npm i -g typescript-language-server typescript@6` |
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
