use std::collections::HashMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall, Diagnostic,
    DiagnosticSeverity, DocumentSymbol, DocumentSymbolResponse, GotoDefinitionResponse, Hover,
    HoverContents, Location, MarkedString, SymbolInformation, WorkspaceSymbolResponse,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tree_sitter::Node;

use crate::ast::languages::LangId;
use crate::ast::query::is_identifier_kind;
use crate::ast::symbols::{collapse_single_line, node_text, parse_source};
use crate::lsp::client::LspClient;
use crate::lsp::registry::{probe_lsp_family, LspAvailability, LspFamily};
use crate::lsp::root::find_project_root;
use crate::util::paths::{
    display_relative, lsp_uri_to_path, one_based_col_to_utf16, resolve_cwd, resolve_path,
    utf16_col_to_one_based_char, utf8_byte_to_utf16_col,
};

#[derive(Debug, Clone, Deserialize)]
pub struct LspQueryItem {
    pub op: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub symbol: Option<String>,
    pub language: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WarmSessionInfo {
    pub family: &'static str,
    pub root_dir: PathBuf,
    pub uptime_secs: u64,
    pub cached_diag_files: usize,
    pub server_version: String,
}

pub struct LspPool {
    sessions: Mutex<HashMap<(LspFamily, PathBuf), Arc<LspClient>>>,
}

impl Default for LspPool {
    fn default() -> Self {
        Self::new()
    }
}

impl LspPool {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    pub async fn active_sessions_info(&self) -> Vec<WarmSessionInfo> {
        let guard = self.sessions.lock().await;
        let mut list = Vec::new();
        for ((family, root), client) in guard.iter() {
            if !client.is_alive() {
                continue;
            }
            list.push(WarmSessionInfo {
                family: family.as_str(),
                root_dir: root.clone(),
                uptime_secs: client.started_at.elapsed().as_secs(),
                cached_diag_files: client.cached_diag_file_count().await,
                server_version: client.server_version.clone(),
            });
        }
        list.sort_by(|a, b| a.family.cmp(b.family).then_with(|| a.root_dir.cmp(&b.root_dir)));
        list
    }

    pub async fn shutdown_all(&self) -> usize {
        let drained: Vec<Arc<LspClient>> = {
            let mut guard = self.sessions.lock().await;
            guard.drain().map(|(_, c)| c).collect()
        };
        let count = drained.len();
        for client in drained {
            client.shutdown().await;
        }
        count
    }

    async fn get_or_start(
        &self,
        family: LspFamily,
        root_dir: PathBuf,
        timeout: Duration,
    ) -> Result<(Arc<LspClient>, bool), String> {
        {
            let mut guard = self.sessions.lock().await;
            let key = (family, root_dir.clone());
            if let Some(existing) = guard.get(&key) {
                if existing.is_alive() {
                    return Ok((Arc::clone(existing), false));
                }
                guard.remove(&key);
            }
        }

        let cmd_spec = match probe_lsp_family(family, false).await {
            LspAvailability::Available(spec) => spec,
            LspAvailability::Missing {
                reason,
                install_hint,
            } => {
                return Err(format!(
                    "LSP server for {} is unavailable: {reason}. Install command: `{install_hint}` (or set ${})",
                    family.as_str(),
                    family.env_override_key()
                ));
            }
        };

        let client =
            LspClient::spawn_and_initialize(family, &cmd_spec, root_dir.clone(), timeout).await?;

        let mut guard = self.sessions.lock().await;
        let key = (family, root_dir);
        if let Some(raced) = guard.get(&key) {
            if raced.is_alive() {
                client.shutdown().await;
                return Ok((Arc::clone(raced), false));
            }
        }
        guard.insert(key, Arc::clone(&client));
        Ok((client, true))
    }

