use std::collections::HashMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall, Diagnostic,
    DiagnosticSeverity, DocumentChangeOperation, DocumentChanges, DocumentSymbol,
    DocumentSymbolResponse, GotoDefinitionResponse, Hover, HoverContents, Location, MarkedString,
    OneOf, ResourceOp, SymbolInformation, TextEdit, Uri, WorkspaceEdit, WorkspaceSymbolResponse,
};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{Mutex, Semaphore};
use tree_sitter::Node;

use crate::ast::languages::LangId;
use crate::ast::query::is_identifier_kind;
use crate::ast::symbols::{collapse_single_line, node_text, parse_source};
use crate::lsp::client::LspClient;
use crate::lsp::registry::{probe_lsp_family, LspAvailability, LspFamily};
use crate::lsp::root::find_project_root;
use crate::ops::checks::path_within_workspace;
use crate::util::paths::{
    display_relative, lsp_uri_to_path, one_based_col_to_utf16, resolve_cwd, resolve_path,
    utf16_col_to_one_based_char, utf8_byte_to_utf16_col,
};

const DEFAULT_IDLE_TTL_SECS: u64 = 600;
const DEFAULT_MAX_SESSIONS: usize = 3;

type SessionKey = (LspFamily, PathBuf);
type StartLockMap = HashMap<SessionKey, Arc<Mutex<()>>>;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LspQueryItem {
    pub op: String,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub symbol: Option<String>,
    #[serde(rename = "newName")]
    pub new_name: Option<String>,
    pub language: Option<String>,
}

#[derive(Debug, Clone)]
pub struct WarmSessionInfo {
    pub family: &'static str,
    pub root_dir: PathBuf,
    pub uptime_secs: u64,
    pub idle_secs: u64,
    pub cached_diag_files: usize,
    pub server_version: String,
}

struct LspPoolInner {
    sessions: Mutex<HashMap<SessionKey, Arc<LspClient>>>,
    start_locks: Mutex<StartLockMap>,
    idle_ttl: Option<Duration>,
    max_sessions: usize,
    reaper_started: AtomicBool,
}

#[derive(Clone)]
pub struct LspPool {
    inner: Arc<LspPoolInner>,
}

impl Default for LspPool {
    fn default() -> Self {
        Self::new()
    }
}

