use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Query, QueryCursor};

use crate::ast::languages::LangId;
use crate::ast::symbols::{
    classify_symbol, collapse_single_line, extract_source_symbols, node_text, parse_source,
    SymbolNode, SymbolOptions,
};
use crate::util::paths::{collect_source_files, display_relative};

const MAX_FILES_SCANNED: usize = 4000;
const DEFAULT_MAX_RESULTS: usize = 80;
const MAX_ALLOWED_RESULTS: usize = 200;

#[derive(Debug, Clone, Copy)]
struct ScanMeta {
    scanned: usize,
    total_matched: usize,
    truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AstQueryMode {
    Definitions,
    References,
    Calls,
    Imports,
    TreeSitterQuery,
}

impl AstQueryMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "definitions" | "definition" | "defs" => Ok(Self::Definitions),
            "references" | "reference" | "refs" => Ok(Self::References),
            "calls" | "call" | "callers" => Ok(Self::Calls),
            "imports" | "import" | "uses" => Ok(Self::Imports),
            "tree_sitter_query" | "ts_query" | "sexpr" => Ok(Self::TreeSitterQuery),
            other => Err(format!(
                "invalid ast_query mode '{other}'; expected one of: definitions, references, calls, imports, tree_sitter_query"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AstQueryParams {
    pub base_cwd: PathBuf,
    pub mode: AstQueryMode,
    pub symbols: Vec<String>,
    pub paths: Option<Vec<String>>,
    pub language: Option<LangId>,
    pub query: Option<String>,
    pub max_results: Option<usize>,
}

pub fn run_ast_query(params: &AstQueryParams) -> Result<String, String> {
    let limit = params
        .max_results
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .clamp(1, MAX_ALLOWED_RESULTS);

    let collected = collect_source_files(
        &params.base_cwd,
        params.paths.as_deref(),
        params.language,
        MAX_FILES_SCANNED,
    )?;

    if collected.files.is_empty() {
        return Ok("No matching source files found.".to_string());
    }

    let meta = ScanMeta {
        scanned: collected.files.len(),
        total_matched: collected.total_matched,
        truncated: collected.truncated,
    };

    match params.mode {
        AstQueryMode::Definitions => query_definitions(
            &params.base_cwd,
            &collected.files,
            params.language,
            &params.symbols,
            limit,
            meta,
        ),
        AstQueryMode::References => query_references(
            &params.base_cwd,
            &collected.files,
            params.language,
            &params.symbols,
            limit,
            meta,
        ),
        AstQueryMode::Calls => query_calls(
            &params.base_cwd,
            &collected.files,
            params.language,
            &params.symbols,
            limit,
            meta,
        ),
        AstQueryMode::Imports => query_imports(
            &params.base_cwd,
            &collected.files,
            params.language,
            &params.symbols,
            limit,
            meta,
        ),
        AstQueryMode::TreeSitterQuery => query_sexpr(
            &params.base_cwd,
            &collected.files,
            params.language,
            params.query.as_deref(),
            limit,
            meta,
        ),
    }
}

fn map_files_parallel<T, F>(files: &[PathBuf], per_file: F) -> Vec<T>
where
    T: Send,
    F: Fn(&Path) -> Option<T> + Sync,
{
    if files.len() < 8 {
        return files.iter().filter_map(|p| per_file(p)).collect();
    }

    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4)
        .min(files.len());
    let next_idx = AtomicUsize::new(0);
    let results: Mutex<Vec<(usize, T)>> = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut local = Vec::new();
                loop {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= files.len() {
                        break;
                    }
                    if let Some(val) = per_file(&files[idx]) {
                        local.push((idx, val));
                    }
                }
                if !local.is_empty() {
                    if let Ok(mut guard) = results.lock() {
                        guard.append(&mut local);
                    }
                }
            });
        }
    });

    let mut collected = results.into_inner().unwrap_or_default();
    collected.sort_by_key(|(idx, _)| *idx);
    collected.into_iter().map(|(_, v)| v).collect()
}

fn detect_filtered_lang(file: &Path, source: &str, filter: Option<LangId>) -> Option<LangId> {
    let lang = LangId::detect_for_file(file, source)?;
    if let Some(expected) = filter {
        if lang != expected {
            return None;
        }
    }
    Some(lang)
}