    pub async fn execute_batch(
        &self,
        cwd: Option<&str>,
        requests: &[LspQueryItem],
        timeout_sec: Option<u64>,
    ) -> Result<String, String> {
        if requests.is_empty() {
            return Err("lsp_query requires at least 1 item in 'requests'".to_string());
        }
        if requests.len() > 15 {
            return Err("lsp_query supports at most 15 items per call".to_string());
        }

        let base_cwd = resolve_cwd(cwd)?;
        let timeout = Duration::from_secs(timeout_sec.unwrap_or(25).clamp(5, 60));

        let mut out = String::new();
        for (idx, item) in requests.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            let header_label = format_request_header(idx + 1, item);
            match self.execute_single(&base_cwd, item, timeout).await {
                Ok(body) => {
                    let _ = writeln!(out, "== {header_label} ==\n{body}");
                }
                Err(err) => {
                    let _ = writeln!(out, "== {header_label} [ERROR] ==\n  {err}");
                }
            }
        }
        Ok(out)
    }

    async fn execute_single(
        &self,
        base_cwd: &Path,
        item: &LspQueryItem,
        timeout: Duration,
    ) -> Result<String, String> {
        let op = item.op.trim().to_ascii_lowercase();

        if op == "workspace_symbols" {
            let query_str = item
                .symbol
                .as_deref()
                .unwrap_or("")
                .trim();
            if query_str.is_empty() {
                return Err("op 'workspace_symbols' requires non-empty 'symbol' query".to_string());
            }
            let lang = resolve_workspace_lang(base_cwd, item)?;
            let family = LspFamily::from_lang(lang);
            let anchor = item
                .file
                .as_deref()
                .and_then(|f| resolve_path(Some(&base_cwd.to_string_lossy()), f).ok())
                .unwrap_or_else(|| base_cwd.to_path_buf());
            let root = find_project_root(&anchor, family, Some(base_cwd));
            let (client, freshly_started) = self.get_or_start(family, root.clone(), timeout).await?;
            if freshly_started {
                client
                    .wait_for_indexing(timeout.min(Duration::from_secs(6)))
                    .await;
            }
            let val = client
                .request("workspace/symbol", json!({ "query": query_str }), timeout)
                .await?;
            return Ok(format_workspace_symbols(&root, val));
        }

        let raw_file = item
            .file
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("op '{op}' requires 'file'"))?;
        let file_path = resolve_path(Some(&base_cwd.to_string_lossy()), raw_file)?;
        if !file_path.is_file() {
            return Err(format!("file does not exist: {}", file_path.display()));
        }

        let lang = item
            .language
            .as_deref()
            .and_then(LangId::from_name)
            .or_else(|| LangId::from_extension(&file_path))
            .ok_or_else(|| {
                format!(
                    "could not infer language from '{}'; pass 'language'",
                    file_path.display()
                )
            })?;
        let family = LspFamily::from_lang(lang);
        let root = find_project_root(&file_path, family, Some(base_cwd));
        let (client, freshly_started) = self.get_or_start(family, root.clone(), timeout).await?;

        if op == "diagnostics" {
            let diags = client
                .fetch_file_diagnostics(&file_path, lang, timeout)
                .await?;
            return Ok(format_diagnostics(&root, &file_path, &diags));
        }

        let (uri, text) = client.sync_document(&file_path, lang).await?;
        if freshly_started {
            client
                .wait_for_indexing(timeout.min(Duration::from_secs(6)))
                .await;
        }

        if op == "document_symbols" {
            let val = client
                .request(
                    "textDocument/documentSymbol",
                    json!({ "textDocument": { "uri": uri.as_str() } }),
                    timeout,
                )
                .await?;
            return Ok(format_document_symbols(&file_path, &root, val));
        }

        let (line0, utf16_col) = resolve_lsp_position(
            lang,
            &text,
            item.line,
            item.column,
            item.symbol.as_deref(),
        )?;

        let td_pos = json!({
            "textDocument": { "uri": uri.as_str() },
            "position": { "line": line0, "character": utf16_col }
        });

