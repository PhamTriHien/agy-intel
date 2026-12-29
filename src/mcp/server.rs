use std::fmt::Write;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;

use crate::ast::languages::LangId;
use crate::ast::query::{run_ast_query, AstQueryMode, AstQueryParams};
use crate::ast::symbols::{extract_file_symbols, format_outlines, SymbolOptions};
use crate::lsp::pool::{LspPool, LspQueryItem};
use crate::lsp::registry::{probe_lsp_family, LspAvailability, LspFamily};
use crate::mcp::protocol::{read_mcp_message, write_mcp_message};
use crate::ops::checks::execute_run_checks;
use crate::ops::edits::execute_apply_edits_with_lsp;
use crate::ops::search::execute_batch_search;
use crate::ops::slices::execute_read_slices;
use crate::util::budget::{enforce_budget, spill_stats};
use crate::util::paths::{resolve_cwd, resolve_path};

const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_CONCURRENT_MCP_REQUESTS: usize = 12;

#[derive(Clone)]
pub struct McpServer {
    pub lsp_pool: Arc<LspPool>,
}

impl Default for McpServer {
    fn default() -> Self {
        Self::new()
    }
}

impl McpServer {
    pub fn new() -> Self {
        Self {
            lsp_pool: Arc::new(LspPool::new()),
        }
    }