fn query_definitions(
    base_cwd: &Path,
    files: &[PathBuf],
    lang_filter: Option<LangId>,
    symbols: &[String],
    limit: usize,
    meta: ScanMeta,
) -> Result<String, String> {
    if symbols.is_empty() {
        return Err("mode 'definitions' requires non-empty 'symbols'".to_string());
    }
    let opts = SymbolOptions {
        include_signatures: true,
        include_imports: false,
        include_errors: false,
        kinds: Vec::new(),
    };

    let per_file_hits = map_files_parallel(files, |file| {
        let source = std::fs::read_to_string(file).ok()?;
        let lang = detect_filtered_lang(file, &source, lang_filter)?;
        let outline = extract_source_symbols(lang, &source, &opts).ok()?;
        let rel = display_relative(base_cwd, file);
        let mut exact = Vec::new();
        let mut fuzzy = Vec::new();
        collect_matching_defs(&rel, &outline.symbols, symbols, None, &mut exact, &mut fuzzy);
        if exact.is_empty() && fuzzy.is_empty() {
            None
        } else {
            Some((exact, fuzzy))
        }
    });

    let mut exact_hits = Vec::new();
    let mut fuzzy_hits = Vec::new();
    for (mut ex, mut fz) in per_file_hits {
        exact_hits.append(&mut ex);
        fuzzy_hits.append(&mut fz);
        if exact_hits.len() >= limit {
            exact_hits.truncate(limit);
            break;
        }
    }

    let mut chosen = if !exact_hits.is_empty() {
        exact_hits
    } else {
        fuzzy_hits
    };
    if chosen.len() > limit {
        chosen.truncate(limit);
    }
    format_hit_list("AST definitions", meta, chosen, limit)
}

fn collect_matching_defs(
    rel_path: &str,
    nodes: &[SymbolNode],
    targets: &[String],
    parent_ctx: Option<&str>,
    exact_hits: &mut Vec<String>,
    fuzzy_hits: &mut Vec<String>,
) {
    for node in nodes {
        let qualified = match parent_ctx {
            Some(p) => format!("{p}::{}", node.name),
            None => node.name.clone(),
        };
        let is_exact = targets.iter().any(|t| t == &node.name || t == &qualified);
        let is_fuzzy = !is_exact
            && targets
                .iter()
                .any(|t| matches_pattern(&node.name, t) || matches_pattern(&qualified, t));

        if is_exact || is_fuzzy {
            let line = format!(
                "{rel_path}:L{}-L{} [{}] {} — {}",
                node.start_line, node.end_line, node.kind, qualified, node.signature
            );
            if is_exact {
                exact_hits.push(line);
            } else {
                fuzzy_hits.push(line);
            }
        }
        collect_matching_defs(
            rel_path,
            &node.children,
            targets,
            Some(&qualified),
            exact_hits,
            fuzzy_hits,
        );
    }
}

fn matches_pattern(candidate: &str, pattern: &str) -> bool {
    let p = pattern.trim();
    if p.is_empty() {
        return false;
    }
    let cand_low = candidate.to_ascii_lowercase();
    let pat_low = p.to_ascii_lowercase();
    if let Some(core) = pat_low.strip_prefix('*').and_then(|s| s.strip_suffix('*')) {
        return cand_low.contains(core);
    }
    if let Some(prefix) = pat_low.strip_suffix('*') {
        return cand_low.starts_with(prefix);
    }
    if let Some(suffix) = pat_low.strip_prefix('*') {
        return cand_low.ends_with(suffix);
    }
    cand_low.contains(&pat_low)
}