        match op.as_str() {
            "definition" => {
                let val = client
                    .request("textDocument/definition", td_pos, timeout)
                    .await?;
                Ok(format_goto_response(&root, val))
            }
            "type_definition" => {
                let val = client
                    .request("textDocument/typeDefinition", td_pos, timeout)
                    .await?;
                Ok(format_goto_response(&root, val))
            }
            "implementation" => {
                let val = client
                    .request("textDocument/implementation", td_pos, timeout)
                    .await?;
                Ok(format_goto_response(&root, val))
            }
            "references" => {
                let val = client
                    .request(
                        "textDocument/references",
                        json!({
                            "textDocument": { "uri": uri.as_str() },
                            "position": { "line": line0, "character": utf16_col },
                            "context": { "includeDeclaration": true }
                        }),
                        timeout,
                    )
                    .await?;
                let locs: Vec<Location> =
                    serde_json::from_value(val).unwrap_or_default();
                Ok(format_locations(&root, &locs))
            }
            "hover" => {
                let val = client.request("textDocument/hover", td_pos, timeout).await?;
                Ok(format_hover(val))
            }
            "incoming_calls" | "outgoing_calls" => {
                let prep = client
                    .request("textDocument/prepareCallHierarchy", td_pos, timeout)
                    .await?;
                let items: Vec<CallHierarchyItem> =
                    serde_json::from_value(prep).unwrap_or_default();
                let Some(first) = items.into_iter().next() else {
                    return Ok("  (no call hierarchy item at target position)".to_string());
                };
                if op == "incoming_calls" {
                    let raw = client
                        .request(
                            "callHierarchy/incomingCalls",
                            json!({ "item": first }),
                            timeout,
                        )
                        .await?;
                    let calls: Vec<CallHierarchyIncomingCall> =
                        serde_json::from_value(raw).unwrap_or_default();
                    Ok(format_incoming_calls(&root, &calls))
                } else {
                    let raw = client
                        .request(
                            "callHierarchy/outgoingCalls",
                            json!({ "item": first }),
                            timeout,
                        )
                        .await?;
                    let calls: Vec<CallHierarchyOutgoingCall> =
                        serde_json::from_value(raw).unwrap_or_default();
                    Ok(format_outgoing_calls(&root, &calls))
                }
            }
            other => Err(format!(
                "unsupported lsp_query op '{other}'; expected one of: definition, references, hover, type_definition, implementation, diagnostics, document_symbols, workspace_symbols, incoming_calls, outgoing_calls"
            )),
        }
    }
}

fn resolve_workspace_lang(base_cwd: &Path, item: &LspQueryItem) -> Result<LangId, String> {
    if let Some(raw_lang) = item.language.as_deref() {
        if let Some(lang) = LangId::from_name(raw_lang) {
            return Ok(lang);
        }
    }
    if let Some(raw_file) = item.file.as_deref() {
        if let Some(lang) = LangId::from_extension(Path::new(raw_file)) {
            return Ok(lang);
        }
    }
    if base_cwd.join("Cargo.toml").is_file() {
        return Ok(LangId::Rust);
    }
    if base_cwd.join("pubspec.yaml").is_file() {
        return Ok(LangId::Dart);
    }
    if base_cwd.join("tsconfig.json").is_file() || base_cwd.join("package.json").is_file() {
        return Ok(LangId::TypeScript);
    }
    if base_cwd.join("pyproject.toml").is_file() {
        return Ok(LangId::Python);
    }
    if base_cwd.join("go.mod").is_file() {
        return Ok(LangId::Go);
    }
    Err("workspace_symbols requires 'language' (or 'file' / recognizable project root)".to_string())
}