    pub async fn serve_stdio<R, W>(&self, mut reader: R, writer: W) -> Result<(), String>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let writer = Arc::new(Mutex::new(writer));
        let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_MCP_REQUESTS));
        let mut join_set: JoinSet<()> = JoinSet::new();

        loop {
            while join_set.try_join_next().is_some() {}

            let next = match read_mcp_message(&mut reader).await {
                Ok(Some(pair)) => pair,
                Ok(None) => break,
                Err(parse_err) => {
                    let err_resp = json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": {
                            "code": -32700,
                            "message": parse_err
                        }
                    });
                    let mut w = writer.lock().await;
                    let _ = write_mcp_message(
                        &mut *w,
                        &err_resp,
                        crate::mcp::protocol::FramingMode::Newline,
                    )
                    .await;
                    break;
                }
            };

            let (msg, framing) = next;
            let is_init = msg
                .get("method")
                .and_then(Value::as_str)
                .is_some_and(|m| m == "initialize");

            if is_init {
                if let Some(reply) = self.handle_message(msg).await {
                    let mut w = writer.lock().await;
                    write_mcp_message(&mut *w, &reply, framing).await?;
                }
                continue;
            }

            let server = self.clone();
            let writer_clone = Arc::clone(&writer);
            let sem_clone = Arc::clone(&sem);
            join_set.spawn(async move {
                let Ok(_permit) = sem_clone.acquire().await else {
                    return;
                };
                if let Some(reply) = server.handle_message(msg).await {
                    let mut w = writer_clone.lock().await;
                    let _ = write_mcp_message(&mut *w, &reply, framing).await;
                }
            });
        }

        while join_set.join_next().await.is_some() {}
        self.lsp_pool.shutdown_all().await;
        Ok(())
    }

    pub async fn handle_message(&self, msg: Value) -> Option<Value> {
        let has_id = msg.get("id").is_some();
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            if has_id {
                return Some(jsonrpc_error(id, -32600, "Invalid Request: missing method"));
            }
            return None;
        };

        if !has_id {
            return None;
        }

        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => {
                let requested = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let negotiated = if SUPPORTED_VERSIONS.contains(&requested) {
                    requested
                } else {
                    DEFAULT_PROTOCOL_VERSION
                };
                Some(jsonrpc_ok(
                    id,
                    json!({
                        "protocolVersion": negotiated,
                        "capabilities": {
                            "tools": {}
                        },
                        "serverInfo": {
                            "name": "agy-intel",
                            "version": env!("CARGO_PKG_VERSION")
                        }
                    }),
                ))
            }
            "ping" => Some(jsonrpc_ok(id, json!({}))),
            "prompts/list" => Some(jsonrpc_ok(id, json!({ "prompts": [] }))),
            "resources/list" => Some(jsonrpc_ok(id, json!({ "resources": [] }))),
            "resources/templates/list" => Some(jsonrpc_ok(id, json!({ "resourceTemplates": [] }))),
            "tools/list" => Some(jsonrpc_ok(id, json!({ "tools": tool_definitions() }))),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if name.is_empty() {
                    return Some(jsonrpc_error(id, -32602, "Missing tool name"));
                }
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match self.dispatch_tool(name, &args).await {
                    Ok((text, is_error)) => Some(jsonrpc_ok(
                        id,
                        json!({
                            "content": [
                                { "type": "text", "text": text }
                            ],
                            "isError": is_error
                        }),
                    )),
                    Err(unknown_msg) => Some(jsonrpc_error(id, -32602, &unknown_msg)),
                }
            }
            other => Some(jsonrpc_error(
                id,
                -32601,
                &format!("Method not found: {other}"),
            )),
        }
    }

    async fn dispatch_tool(&self, name: &str, args: &Value) -> Result<(String, bool), String> {
        let max_chars = args
            .get("maxChars")
            .and_then(Value::as_u64)
            .map(|n| n as usize);

        match name {
            "batch_search" => {
                let (raw, is_err) = match execute_batch_search(args).await {
                    Ok(s) => (s, false),
                    Err(e) => (format!("batch_search error: {e}"), true),
                };
                Ok((enforce_budget(raw, max_chars, "batch_search"), is_err))
            }
            "read_slices" => {
                let owned = args.clone();
                let res = tokio::task::spawn_blocking(move || execute_read_slices(&owned))
                    .await
                    .map_err(|e| format!("read_slices worker failed: {e}"))?;
                let (raw, is_err) = match res {
                    Ok(s) => (s, false),
                    Err(e) => (format!("read_slices error: {e}"), true),
                };
                Ok((enforce_budget(raw, max_chars, "read_slices"), is_err))
            }
            "apply_edits" => {
                let (raw, is_err) =
                    match execute_apply_edits_with_lsp(args, Some(&self.lsp_pool)).await {
                        Ok(s) => (s, false),
                        Err(e) => (format!("apply_edits error: {e}"), true),
                    };
                Ok((enforce_budget(raw, max_chars, "apply_edits"), is_err))
            }
            "run_checks" => {
                let (raw, is_err) = match execute_run_checks(args).await {
                    Ok(s) => (s, false),
                    Err(e) => (format!("run_checks error: {e}"), true),
                };
                Ok((enforce_budget(raw, max_chars, "run_checks"), is_err))
            }
            "ast_symbols" => {
                let owned = args.clone();
                let res = tokio::task::spawn_blocking(move || execute_ast_symbols(&owned))
                    .await
                    .map_err(|e| format!("ast_symbols worker failed: {e}"))?;
                let (raw, is_err) = match res {
                    Ok(s) => (s, false),
                    Err(e) => (format!("ast_symbols error: {e}"), true),
                };
                Ok((enforce_budget(raw, max_chars, "ast_symbols"), is_err))
            }
            "ast_query" => {
                let owned = args.clone();
                let res = tokio::task::spawn_blocking(move || execute_ast_query(&owned))
                    .await
                    .map_err(|e| format!("ast_query worker failed: {e}"))?;
                let (raw, is_err) = match res {
                    Ok(s) => (s, false),
                    Err(e) => (format!("ast_query error: {e}"), true),
                };
                Ok((enforce_budget(raw, max_chars, "ast_query"), is_err))
            }
            "lsp_query" => {
                let (raw, is_err) = match self.execute_lsp_query(args).await {
                    Ok(s) => (s, false),
                    Err(e) => (format!("lsp_query error: {e}"), true),
                };
                Ok((enforce_budget(raw, max_chars, "lsp_query"), is_err))
            }
            "intel_status" => {
                let shutdown = args
                    .get("shutdownLsp")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let refresh = args
                    .get("refresh")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let report = render_intel_status(&self.lsp_pool, shutdown, refresh).await;
                Ok((enforce_budget(report, max_chars, "intel_status"), false))
            }
            other => Err(format!("Unknown tool: {other}")),
        }
    }

    async fn execute_lsp_query(&self, args: &Value) -> Result<String, String> {
        let cwd = args.get("cwd").and_then(Value::as_str);
        let timeout_sec = args.get("timeoutSec").and_then(Value::as_u64);
        let req_val = args
            .get("requests")
            .ok_or_else(|| "missing required field 'requests'".to_string())?;

        let items: Vec<LspQueryItem> = if let Some(json_str) = req_val.as_str() {
            serde_json::from_str(json_str)
                .map_err(|e| format!("failed to parse stringified 'requests' JSON array: {e}"))?
        } else {
            serde_json::from_value(req_val.clone())
                .map_err(|e| format!("invalid 'requests' array: {e}"))?
        };

        self.lsp_pool.execute_batch(cwd, &items, timeout_sec).await
    }
}