impl LspPool {
    pub fn new() -> Self {
        let idle_ttl = match std::env::var("AGY_INTEL_LSP_IDLE_SEC")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
        {
            None => Some(Duration::from_secs(DEFAULT_IDLE_TTL_SECS)),
            Some(0) => None,
            Some(v) => Some(Duration::from_secs(v.clamp(10, 7200))),
        };
        let max_sessions = std::env::var("AGY_INTEL_LSP_MAX_SESSIONS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_SESSIONS)
            .clamp(1, 16);

        Self::with_limits(idle_ttl, max_sessions)
    }

    pub fn with_limits(idle_ttl: Option<Duration>, max_sessions: usize) -> Self {
        Self {
            inner: Arc::new(LspPoolInner {
                sessions: Mutex::new(HashMap::new()),
                start_locks: Mutex::new(HashMap::new()),
                idle_ttl,
                max_sessions: max_sessions.clamp(1, 16),
                reaper_started: AtomicBool::new(false),
            }),
        }
    }

    pub fn limits(&self) -> (Option<u64>, usize) {
        (
            self.inner.idle_ttl.map(|d| d.as_secs()),
            self.inner.max_sessions,
        )
    }

    fn ensure_reaper_started(&self) {
        let Some(ttl) = self.inner.idle_ttl else {
            return;
        };
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        if self.inner.reaper_started.swap(true, Ordering::AcqRel) {
            return;
        }

        let weak = Arc::downgrade(&self.inner);
        let tick_ms = ((ttl.as_millis() as u64) / 2).clamp(250, 30_000);
        let tick = Duration::from_millis(tick_ms);

        tokio::spawn(async move {
            loop {
                tokio::time::sleep(tick).await;
                let Some(inner) = weak.upgrade() else {
                    break;
                };
                let expired: Vec<Arc<LspClient>> = {
                    let mut guard = inner.sessions.lock().await;
                    let keys_to_reap: Vec<(LspFamily, PathBuf)> = guard
                        .iter()
                        .filter_map(|(k, c)| {
                            if !c.is_alive() || c.idle_duration() >= ttl {
                                Some(k.clone())
                            } else {
                                None
                            }
                        })
                        .collect();
                    let mut out = Vec::with_capacity(keys_to_reap.len());
                    for k in keys_to_reap {
                        if let Some(c) = guard.remove(&k) {
                            out.push(c);
                        }
                    }
                    out
                };
                for client in expired {
                    client.shutdown().await;
                }
            }
        });
    }

    pub async fn active_sessions_info(&self) -> Vec<WarmSessionInfo> {
        let guard = self.inner.sessions.lock().await;
        let mut list = Vec::new();
        for ((family, root), client) in guard.iter() {
            if !client.is_alive() {
                continue;
            }
            list.push(WarmSessionInfo {
                family: family.as_str(),
                root_dir: root.clone(),
                uptime_secs: client.started_at.elapsed().as_secs(),
                idle_secs: client.idle_duration().as_secs(),
                cached_diag_files: client.cached_diag_file_count().await,
                server_version: client.server_version.clone(),
            });
        }
        list.sort_by(|a, b| a.family.cmp(b.family).then_with(|| a.root_dir.cmp(&b.root_dir)));
        list
    }

    pub async fn shutdown_all(&self) -> usize {
        let drained: Vec<Arc<LspClient>> = {
            let mut guard = self.inner.sessions.lock().await;
            guard.drain().map(|(_, c)| c).collect()
        };
        let count = drained.len();
        for client in drained {
            client.shutdown().await;
        }
        count
    }

    pub async fn notify_files_changed(&self, changes: &[(PathBuf, u8)]) {
        if changes.is_empty() {
            return;
        }
        let warm: Vec<(PathBuf, Arc<LspClient>)> = {
            let guard = self.inner.sessions.lock().await;
            guard
                .iter()
                .filter(|(_, c)| c.is_alive())
                .map(|((_, root), c)| (root.clone(), Arc::clone(c)))
                .collect()
        };
        for (root, client) in warm {
            let subset: Vec<(PathBuf, u8)> = changes
                .iter()
                .filter(|(p, _)| path_within_workspace(p, &root))
                .cloned()
                .collect();
            if !subset.is_empty() {
                client.notify_watched_files(&subset).await;
            }
        }
    }

    async fn get_or_start(
        &self,
        family: LspFamily,
        root_dir: PathBuf,
        timeout: Duration,
    ) -> Result<(Arc<LspClient>, bool), String> {
        self.ensure_reaper_started();
        let key = (family, root_dir.clone());

        {
            let mut guard = self.inner.sessions.lock().await;
            if let Some(existing) = guard.get(&key) {
                if existing.is_alive() {
                    existing.touch();
                    return Ok((Arc::clone(existing), false));
                }
                guard.remove(&key);
            }
        }

        let start_mutex = {
            let mut locks = self.inner.start_locks.lock().await;
            Arc::clone(
                locks
                    .entry(key.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _start_guard = start_mutex.lock().await;

        {
            let mut guard = self.inner.sessions.lock().await;
            if let Some(existing) = guard.get(&key) {
                if existing.is_alive() {
                    existing.touch();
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
            LspClient::spawn_and_initialize(family, &cmd_spec, root_dir, timeout).await?;

        let evicted = {
            let mut guard = self.inner.sessions.lock().await;
            guard.retain(|_, c| c.is_alive());
            let mut victims = Vec::new();
            while guard.len() >= self.inner.max_sessions {
                let oldest_key = guard
                    .iter()
                    .max_by_key(|(_, c)| c.idle_duration())
                    .map(|(k, _)| k.clone());
                let Some(vk) = oldest_key else {
                    break;
                };
                if let Some(vc) = guard.remove(&vk) {
                    victims.push(vc);
                }
            }
            guard.insert(key, Arc::clone(&client));
            victims
        };

        drop(_start_guard);
        for old in evicted {
            old.shutdown().await;
        }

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

        if requests.len() == 1 {
            let header_label = format_request_header(1, &requests[0]);
            return Ok(match self.execute_single(&base_cwd, &requests[0], timeout).await {
                Ok(body) => format!("== {header_label} ==\n{body}\n"),
                Err(err) => format!("== {header_label} [ERROR] ==\n  {err}\n"),
            });
        }

        let sem = Arc::new(Semaphore::new(6));
        let mut handles = Vec::with_capacity(requests.len());

        for (idx, item) in requests.iter().cloned().enumerate() {
            let pool = self.clone();
            let cwd_clone = base_cwd.clone();
            let sem_clone = Arc::clone(&sem);
            handles.push(tokio::spawn(async move {
                let header_label = format_request_header(idx + 1, &item);
                let Ok(_permit) = sem_clone.acquire().await else {
                    return format!("== {header_label} [ERROR] ==\n  semaphore closed\n");
                };
                match pool.execute_single(&cwd_clone, &item, timeout).await {
                    Ok(body) => format!("== {header_label} ==\n{body}\n"),
                    Err(err) => format!("== {header_label} [ERROR] ==\n  {err}\n"),
                }
            }));
        }

        let mut out = String::new();
        for (idx, h) in handles.into_iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            match h.await {
                Ok(section) => out.push_str(&section),
                Err(join_err) => {
                    let _ = writeln!(out, "== #{} [ERROR] ==\n  worker panicked: {join_err}", idx + 1);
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
            let query_str = item.symbol.as_deref().unwrap_or("").trim();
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
            let (client, _) = self.get_or_start(family, root.clone(), timeout).await?;
            client.wait_for_indexing(timeout).await;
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
            .or_else(|| {
                if file_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("h"))
                {
                    std::fs::read_to_string(&file_path)
                        .ok()
                        .and_then(|src| LangId::detect_for_file(&file_path, &src))
                } else {
                    None
                }
            })
            .or_else(|| LangId::from_extension(&file_path))
            .ok_or_else(|| {
                format!(
                    "could not infer language from '{}'; pass 'language'",
                    file_path.display()
                )
            })?;
        let family = LspFamily::from_lang(lang);
        let root = find_project_root(&file_path, family, Some(base_cwd));
        let (client, _) = self.get_or_start(family, root.clone(), timeout).await?;

        if op == "diagnostics" {
            let diags = client
                .fetch_file_diagnostics(&file_path, lang, timeout)
                .await?;
            return Ok(format_diagnostics(&root, &file_path, &diags));
        }

        let (uri, text, _) = client.sync_document(&file_path, lang).await?;
        client.wait_for_indexing(timeout).await;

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
                let locs: Vec<Location> = serde_json::from_value(val).unwrap_or_default();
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
            "rename_preview" => {
                let new_name = item
                    .new_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "op 'rename_preview' requires non-empty 'newName'".to_string()
                    })?;
                let val = client
                    .request(
                        "textDocument/rename",
                        json!({
                            "textDocument": { "uri": uri.as_str() },
                            "position": { "line": line0, "character": utf16_col },
                            "newName": new_name
                        }),
                        timeout,
                    )
                    .await?;
                Ok(format_rename_preview(&root, val, new_name))
            }
            other => Err(format!(
                "unsupported lsp_query op '{other}'; expected one of: definition, references, hover, type_definition, implementation, diagnostics, document_symbols, workspace_symbols, incoming_calls, outgoing_calls, rename_preview"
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
        let first_non_ws = line_text.find(|c: char| !c.is_whitespace()).unwrap_or(0);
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
    if let Some(nn) = item.new_name.as_deref() {
        if !nn.trim().is_empty() {
            parts.push(format!("newName='{}'", nn.trim()));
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
                        OneOf::Left(loc) => lsp_uri_to_path(&loc.uri)
                            .map(|p| {
                                format!(
                                    "{}:L{}",
                                    display_relative(root, &p),
                                    loc.range.start.line + 1
                                )
                            })
                            .unwrap_or_else(|| loc.uri.as_str().to_string()),
                        OneOf::Right(ws_loc) => lsp_uri_to_path(&ws_loc.uri)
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

fn format_rename_preview(root: &Path, val: Value, new_name: &str) -> String {
    if val.is_null() {
        return "  (rename returned null / no applicable symbol)".to_string();
    }
    let Ok(ws_edit) = serde_json::from_value::<WorkspaceEdit>(val) else {
        return "  (unrecognized WorkspaceEdit response)".to_string();
    };

    let mut per_uri: HashMap<String, (Uri, Vec<TextEdit>)> = HashMap::new();
    let mut resource_notes: Vec<String> = Vec::new();

    if let Some(changes) = ws_edit.changes {
        for (uri, edits) in changes {
            let key = uri.as_str().to_string();
            per_uri
                .entry(key)
                .or_insert_with(|| (uri, Vec::new()))
                .1
                .extend(edits);
        }
    }

    if let Some(doc_changes) = ws_edit.document_changes {
        match doc_changes {
            DocumentChanges::Edits(td_edits) => {
                for tde in td_edits {
                    let uri = tde.text_document.uri;
                    let key = uri.as_str().to_string();
                    let entry = &mut per_uri.entry(key).or_insert_with(|| (uri, Vec::new())).1;
                    for item in tde.edits {
                        match item {
                            OneOf::Left(te) => entry.push(te),
                            OneOf::Right(ate) => entry.push(ate.text_edit),
                        }
                    }
                }
            }
            DocumentChanges::Operations(ops) => {
                for op in ops {
                    match op {
                        DocumentChangeOperation::Edit(tde) => {
                            let uri = tde.text_document.uri;
                            let key = uri.as_str().to_string();
                            let entry =
                                &mut per_uri.entry(key).or_insert_with(|| (uri, Vec::new())).1;
                            for item in tde.edits {
                                match item {
                                    OneOf::Left(te) => entry.push(te),
                                    OneOf::Right(ate) => entry.push(ate.text_edit),
                                }
                            }
                        }
                        DocumentChangeOperation::Op(res_op) => match res_op {
                            ResourceOp::Create(c) => {
                                resource_notes.push(format!("  [file create] {}", c.uri.as_str()));
                            }
                            ResourceOp::Rename(r) => {
                                let old_disp = lsp_uri_to_path(&r.old_uri)
                                    .map(|p| display_relative(root, &p))
                                    .unwrap_or_else(|| r.old_uri.as_str().to_string());
                                let new_disp = lsp_uri_to_path(&r.new_uri)
                                    .map(|p| display_relative(root, &p))
                                    .unwrap_or_else(|| r.new_uri.as_str().to_string());
                                resource_notes
                                    .push(format!("  [file rename] {old_disp} -> {new_disp}"));
                            }
                            ResourceOp::Delete(d) => {
                                resource_notes.push(format!("  [file delete] {}", d.uri.as_str()));
                            }
                        },
                    }
                }
            }
        }
    }

    if per_uri.is_empty() && resource_notes.is_empty() {
        return "  (0 rename edits)".to_string();
    }

    let mut ordered_files: Vec<(String, Option<PathBuf>, Vec<TextEdit>)> = per_uri
        .into_values()
        .map(|(uri, mut edits)| {
            edits.sort_by_key(|e| (e.range.start.line, e.range.start.character));
            let path_opt = lsp_uri_to_path(&uri);
            let disp = path_opt
                .as_ref()
                .map(|p| display_relative(root, p))
                .unwrap_or_else(|| uri.as_str().to_string());
            (disp, path_opt, edits)
        })
        .collect();
    ordered_files.sort_by(|a, b| a.0.cmp(&b.0));

    let total_edits: usize = ordered_files.iter().map(|(_, _, e)| e.len()).sum();
    let file_count = ordered_files.len();

    let mut out = String::new();
    let _ = write!(
        out,
        "  preview rename -> '{new_name}' ({total_edits} edit(s) across {file_count} file(s); disk untouched)"
    );

    for note in &resource_notes {
        let _ = write!(out, "\n{note}");
    }

    let mut shown = 0usize;
    for (disp, path_opt, edits) in &ordered_files {
        let lines: Vec<String> = path_opt
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| s.lines().map(ToOwned::to_owned).collect())
            .unwrap_or_default();

        for te in edits {
            if shown >= 80 {
                break;
            }
            let s_line0 = te.range.start.line as usize;
            let line1 = s_line0 + 1;
            let line_str = lines.get(s_line0).map(String::as_str).unwrap_or("");
            let col1 = utf16_col_to_one_based_char(line_str, te.range.start.character);
            let old_span = extract_utf16_line_span(
                line_str,
                te.range.start.character,
                if te.range.end.line == te.range.start.line {
                    Some(te.range.end.character)
                } else {
                    None
                },
            );
            let new_preview = collapse_single_line(&te.new_text, 80);
            let context_preview = collapse_single_line(line_str.trim(), 100);
            let _ = write!(
                out,
                "\n  {disp}:L{line1}:C{col1}  `{old_span}` -> `{new_preview}`  ({context_preview})"
            );
            shown += 1;
        }
        if shown >= 80 {
            break;
        }
    }

    if total_edits > shown {
        let _ = write!(out, "\n  ... (+{} more rename edits)", total_edits - shown);
    }
    out
}

fn extract_utf16_line_span(line: &str, start_u16: u32, end_u16: Option<u32>) -> String {
    let mut u16_pos = 0u32;
    let mut start_byte = line.len();
    let mut end_byte = line.len();
    let target_end = end_u16.unwrap_or(u32::MAX);

    for (b_idx, ch) in line.char_indices() {
        if u16_pos == start_u16 {
            start_byte = b_idx;
        }
        if u16_pos == target_end {
            end_byte = b_idx;
            break;
        }
        u16_pos += ch.len_utf16() as u32;
        if u16_pos > start_u16 && start_byte == line.len() {
            start_byte = b_idx;
        }
        if u16_pos >= target_end {
            end_byte = b_idx + ch.len_utf8();
            break;
        }
    }
    if start_byte <= end_byte && end_byte <= line.len() {
        collapse_single_line(&line[start_byte..end_byte], 60)
    } else {
        String::new()
    }
}