pub fn resolve_lsp_position(
    lang: LangId,
    source: &str,
    line_1based: Option<u32>,
    col_1based: Option<u32>,
    symbol: Option<&str>,
) -> Result<(u32, u32), String> {
    let lines: Vec<&str> = source.lines().collect();
    if lines.is_empty() {
        return Ok((0, 0));
    }

    let sym_trimmed = symbol.map(str::trim).filter(|s| !s.is_empty());

    if let Some(line1) = line_1based {
        let line0 = line1.saturating_sub(1) as usize;
        if line0 >= lines.len() {
            return Err(format!(
                "line {line1} out of range (file has {} lines)",
                lines.len()
            ));
        }
        let line_text = lines[line0];
        if let Some(sym) = sym_trimmed {
            if let Some(byte_idx) = find_word_boundary_match(line_text, sym) {
                return Ok((line0 as u32, utf8_byte_to_utf16_col(line_text, byte_idx)));
            }
        }
        if let Some(col1) = col_1based {
            return Ok((line0 as u32, one_based_col_to_utf16(line_text, col1)));
        }
        if let Some(sym) = sym_trimmed {
            return Err(format!("symbol '{sym}' not found on line {line1}"));
        }
        let first_non_ws = line_text
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(0);
        return Ok((line0 as u32, utf8_byte_to_utf16_col(line_text, first_non_ws)));
    }

    if let Some(sym) = sym_trimmed {
        if let Ok(tree) = parse_source(lang, source) {
            if let Some((row, byte_col)) = find_ast_identifier_pos(tree.root_node(), source, sym) {
                let line_text = lines.get(row).copied().unwrap_or("");
                return Ok((row as u32, utf8_byte_to_utf16_col(line_text, byte_col)));
            }
        }
        for (idx, line_text) in lines.iter().enumerate() {
            if let Some(byte_idx) = find_word_boundary_match(line_text, sym) {
                return Ok((idx as u32, utf8_byte_to_utf16_col(line_text, byte_idx)));
            }
        }
        return Err(format!("symbol '{sym}' not found in file"));
    }

    Err("position requires 'line' (1-based) and/or 'symbol'".to_string())
}

fn find_ast_identifier_pos(node: Node, source: &str, target: &str) -> Option<(usize, usize)> {
    if node.is_named()
        && node.named_child_count() == 0
        && is_identifier_kind(node.kind())
        && node_text(node, source) == target
    {
        let p = node.start_position();
        return Some((p.row, p.column));
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some(found) = find_ast_identifier_pos(child, source, target) {
            return Some(found);
        }
    }
    None
}