fn execute_ast_symbols(args: &Value) -> Result<String, String> {
    let cwd = args.get("cwd").and_then(Value::as_str);
    let base_cwd = resolve_cwd(cwd)?;
    let paths = parse_string_list(args.get("paths"))
        .ok_or_else(|| "missing required non-empty 'paths' array".to_string())?;
    if paths.is_empty() {
        return Err("'paths' must contain at least 1 file".to_string());
    }
    if paths.len() > 40 {
        return Err("'paths' accepts at most 40 files per call".to_string());
    }

    let opts = SymbolOptions {
        kinds: parse_string_list(args.get("kinds")).unwrap_or_default(),
        include_signatures: args
            .get("includeSignatures")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        include_imports: args
            .get("includeImports")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        include_errors: args
            .get("includeErrors")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    };

    let mut results = Vec::with_capacity(paths.len());
    for raw_p in &paths {
        match resolve_path(Some(&base_cwd.to_string_lossy()), raw_p) {
            Ok(resolved) => {
                let res = extract_file_symbols(&resolved, &opts);
                results.push((resolved, res));
            }
            Err(err) => {
                results.push((std::path::PathBuf::from(raw_p), Err(err)));
            }
        }
    }

    Ok(format_outlines(&base_cwd, &results, &opts))
}

fn execute_ast_query(args: &Value) -> Result<String, String> {
    let cwd = args.get("cwd").and_then(Value::as_str);
    let base_cwd = resolve_cwd(cwd)?;
    let raw_mode = args
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing required 'mode'".to_string())?;
    let mode = AstQueryMode::parse(raw_mode)?;

    let language = match args.get("language").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => Some(
            LangId::from_name(raw)
                .ok_or_else(|| format!("unsupported language '{raw}'; supported: rust, typescript, tsx, javascript, python, java, c, cpp, go, dart"))?,
        ),
        _ => None,
    };

    let params = AstQueryParams {
        base_cwd,
        mode,
        symbols: parse_string_list(args.get("symbols")).unwrap_or_default(),
        paths: parse_string_list(args.get("paths")),
        language,
        query: args
            .get("query")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        max_results: args
            .get("maxResults")
            .and_then(Value::as_u64)
            .map(|n| n as usize),
    };

    run_ast_query(&params)
}

fn parse_string_list(val: Option<&Value>) -> Option<Vec<String>> {
    let v = val?;
    if let Some(arr) = v.as_array() {
        let items: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        return Some(items);
    }
    if let Some(single) = v.as_str() {
        let trimmed = single.trim();
        if trimmed.starts_with('[') {
            if let Ok(parsed) = serde_json::from_str::<Vec<String>>(trimmed) {
                return Some(parsed);
            }
        }
        if !trimmed.is_empty() {
            return Some(vec![trimmed.to_string()]);
        }
    }
    None
}