fn query_references(
    base_cwd: &Path,
    files: &[PathBuf],
    lang_filter: Option<LangId>,
    symbols: &[String],
    limit: usize,
    meta: ScanMeta,
) -> Result<String, String> {
    if symbols.is_empty() {
        return Err("mode 'references' requires non-empty 'symbols'".to_string());
    }
    let target_set: HashSet<&str> = symbols
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    let per_file = map_files_parallel(files, |file| {
        let source = std::fs::read_to_string(file).ok()?;
        if !target_set.iter().any(|sym| source.contains(sym)) {
            return None;
        }
        let lang = detect_filtered_lang(file, &source, lang_filter)?;
        let tree = parse_source(lang, &source).ok()?;
        let lines: Vec<&str> = source.lines().collect();
        let rel = display_relative(base_cwd, file);
        let mut scope_stack = Vec::new();
        let mut file_hits = Vec::new();
        walk_references(
            lang,
            tree.root_node(),
            &source,
            &lines,
            &rel,
            &target_set,
            &mut scope_stack,
            &mut file_hits,
            limit,
        );
        if file_hits.is_empty() {
            None
        } else {
            Some(file_hits)
        }
    });

    let mut hits = Vec::new();
    for mut fh in per_file {
        hits.append(&mut fh);
        if hits.len() >= limit {
            hits.truncate(limit);
            break;
        }
    }

    format_hit_list(
        "AST references (excluding comments & string literals)",
        meta,
        hits,
        limit,
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_references(
    lang: LangId,
    node: Node,
    source: &str,
    lines: &[&str],
    rel_path: &str,
    targets: &HashSet<&str>,
    scope_stack: &mut Vec<String>,
    hits: &mut Vec<String>,
    limit: usize,
) {
    if hits.len() >= limit || is_comment_or_literal_kind(node.kind()) {
        return;
    }

    let pushed_scope = if let Some(sym) = classify_symbol(lang, node, source) {
        scope_stack.push(format!("{} {}", sym.kind, sym.name));
        true
    } else {
        false
    };

    if node.is_named() && node.named_child_count() == 0 && is_identifier_kind(node.kind()) {
        let ident = node_text(node, source);
        if targets.contains(ident) {
            let pos = node.start_position();
            let line_no = pos.row + 1;
            let col_no = pos.column + 1;
            let snippet = lines
                .get(pos.row)
                .map(|l| collapse_single_line(l.trim(), 120))
                .unwrap_or_default();
            let ctx = if scope_stack.is_empty() {
                "top-level".to_string()
            } else {
                scope_stack.join(" :: ")
            };
            hits.push(format!(
                "{rel_path}:L{line_no}:C{col_no} [in {ctx}] {snippet}"
            ));
        }
    } else {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            walk_references(
                lang,
                child,
                source,
                lines,
                rel_path,
                targets,
                scope_stack,
                hits,
                limit,
            );
            if hits.len() >= limit {
                break;
            }
        }
    }

    if pushed_scope {
        scope_stack.pop();
    }
}

pub fn is_comment_or_literal_kind(kind: &str) -> bool {
    if kind.contains("comment") {
        return true;
    }
    matches!(
        kind,
        "string_literal"
            | "raw_string_literal"
            | "byte_string_literal"
            | "c_string_literal"
            | "string"
            | "string_content"
            | "string_fragment"
            | "template_string"
            | "interpreted_string_literal"
            | "char_literal"
            | "character_literal"
            | "rune_literal"
    )
}

pub fn is_identifier_kind(kind: &str) -> bool {
    kind.contains("identifier")
        || matches!(
            kind,
            "self" | "super" | "crate" | "constant" | "field_name" | "operator_name"
        )
}

fn query_calls(
    base_cwd: &Path,
    files: &[PathBuf],
    lang_filter: Option<LangId>,
    symbols: &[String],
    limit: usize,
    meta: ScanMeta,
) -> Result<String, String> {
    let target_set: HashSet<&str> = symbols
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    let per_file = map_files_parallel(files, |file| {
        let source = std::fs::read_to_string(file).ok()?;
        if !target_set.is_empty() && !target_set.iter().any(|sym| source.contains(sym)) {
            return None;
        }
        let lang = detect_filtered_lang(file, &source, lang_filter)?;
        let tree = parse_source(lang, &source).ok()?;
        let lines: Vec<&str> = source.lines().collect();
        let rel = display_relative(base_cwd, file);
        let mut scope_stack = Vec::new();
        let mut seen = HashSet::new();
        let mut file_hits = Vec::new();
        walk_calls(
            lang,
            tree.root_node(),
            &source,
            &lines,
            &rel,
            &target_set,
            &mut scope_stack,
            &mut seen,
            &mut file_hits,
            limit,
        );
        if file_hits.is_empty() {
            None
        } else {
            Some(file_hits)
        }
    });

    let mut hits = Vec::new();
    for mut fh in per_file {
        hits.append(&mut fh);
        if hits.len() >= limit {
            hits.truncate(limit);
            break;
        }
    }

    format_hit_list("AST call sites", meta, hits, limit)
}

#[allow(clippy::too_many_arguments)]
fn walk_calls(
    lang: LangId,
    node: Node,
    source: &str,
    lines: &[&str],
    rel_path: &str,
    targets: &HashSet<&str>,
    scope_stack: &mut Vec<String>,
    seen: &mut HashSet<(String, usize, usize, String)>,
    hits: &mut Vec<String>,
    limit: usize,
) {
    if hits.len() >= limit || is_comment_or_literal_kind(node.kind()) {
        return;
    }

    let pushed_scope = if let Some(sym) = classify_symbol(lang, node, source) {
        scope_stack.push(sym.name);
        true
    } else {
        false
    };

    if let Some((callee_node, callee_name)) = extract_call_callee(lang, node, source) {
        if targets.is_empty() || targets.contains(callee_name.as_str()) {
            let pos = callee_node.start_position();
            let line_no = pos.row + 1;
            let col_no = pos.column + 1;
            let key = (rel_path.to_string(), line_no, col_no, callee_name.clone());
            if seen.insert(key) {
                let caller = scope_stack
                    .last()
                    .cloned()
                    .unwrap_or_else(|| "<top>".to_string());
                let snippet = lines
                    .get(pos.row)
                    .map(|l| collapse_single_line(l.trim(), 120))
                    .unwrap_or_default();
                hits.push(format!(
                    "{rel_path}:L{line_no}:C{col_no} [{caller} -> {callee_name}] {snippet}"
                ));
            }
        }
    }

    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        walk_calls(
            lang,
            child,
            source,
            lines,
            rel_path,
            targets,
            scope_stack,
            seen,
            hits,
            limit,
        );
        if hits.len() >= limit {
            break;
        }
    }

    if pushed_scope {
        scope_stack.pop();
    }
}