fn find_word_boundary_match(line: &str, sym: &str) -> Option<usize> {
    let mut search_from = 0usize;
    while let Some(rel_idx) = line[search_from..].find(sym) {
        let start = search_from + rel_idx;
        let end = start + sym.len();
        let before_ok = line[..start]
            .chars()
            .next_back()
            .map(|c| !is_ident_char(c))
            .unwrap_or(true);
        let after_ok = line[end..]
            .chars()
            .next()
            .map(|c| !is_ident_char(c))
            .unwrap_or(true);
        if before_ok && after_ok {
            return Some(start);
        }
        search_from = start + sym.chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

fn format_request_header(index: usize, item: &LspQueryItem) -> String {
    let mut parts = vec![format!("#{index} {}", item.op.trim())];
    if let Some(f) = item.file.as_deref() {
        parts.push(f.to_string());
    }
    if let Some(l) = item.line {
        if let Some(c) = item.column {
            parts.push(format!("L{l}:C{c}"));
        } else {
            parts.push(format!("L{l}"));
        }
    }
    if let Some(s) = item.symbol.as_deref() {
        if !s.trim().is_empty() {
            parts.push(format!("sym='{}'", s.trim()));
        }
    }
    parts.join(" ")
}

fn format_goto_response(root: &Path, val: Value) -> String {
    if val.is_null() {
        return "  (no definition/target found)".to_string();
    }
    let Ok(parsed) = serde_json::from_value::<GotoDefinitionResponse>(val) else {
        return "  (unexpected LSP location payload)".to_string();
    };
    match parsed {
        GotoDefinitionResponse::Scalar(loc) => format_locations(root, &[loc]),
        GotoDefinitionResponse::Array(locs) => format_locations(root, &locs),
        GotoDefinitionResponse::Link(links) => {
            if links.is_empty() {
                return "  (no definition/target found)".to_string();
            }
            let locs: Vec<Location> = links
                .into_iter()
                .map(|l| Location {
                    uri: l.target_uri,
                    range: l.target_selection_range,
                })
                .collect();
            format_locations(root, &locs)
        }
    }
}

fn format_locations(root: &Path, locs: &[Location]) -> String {
    if locs.is_empty() {
        return "  (0 locations)".to_string();
    }
    let mut file_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();
    let mut out = String::new();
    for (idx, loc) in locs.iter().take(80).enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let line0 = loc.range.start.line as usize;
        let line1 = line0 + 1;
        if let Some(path) = lsp_uri_to_path(&loc.uri) {
            let rel = display_relative(root, &path);
            let lines = file_cache.entry(path.clone()).or_insert_with(|| {
                std::fs::read_to_string(&path)
                    .map(|s| s.lines().map(ToOwned::to_owned).collect())
                    .unwrap_or_default()
            });
            let line_str = lines.get(line0).map(String::as_str).unwrap_or("");
            let col1 = utf16_col_to_one_based_char(line_str, loc.range.start.character);
            let snippet = collapse_single_line(line_str.trim(), 120);
            let _ = write!(out, "  {rel}:L{line1}:C{col1}  {snippet}");
        } else {
            let _ = write!(
                out,
                "  {}:L{line1}:C{}",
                loc.uri.as_str(),
                loc.range.start.character + 1
            );
        }
    }
    if locs.len() > 80 {
        let _ = write!(out, "\n  ... (+{} more locations)", locs.len() - 80);
    }
    out
}

fn format_hover(val: Value) -> String {
    if val.is_null() {
        return "  (no hover info)".to_string();
    }
    let Ok(hover) = serde_json::from_value::<Hover>(val) else {
        return "  (unrecognized hover response)".to_string();
    };
    let raw = match hover.contents {
        HoverContents::Scalar(ms) => marked_to_string(ms),
        HoverContents::Array(arr) => arr
            .into_iter()
            .map(marked_to_string)
            .collect::<Vec<_>>()
            .join("\n"),
        HoverContents::Markup(mc) => mc.value,
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "  (empty hover)".to_string();
    }
    trimmed
        .lines()
        .take(30)
        .map(|l| format!("  {l}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn marked_to_string(ms: MarkedString) -> String {
    match ms {
        MarkedString::String(s) => s,
        MarkedString::LanguageString(ls) => format!("```{}\n{}\n```", ls.language, ls.value),
    }
}

fn format_diagnostics(root: &Path, file: &Path, diags: &[Diagnostic]) -> String {
    let rel = display_relative(root, file);
    if diags.is_empty() {
        return format!("  {rel}: 0 diagnostics (clean)");
    }
    let mut out = String::new();
    for (idx, d) in diags.iter().take(60).enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let sev = match d.severity {
            Some(DiagnosticSeverity::ERROR) => "ERROR",
            Some(DiagnosticSeverity::WARNING) => "WARN",
            Some(DiagnosticSeverity::INFORMATION) => "INFO",
            Some(DiagnosticSeverity::HINT) => "HINT",
            _ => "DIAG",
        };
        let code = d
            .code
            .as_ref()
            .map(|c| match c {
                lsp_types::NumberOrString::Number(n) => format!(" [{n}]"),
                lsp_types::NumberOrString::String(s) => format!(" [{s}]"),
            })
            .unwrap_or_default();
        let line1 = d.range.start.line + 1;
        let col1 = d.range.start.character + 1;
        let msg = collapse_single_line(&d.message, 200);
        let _ = write!(out, "  {rel}:L{line1}:C{col1} {sev}{code}: {msg}");
    }
    if diags.len() > 60 {
        let _ = write!(out, "\n  ... (+{} more diagnostics)", diags.len() - 60);
    }
    out
}

fn format_document_symbols(file: &Path, root: &Path, val: Value) -> String {
    if val.is_null() {
        return "  (no document symbols)".to_string();
    }
    let rel = display_relative(root, file);
    let Ok(resp) = serde_json::from_value::<DocumentSymbolResponse>(val) else {
        return "  (unrecognized documentSymbol response)".to_string();
    };
    let mut out = String::new();
    match resp {
        DocumentSymbolResponse::Nested(items) => {
            for sym in &items {
                write_doc_symbol(&mut out, sym, 1);
            }
        }
        DocumentSymbolResponse::Flat(items) => {
            for sym in items.iter().take(100) {
                let _ = writeln!(
                    out,
                    "  {:?} {} ({rel}:L{}-L{})",
                    sym.kind,
                    sym.name,
                    sym.location.range.start.line + 1,
                    sym.location.range.end.line + 1
                );
            }
        }
    }
    if out.trim().is_empty() {
        "  (0 document symbols)".to_string()
    } else {
        out.trim_end().to_string()
    }
}

fn write_doc_symbol(out: &mut String, sym: &DocumentSymbol, depth: usize) {
    let indent = "  ".repeat(depth);
    let detail = sym
        .detail
        .as_deref()
        .map(|d| collapse_single_line(d, 80))
        .filter(|d| !d.is_empty())
        .map(|d| format!(": {d}"))
        .unwrap_or_default();
    let _ = writeln!(
        out,
        "{indent}{:?} {} (L{}-L{}){detail}",
        sym.kind,
        sym.name,
        sym.range.start.line + 1,
        sym.range.end.line + 1
    );
    if let Some(children) = &sym.children {
        for ch in children {
            write_doc_symbol(out, ch, depth + 1);
        }
    }
}

fn format_workspace_symbols(root: &Path, val: Value) -> String {
    if val.is_null() {
        return "  (0 workspace symbols)".to_string();
    }
    if let Ok(resp) = serde_json::from_value::<WorkspaceSymbolResponse>(val) {
        match resp {
            WorkspaceSymbolResponse::Flat(items) => return format_symbol_infos(root, &items),
            WorkspaceSymbolResponse::Nested(items) => {
                if items.is_empty() {
                    return "  (0 workspace symbols)".to_string();
                }
                let mut out = String::new();
                for (i, sym) in items.iter().take(60).enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    let loc_str = match &sym.location {
                        lsp_types::OneOf::Left(loc) => lsp_uri_to_path(&loc.uri)
                            .map(|p| {
                                format!(
                                    "{}:L{}",
                                    display_relative(root, &p),
                                    loc.range.start.line + 1
                                )
                            })
                            .unwrap_or_else(|| loc.uri.as_str().to_string()),
                        lsp_types::OneOf::Right(ws_loc) => lsp_uri_to_path(&ws_loc.uri)
                            .map(|p| display_relative(root, &p))
                            .unwrap_or_else(|| ws_loc.uri.as_str().to_string()),
                    };
                    let _ = write!(out, "  {:?} {} ({loc_str})", sym.kind, sym.name);
                }
                return out;
            }
        }
    }
    "  (0 workspace symbols)".to_string()
}

fn format_symbol_infos(root: &Path, items: &[SymbolInformation]) -> String {
    if items.is_empty() {
        return "  (0 workspace symbols)".to_string();
    }
    let mut out = String::new();
    for (i, sym) in items.iter().take(60).enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let loc_str = lsp_uri_to_path(&sym.location.uri)
            .map(|p| {
                format!(
                    "{}:L{}",
                    display_relative(root, &p),
                    sym.location.range.start.line + 1
                )
            })
            .unwrap_or_else(|| sym.location.uri.as_str().to_string());
        let _ = write!(out, "  {:?} {} ({loc_str})", sym.kind, sym.name);
    }
    out
}

fn format_incoming_calls(root: &Path, calls: &[CallHierarchyIncomingCall]) -> String {
    if calls.is_empty() {
        return "  (0 incoming callers)".to_string();
    }
    let mut out = String::new();
    for (i, c) in calls.iter().take(50).enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let loc = lsp_uri_to_path(&c.from.uri)
            .map(|p| display_relative(root, &p))
            .unwrap_or_else(|| c.from.uri.as_str().to_string());
        let line1 = c.from.selection_range.start.line + 1;
        let _ = write!(out, "  caller {} ({loc}:L{line1})", c.from.name);
    }
    out
}

fn format_outgoing_calls(root: &Path, calls: &[CallHierarchyOutgoingCall]) -> String {
    if calls.is_empty() {
        return "  (0 outgoing calls)".to_string();
    }
    let mut out = String::new();
    for (i, c) in calls.iter().take(50).enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let loc = lsp_uri_to_path(&c.to.uri)
            .map(|p| display_relative(root, &p))
            .unwrap_or_else(|| c.to.uri.as_str().to_string());
        let line1 = c.to.selection_range.start.line + 1;
        let _ = write!(out, "  callee {} ({loc}:L{line1})", c.to.name);
    }
    out
}