pub async fn render_intel_status(
    pool: &LspPool,
    shutdown_lsp: bool,
    force_refresh: bool,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "== agy-intel v{} (All-in-One: 8 MCP tools + native SessionStart hook) ==",
        env!("CARGO_PKG_VERSION")
    );

    if shutdown_lsp {
        let closed = pool.shutdown_all().await;
        let _ = writeln!(out, "Action: shut down {closed} active LSP session(s).");
    }

    let langs: Vec<String> = LangId::ALL
        .iter()
        .map(|l| format!("{}(ABI {})", l.as_str(), l.abi_version()))
        .collect();
    let _ = writeln!(
        out,
        "\nTree-sitter AST Grammars ({} compiled, offline-ready):\n  {}",
        LangId::ALL.len(),
        langs.join(", ")
    );

    let _ = writeln!(out, "\nLocal LSP Servers:");
    for family in LspFamily::ALL {
        match probe_lsp_family(*family, force_refresh).await {
            LspAvailability::Available(spec) => {
                let args_disp = if spec.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", spec.args.join(" "))
                };
                let _ = writeln!(
                    out,
                    "  [OK]      {:22} -> {}{} ({})",
                    family.as_str(),
                    spec.program.display(),
                    args_disp,
                    spec.version_line
                );
            }
            LspAvailability::Missing {
                reason,
                install_hint,
            } => {
                let _ = writeln!(
                    out,
                    "  [MISSING] {:22} -> {} | install: `{}`",
                    family.as_str(),
                    reason,
                    install_hint
                );
            }
        }
    }

    let active = pool.active_sessions_info().await;
    let (idle_ttl_secs, max_sessions) = pool.limits();
    let ttl_disp = idle_ttl_secs
        .map(|s| format!("{s}s"))
        .unwrap_or_else(|| "disabled".to_string());
    let _ = writeln!(
        out,
        "\nWarm LSP Sessions ({}, idle_ttl={ttl_disp}, max_sessions={max_sessions}):",
        active.len()
    );
    if active.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        for s in active {
            let _ = writeln!(
                out,
                "  {} @ {} (uptime={}s, idle={}s, diag_files={}, {})",
                s.family,
                s.root_dir.display(),
                s.uptime_secs,
                s.idle_secs,
                s.cached_diag_files,
                s.server_version
            );
        }
    }

    let (spill_count, spill_bytes, spill_path) = spill_stats();
    let _ = writeln!(
        out,
        "\nSpill Cache: {} file(s), {:.1} KiB ({})",
        spill_count,
        spill_bytes as f64 / 1024.0,
        spill_path.display()
    );

    out
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "batch_search",
            "description": "Run 1-20 concurrent code, path, and read-only git queries in-process via native Rust ripgrep (text, regex, glob, fuzzy, git). Skips lockfiles and *.min.*/*.map unless targeted by path/glob.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": {
                        "type": "string",
                        "description": "Absolute project/workspace directory."
                    },
                    "queries": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 20,
                        "items": {
                            "type": "object",
                            "properties": {
                                "type": {
                                    "type": "string",
                                    "enum": ["text", "regex", "glob", "fuzzy", "git"]
                                },
                                "pattern": { "type": "string" },
                                "path": { "type": "string" },
                                "glob": { "type": "string" },
                                "fileType": { "type": "string" },
                                "multiline": { "type": "boolean" },
                                "outputMode": {
                                    "type": "string",
                                    "enum": ["content", "files_with_matches", "count"]
                                },
                                "sortBy": {
                                    "type": "string",
                                    "enum": ["path", "mtime"]
                                },
                                "caseSensitive": { "type": "boolean" },
                                "contextLines": { "type": "integer", "minimum": 0, "maximum": 10 },
                                "maxResults": { "type": "integer", "minimum": 1, "maximum": 200 },
                                "includeIgnored": {
                                    "type": "boolean",
                                    "description": "If true, also search files ignored by .gitignore (still skips .git and heavy build dirs unless targeted via path)."
                                }
                            },
                            "required": ["type", "pattern"]
                        }
                    },
                    "maxChars": { "type": "integer", "minimum": 1000, "maximum": 8800 }
                },
                "required": ["queries"]
            }
        }),
        json!({
            "name": "read_slices",
            "description": "Read targeted numbered line ranges ('path:10-40,80-110') and/or full Tree-sitter AST symbol bodies ('path::fn_name,Type.method') across up to 30 targets in one call.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string" },
                    "lineRanges": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 30,
                        "description": "Entries formatted as 'path:start-end[,start2-end2]'."
                    },
                    "symbols": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": 30,
                        "description": "Entries formatted as 'path::sym1[,Type.method]'."
                    },
                    "maxChars": { "type": "integer", "minimum": 1000, "maximum": 8800 }
                }
            }
        }),
        json!({
            "name": "apply_edits",
            "description": "Apply atomic or bestEffort multi-file, multi-hunk edits or file creations within workspace cwd, preserving CRLF and UTF-8 BOM, with optional inline verify command. Pass 'edits' as a compact JSON-encoded array string (<=8 KB): '[{\"path\":\"a.rs\",\"hunks\":[{\"target\":\"old\",\"replacement\":\"new\"}]}]'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string", "description": "Absolute workspace root (writes stay inside cwd)." },
                    "edits": {
                        "type": "string",
                        "description": "JSON-encoded array of { path, hunks?: [{ target, replacement, startLine?, endLine?, replaceAll? }], create?: string, overwrite?: boolean }."
                    },
                    "dryRun": { "type": "boolean" },
                    "bestEffort": { "type": "boolean" },
                    "diff": { "type": "boolean" },
                    "verify": { "type": "string", "description": "Optional post-edit shell command (<=60s)." },
                    "verifyTimeoutSec": { "type": "integer", "minimum": 5, "maximum": 60 },
                    "verifyOutputMode": { "type": "string", "enum": ["full", "compact"] },
                    "maxChars": { "type": "integer", "minimum": 1000, "maximum": 8800 }
                },
                "required": ["edits"]
            }
        }),
        json!({
            "name": "run_checks",
            "description": "Run 1-12 independent build, lint, or test commands concurrently. Pass outputMode='full' whenever verifying '0 Warning'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string" },
                    "commands": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 12,
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string" },
                                "command": { "type": "string" },
                                "cwd": { "type": "string" },
                                "timeoutSec": { "type": "integer", "minimum": 5, "maximum": 120 }
                            },
                            "required": ["command"]
                        }
                    },
                    "concurrency": { "type": "integer", "minimum": 1, "maximum": 8 },
                    "timeoutSec": { "type": "integer", "minimum": 5, "maximum": 120 },
                    "outputMode": { "type": "string", "enum": ["compact", "full"] },
                    "failFast": { "type": "boolean" },
                    "maxChars": { "type": "integer", "minimum": 1000, "maximum": 8800 }
                },
                "required": ["commands"]
            }
        }),
        json!({
            "name": "ast_symbols",
            "description": "Extract accurate Tree-sitter AST symbol trees, declaration signatures, imports, and syntax errors across 1-40 files (Rust, TypeScript, TSX, JavaScript, Python, Java, C, C++, Go, Dart). Prefer over regex outliners on macro/generic/nested code.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": {
                        "type": "string",
                        "description": "Absolute workspace/project directory."
                    },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "maxItems": 40,
                        "description": "File paths (relative to cwd or absolute)."
                    },
                    "kinds": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional symbol kind filter: fn, method, ctor, struct, class, interface, trait, impl, enum, type, mod, const, macro."
                    },
                    "includeSignatures": {
                        "type": "boolean",
                        "description": "Include declaration headers (default true)."
                    },
                    "includeImports": {
                        "type": "boolean",
                        "description": "Include top-level use/import/#include lines (default false)."
                    },
                    "includeErrors": {
                        "type": "boolean",
                        "description": "Report Tree-sitter syntax ERROR/MISSING nodes with line:col (default true)."
                    },
                    "maxChars": {
                        "type": "integer",
                        "minimum": 1000,
                        "maximum": 8800,
                        "description": "Max UTF-8 output bytes before spilling to disk (default 8200)."
                    }
                },
                "required": ["paths"]
            }
        }),
        json!({
            "name": "ast_query",
            "description": "Run structural Tree-sitter AST queries across a project or file list: find symbol definitions, non-comment/non-string references with enclosing symbol scope, call sites (caller -> callee), module imports, or custom Tree-sitter S-expression captures.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": {
                        "type": "string",
                        "description": "Absolute project directory to scan."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["definitions", "references", "calls", "imports", "tree_sitter_query"],
                        "description": "AST query mode."
                    },
                    "symbols": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Target symbol names (supports * wildcard in definitions; substring filter in imports)."
                    },
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional subset of files or directories (relative to cwd or absolute)."
                    },
                    "language": {
                        "type": "string",
                        "enum": ["rust", "typescript", "tsx", "javascript", "python", "java", "c", "cpp", "go", "dart"],
                        "description": "Optional language filter (required for tree_sitter_query if paths span multiple languages)."
                    },
                    "query": {
                        "type": "string",
                        "description": "Tree-sitter S-expression query string with @captures (for mode='tree_sitter_query')."
                    },
                    "maxResults": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "description": "Maximum matches returned (default 80)."
                    },
                    "maxChars": {
                        "type": "integer",
                        "minimum": 1000,
                        "maximum": 8800
                    }
                },
                "required": ["mode"]
            }
        }),
        json!({
            "name": "lsp_query",
            "description": "Execute 1-15 parallel semantic queries against persistent live Language Servers (rust-analyzer, dart language-server, typescript-language-server/vtsls, basedpyright/pyright/pylsp, clangd, gopls, jdtls) with idle auto-reaping and rename_preview. Lines/columns are 1-based; passing 'symbol' resolves the exact UTF-16 column automatically.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": {
                        "type": "string",
                        "description": "Absolute project directory."
                    },
                    "requests": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 15,
                        "items": {
                            "type": "object",
                            "properties": {
                                "op": {
                                    "type": "string",
                                    "enum": [
                                        "definition",
                                        "references",
                                        "hover",
                                        "type_definition",
                                        "implementation",
                                        "diagnostics",
                                        "document_symbols",
                                        "workspace_symbols",
                                        "incoming_calls",
                                        "outgoing_calls",
                                        "rename_preview"
                                    ]
                                },
                                "file": {
                                    "type": "string",
                                    "description": "Target file path (required except workspace_symbols)."
                                },
                                "line": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "description": "1-based line number."
                                },
                                "column": {
                                    "type": "integer",
                                    "minimum": 1,
                                    "description": "Optional 1-based column (auto-resolved when symbol is set)."
                                },
                                "symbol": {
                                    "type": "string",
                                    "description": "Identifier name to locate on line/file, or query string for workspace_symbols."
                                },
                                "newName": {
                                    "type": "string",
                                    "description": "New identifier name for op='rename_preview' (read-only preview; never modifies disk)."
                                },
                                "language": {
                                    "type": "string",
                                    "description": "Optional language hint (e.g. rust, dart, typescript, python, cpp, go, java)."
                                }
                            },
                            "required": ["op"]
                        }
                    },
                    "timeoutSec": {
                        "type": "integer",
                        "minimum": 5,
                        "maximum": 60,
                        "description": "Per-request LSP timeout in seconds (default 25)."
                    },
                    "maxChars": {
                        "type": "integer",
                        "minimum": 1000,
                        "maximum": 8800
                    }
                },
                "required": ["requests"]
            }
        }),
        json!({
            "name": "intel_status",
            "description": "Inspect compiled Tree-sitter AST grammars, verified local LSP server binaries, warm LSP sessions, and spill cache stats, or shut down warm LSP sessions to free RAM.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "shutdownLsp": {
                        "type": "boolean",
                        "description": "If true, cleanly shuts down all warm background LSP sessions."
                    },
                    "refresh": {
                        "type": "boolean",
                        "description": "Re-probe local LSP executables on PATH (default true)."
                    }
                }
            }
        }),
    ]
}