fn extract_call_callee<'a>(
    lang: LangId,
    node: Node<'a>,
    source: &str,
) -> Option<(Node<'a>, String)> {
    let kind = node.kind();
    match kind {
        "call_expression" | "call" | "new_expression" => {
            let func = node
                .child_by_field_name("function")
                .or_else(|| node.child_by_field_name("constructor"))
                .or_else(|| node.named_child(0))?;
            let leaf = rightmost_identifier(func)?;
            Some((leaf, node_text(leaf, source).to_string()))
        }
        "macro_invocation" => {
            let mac = node
                .child_by_field_name("macro")
                .or_else(|| node.named_child(0))?;
            let leaf = rightmost_identifier(mac)?;
            Some((leaf, node_text(leaf, source).to_string()))
        }
        "method_invocation" | "object_creation_expression" => {
            let target = node
                .child_by_field_name("name")
                .or_else(|| node.child_by_field_name("type"))?;
            let leaf = rightmost_identifier(target)?;
            Some((leaf, node_text(leaf, source).to_string()))
        }
        _ if lang == LangId::Dart => extract_dart_call(node, source),
        _ => None,
    }
}

fn extract_dart_call<'a>(node: Node<'a>, source: &str) -> Option<(Node<'a>, String)> {
    let mut cursor = node.walk();
    let children: Vec<Node<'a>> = node.named_children(&mut cursor).collect();
    for idx in 1..children.len() {
        let cur = children[idx];
        let is_arg = cur.kind() == "argument_part"
            || cur.kind() == "arguments"
            || (cur.kind() == "selector" && has_child_kind(cur, "argument_part"));
        if is_arg {
            let prev = children[idx - 1];
            if let Some(leaf) = rightmost_identifier(prev) {
                return Some((leaf, node_text(leaf, source).to_string()));
            }
        }
    }
    None
}

fn has_child_kind(node: Node, target_kind: &str) -> bool {
    let mut c = node.walk();
    for ch in node.named_children(&mut c) {
        if ch.kind() == target_kind || has_child_kind(ch, target_kind) {
            return true;
        }
    }
    false
}

fn rightmost_identifier(node: Node) -> Option<Node> {
    if node.named_child_count() == 0 && is_identifier_kind(node.kind()) {
        return Some(node);
    }
    if matches!(
        node.kind(),
        "arguments" | "argument_list" | "type_arguments" | "template_argument_list"
    ) {
        return None;
    }
    let mut cursor = node.walk();
    let children: Vec<Node> = node.named_children(&mut cursor).collect();
    for child in children.into_iter().rev() {
        if let Some(found) = rightmost_identifier(child) {
            return Some(found);
        }
    }
    None
}

