# agy-intel — All-in-One Native Rust Accelerator, AST & Live LSP (`ServerName: "agy-intel_intel"`)

Built-in `read_file` is locally allowlisted (`~7ms`, `46 KB / 800 lines`, `0` cloud review), while MCP tools, `edit_file`, `write_file`, and `run_command` go through cloud review (`~1.1–1.5s`). Route tasks to minimize turn latency while preserving 100% log and symbol accuracy:

| Task | Preferred Tool |
| :--- | :--- |
| Read `1–2` known-small files (`<=800` lines) or `4–8` known line ranges | Built-in `read_file` (parallel; zero cloud review) |
| Unknown-length / `>800`-line files or `>=2` code structure & syntax checks | `ast_symbols` (Tree-sitter AST across 1–40 files: `rust`, `typescript`, `tsx`, `javascript`, `python`, `java`, `c`, `cpp`, `go`, `dart`) |
| Read exact AST symbol bodies (`path::sym,Type.m`) or tight multi-file slices (`path:s-e`) | `read_slices` (up to 30 slices/call) |
| `>=2` literal/regex/glob/fuzzy/read-only `git` queries across files or repos | `batch_search` (in-process Rust ripgrep, 1–20 queries/call; `includeIgnored: true` to include `.gitignore`'d files) |
| Structural `definitions`, comment/string-free `references`, `calls` (`caller -> callee`), `imports`, or S-expr | `ast_query` (multi-threaded AST scan up to 4,000 files; auto-detects C++ `.h` headers) |
| Compiler-backed types (`hover`), `definition`, `references`, `diagnostics`, call hierarchy, `rename_preview` | `lsp_query` (1–15 parallel ops/call; 1-based `line` + `symbol` auto-resolves UTF-16 columns; idle LSPs auto-reap) |
| Single-file edit without `verify`, OR large file creations / edits `>8 KB` | Built-in `edit_file` / `write_file` |
| `>=2`-file atomic edits (compact `<=8 KB`), OR edit + inline `verify` | `apply_edits` (pass `edits` as compact JSON array string; auto-syncs warm LSPs; `bestEffort: true` for `>=3` files) |
| `>=2` concurrent builds/lints/tests (or noisy `>10 KB` logs) | `run_checks` (`outputMode: "full"` mandatory when verifying `0 Warning`; single quick probes stay on `run_command`) |

## Accuracy & Hygiene Guardrails

1. **Always pass explicit project `cwd`** on `call_mcp_tool(ServerName: "agy-intel_intel", ...)` (especially when workspace root is `C:\`).
2. **Full logs for `0 Warning`**: Never rely on `run_checks(outputMode: "compact")` or `apply_edits(verifyOutputMode: "compact")` to claim `0 Warning`; pass `outputMode: "full"` (or `run_command`) so compiler/linter warnings on exit-0 builds are never folded.
3. **Inspect spill files on truncation**: Whenever any tool output prints `Full output saved: <path>`, read that spill file (`read_file(StartLine, EndLine)` or `batch_search`) instead of guessing folded/truncated lines.
4. **Lockfiles & minified bundles**: `batch_search` (`text`/`regex`) skips lockfiles, `*.min.{js,css,mjs,cjs}`, and `*.map` by default; pass explicit `path` or `glob` when auditing them.
5. **Safe `apply_edits.edits` JSON string (`<=8 KB`)**: Under lazy `call_mcp_tool`, pass `edits` as a JSON-encoded array string (`'[{"path":"a.rs","hunks":[{"target":"...","replacement":"..."}]}]'`) with escaped `\n`/`\"`. For payloads `>8 KB` or on JSON-string parse errors, use built-in `edit_file`/`write_file` directly without retrying oversized JSON strings.
6. **Direct UI screenshot fidelity**: Read `1–2` UI screenshots directly in `<150k`-token sessions; delegate bulk (`>=3`) image audits in `>150k`-token sessions to a subagent returning text findings.