fn query_imports(
    base_cwd: &Path,
    files: &[PathBuf],
    lang_filter: Option<LangId>,
    symbols: &[String],
    limit: usize,
    meta: ScanMeta,
) -> Result<String, String> {
    let opts = SymbolOptions {
        include_signatures: false,
        include_imports: true,
        include_errors: false,
        kinds: Vec::new(),
    };
    let filters: Vec<String> = symbols
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let per_file = map_files_parallel(files, |file| {
        let source = std::fs::read_to_string(file).ok()?;
        let lang = detect_filtered_lang(file, &source, lang_filter)?;
        let outline = extract_source_symbols(lang, &source, &opts).ok()?;
        let rel = display_relative(base_cwd, file);
        let mut file_hits = Vec::new();
        for (line, imp) in outline.imports {
            let imp_low = imp.to_ascii_lowercase();
            if filters.is_empty() || filters.iter().any(|f| imp_low.contains(f)) {
                file_hits.push(format!("{rel}:L{line} {imp}"));
            }
        }
        if file_hits.is_empty() {
            None
        } else {
            Some(file_hits)
        }
    });

    let mut hits = Vec::new();
    for mut fh in per_file {
        hits.append(&mut fh);
        if hits.len() >= limit {
            hits.truncate(limit);
            break;
        }
    }

    format_hit_list("AST imports", meta, hits, limit)
}

fn query_sexpr(
    base_cwd: &Path,
    files: &[PathBuf],
    explicit_lang: Option<LangId>,
    raw_query: Option<&str>,
    limit: usize,
    meta: ScanMeta,
) -> Result<String, String> {
    let query_str = raw_query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "mode 'tree_sitter_query' requires non-empty 'query' S-expression".to_string()
        })?;

    let lang = explicit_lang
        .or_else(|| {
            files.iter().find_map(|f| {
                std::fs::read_to_string(f)
                    .ok()
                    .and_then(|s| LangId::detect_for_file(f, &s))
                    .or_else(|| LangId::from_extension(f))
            })
        })
        .ok_or_else(|| {
            "could not determine target language for 'tree_sitter_query'; pass 'language'"
                .to_string()
        })?;

    let compiled = Query::new(&lang.ts_language(), query_str)
        .map_err(|e| format!("Tree-sitter query compile error ({}): {e}", lang.as_str()))?;
    let capture_names = compiled.capture_names();

    let per_file = map_files_parallel(files, |file| {
        let source = std::fs::read_to_string(file).ok()?;
        if LangId::detect_for_file(file, &source) != Some(lang) {
            return None;
        }
        let tree = parse_source(lang, &source).ok()?;
        let rel = display_relative(base_cwd, file);
        let mut cursor = QueryCursor::new();
        let mut captures = cursor.captures(&compiled, tree.root_node(), source.as_bytes());
        let mut file_hits = Vec::new();
        while let Some((mat, cap_idx)) = captures.next() {
            let cap = mat.captures[*cap_idx];
            let cap_name = capture_names
                .get(cap.index as usize)
                .copied()
                .unwrap_or("match");
            let s = cap.node.start_position();
            let e = cap.node.end_position();
            let text = collapse_single_line(node_text(cap.node, &source), 120);
            file_hits.push(format!(
                "{rel}:L{}:C{}-L{}:C{} @{cap_name} [{}] {text}",
                s.row + 1,
                s.column + 1,
                e.row + 1,
                e.column + 1,
                cap.node.kind()
            ));
            if file_hits.len() >= limit {
                break;
            }
        }
        if file_hits.is_empty() {
            None
        } else {
            Some(file_hits)
        }
    });

    let mut hits = Vec::new();
    for mut fh in per_file {
        hits.append(&mut fh);
        if hits.len() >= limit {
            hits.truncate(limit);
            break;
        }
    }

    format_hit_list(
        &format!("Tree-sitter query ({})", lang.as_str()),
        meta,
        hits,
        limit,
    )
}

fn format_hit_list(
    title: &str,
    meta: ScanMeta,
    hits: Vec<String>,
    limit: usize,
) -> Result<String, String> {
    let mut out = String::new();
    let capped_note = if hits.len() >= limit {
        format!("; results capped at {limit}")
    } else {
        String::new()
    };
    let scan_note = if meta.truncated {
        format!(
            "scanned {} of {} matching files — pass narrower 'paths' or 'language' to cover all",
            meta.scanned, meta.total_matched
        )
    } else {
        format!("{} file(s) scanned", meta.scanned)
    };
    let _ = writeln!(
        out,
        "== {title}: {} match(es) ({scan_note}{capped_note}) ==",
        hits.len()
    );
    for h in hits {
        let _ = writeln!(out, "  {h}");
    }
    Ok(out)
}
