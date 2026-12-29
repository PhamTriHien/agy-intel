use std::fmt::Write;
use std::path::Path;

use tree_sitter::{Node, Parser};

use crate::ast::languages::LangId;
use crate::util::paths::display_relative;

const MAX_SIGNATURE_CHARS: usize = 140;
const MAX_SYNTAX_ERRORS_PER_FILE: usize = 15;

#[derive(Debug, Clone)]
pub struct SymbolOptions {
    pub kinds: Vec<String>,
    pub include_signatures: bool,
    pub include_imports: bool,
    pub include_errors: bool,
}

impl Default for SymbolOptions {
    fn default() -> Self {
        Self {
            kinds: Vec::new(),
            include_signatures: true,
            include_imports: false,
            include_errors: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SymbolNode {
    pub kind: &'static str,
    pub name: String,
    pub start_line: usize,
    pub end_line: usize,
    pub signature: String,
    pub children: Vec<SymbolNode>,
}

#[derive(Debug, Clone)]
pub struct SyntaxIssue {
    pub line: usize,
    pub col: usize,
    pub kind: &'static str,
    pub snippet: String,
}

#[derive(Debug, Clone)]
pub struct FileOutline {
    pub lang: LangId,
    pub total_lines: usize,
    pub imports: Vec<(usize, String)>,
    pub symbols: Vec<SymbolNode>,
    pub errors: Vec<SyntaxIssue>,
}

pub fn parse_source(lang: LangId, source: &str) -> Result<tree_sitter::Tree, String> {
    let mut parser = Parser::new();
    parser
        .set_language(&lang.ts_language())
        .map_err(|e| format!("failed to load Tree-sitter grammar for {}: {e}", lang.as_str()))?;
    parser
        .parse(source, None)
        .ok_or_else(|| format!("Tree-sitter parse returned None for {}", lang.as_str()))
}

pub fn extract_file_symbols(path: &Path, opts: &SymbolOptions) -> Result<FileOutline, String> {
    if LangId::from_extension(path).is_none() {
        return Err(format!(
            "unsupported file extension for Tree-sitter AST: {}",
            path.display()
        ));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    let source = std::str::from_utf8(&bytes)
        .map_err(|_| format!("non-UTF-8 source file: {}", path.display()))?;
    let lang = LangId::detect_for_file(path, source).ok_or_else(|| {
        format!(
            "unsupported file extension for Tree-sitter AST: {}",
            path.display()
        )
    })?;
    extract_source_symbols(lang, source, opts)
}

pub fn extract_source_symbols(
    lang: LangId,
    source: &str,
    opts: &SymbolOptions,
) -> Result<FileOutline, String> {
    let tree = parse_source(lang, source)?;
    let root = tree.root_node();
    let total_lines = source.lines().count().max(1);

    let mut imports = Vec::new();
    let mut symbols = Vec::new();
    collect_nodes(lang, root, source, opts.include_imports, &mut imports, &mut symbols);

    if !opts.kinds.is_empty() {
        let normalized: Vec<String> = opts
            .kinds
            .iter()
            .map(|k| normalize_kind_filter(k))
            .collect();
        symbols = filter_symbols(symbols, &normalized);
    }

    let mut errors = Vec::new();
    if opts.include_errors && root.has_error() {
        collect_syntax_errors(root, source, &mut errors);
    }

    Ok(FileOutline {
        lang,
        total_lines,
        imports,
        symbols,
        errors,
    })
}

pub fn format_outlines(
    base_cwd: &Path,
    items: &[(std::path::PathBuf, Result<FileOutline, String>)],
    opts: &SymbolOptions,
) -> String {
    let mut out = String::new();
    for (idx, (path, result)) in items.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let rel = display_relative(base_cwd, path);
        match result {
            Ok(outline) => {
                let err_badge = if outline.errors.is_empty() {
                    String::new()
                } else {
                    format!(", {} syntax error(s)", outline.errors.len())
                };
                let _ = writeln!(
                    out,
                    "== {} [{}, {} lines{}] ==",
                    rel,
                    outline.lang.as_str(),
                    outline.total_lines,
                    err_badge
                );
                if opts.include_imports && !outline.imports.is_empty() {
                    for (line, imp) in &outline.imports {
                        let _ = writeln!(out, "  import (L{line}): {imp}");
                    }
                }
                if outline.symbols.is_empty() {
                    let _ = writeln!(out, "  (no matching AST symbols)");
                } else {
                    for sym in &outline.symbols {
                        write_symbol_node(&mut out, sym, 1, opts.include_signatures);
                    }
                }
                if opts.include_errors && !outline.errors.is_empty() {
                    for issue in &outline.errors {
                        let _ = writeln!(
                            out,
                            "  ! syntax {} at L{}:C{} -> {}",
                            issue.kind, issue.line, issue.col, issue.snippet
                        );
                    }
                }
            }
            Err(err) => {
                let _ = writeln!(out, "== {rel} [ERROR] ==\n  {err}");
            }
        }
    }
    out
}

fn write_symbol_node(out: &mut String, node: &SymbolNode, depth: usize, include_sig: bool) {
    let indent = "  ".repeat(depth);
    if include_sig && !node.signature.is_empty() && node.signature != node.name {
        let _ = writeln!(
            out,
            "{indent}{} {} (L{}-L{}): {}",
            node.kind, node.name, node.start_line, node.end_line, node.signature
        );
    } else {
        let _ = writeln!(
            out,
            "{indent}{} {} (L{}-L{})",
            node.kind, node.name, node.start_line, node.end_line
        );
    }
    for child in &node.children {
        write_symbol_node(out, child, depth + 1, include_sig);
    }
}

fn normalize_kind_filter(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "function" | "func" | "def" | "fn" => "fn".to_string(),
        "constructor" | "ctor" => "ctor".to_string(),
        "module" | "namespace" | "mod" => "mod".to_string(),
        "typedef" | "alias" | "type" => "type".to_string(),
        "constant" | "static" | "var" | "const" => "const".to_string(),
        other => other.to_string(),
    }
}

fn filter_symbols(nodes: Vec<SymbolNode>, allowed: &[String]) -> Vec<SymbolNode> {
    let mut kept = Vec::new();
    for mut node in nodes {
        node.children = filter_symbols(node.children, allowed);
        let self_matches = allowed.iter().any(|k| k == node.kind);
        if self_matches || !node.children.is_empty() {
            kept.push(node);
        }
    }
    kept
}

fn collect_nodes(
    lang: LangId,
    parent: Node,
    source: &str,
    include_imports: bool,
    imports: &mut Vec<(usize, String)>,
    out: &mut Vec<SymbolNode>,
) {
    let mut cursor = parent.walk();
    let children: Vec<Node> = parent.named_children(&mut cursor).collect();
    let mut i = 0usize;
    while i < children.len() {
        let node = children[i];
        let kind = node.kind();

        if is_import_node(lang, kind) {
            if include_imports {
                let line = node.start_position().row + 1;
                let text = collapse_single_line(node_text(node, source), MAX_SIGNATURE_CHARS);
                if !text.is_empty() {
                    imports.push((line, text));
                }
            }
            i += 1;
            continue;
        }

        // Dart places signature and function_body as adjacent siblings inside class_body or top-level
        if lang == LangId::Dart && is_dart_signature_kind(kind) {
            let mut end_line = node.end_position().row + 1;
            if i + 1 < children.len() && children[i + 1].kind() == "function_body" {
                end_line = children[i + 1].end_position().row + 1;
                i += 1;
            }
            if let Some(sym) = build_dart_signature_symbol(node, end_line, source) {
                out.push(sym);
            }
            i += 1;
            continue;
        }

        if let Some(mut sym) = classify_symbol(lang, node, source) {
            if let Some(body) = find_body_container(lang, node) {
                let mut discarded_imports = Vec::new();
                collect_nodes(
                    lang,
                    body,
                    source,
                    false,
                    &mut discarded_imports,
                    &mut sym.children,
                );
            }
            out.push(sym);
            i += 1;
            continue;
        }

        if is_transparent_wrapper(lang, kind) {
            collect_nodes(lang, node, source, include_imports, imports, out);
        }
        i += 1;
    }
}

fn is_import_node(lang: LangId, kind: &str) -> bool {
    match lang {
        LangId::Rust => kind == "use_declaration",
        LangId::TypeScript | LangId::Tsx | LangId::JavaScript => kind == "import_statement",
        LangId::Python => matches!(kind, "import_statement" | "import_from_statement"),
        LangId::Java => kind == "import_declaration",
        LangId::C | LangId::Cpp => kind == "preproc_include",
        LangId::Go => kind == "import_declaration",
        LangId::Dart => matches!(
            kind,
            "import_or_export" | "library_import" | "import_specification"
        ),
    }
}

fn is_transparent_wrapper(lang: LangId, kind: &str) -> bool {
    match lang {
        LangId::TypeScript | LangId::Tsx | LangId::JavaScript => {
            matches!(kind, "export_statement" | "ambient_declaration" | "program")
        }
        LangId::C | LangId::Cpp => matches!(
            kind,
            "linkage_specification"
                | "declaration_list"
                | "field_declaration_list"
                | "preproc_ifdef"
                | "preproc_if"
                | "preproc_else"
                | "preproc_elif"
        ),
        LangId::Go => kind == "type_declaration",
        LangId::Dart => matches!(
            kind,
            "class_member_definition" | "declaration" | "top_level_definition"
        ),
        _ => false,
    }
}

fn is_dart_signature_kind(kind: &str) -> bool {
    matches!(
        kind,
        "function_signature"
            | "method_signature"
            | "getter_signature"
            | "setter_signature"
            | "constructor_signature"
            | "factory_constructor_signature"
            | "constant_constructor_signature"
    )
}

fn build_dart_signature_symbol(sig_node: Node, end_line: usize, source: &str) -> Option<SymbolNode> {
    let sym_kind = if sig_node.kind().contains("constructor") {
        "ctor"
    } else if sig_node.parent().is_some_and(|p| p.kind() != "program") {
        "method"
    } else {
        "fn"
    };
    let name = extract_dart_callable_name(sig_node, source)?;
    let start_line = sig_node.start_position().row + 1;
    let signature = extract_signature_header(sig_node, source);
    Some(SymbolNode {
        kind: sym_kind,
        name,
        start_line,
        end_line: end_line.max(start_line),
        signature,
        children: Vec::new(),
    })
}

fn extract_dart_callable_name(node: Node, source: &str) -> Option<String> {
    if let Some(name_node) = node.child_by_field_name("name") {
        let s = collapse_single_line(node_text(name_node, source), 80);
        if !s.is_empty() {
            return Some(s);
        }
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        let ck = child.kind();
        if matches!(
            ck,
            "function_body"
                | "formal_parameter_list"
                | "type_identifier"
                | "type_arguments"
                | "nullable_type"
                | "void_type"
        ) {
            continue;
        }
        if ck == "identifier" {
            let s = collapse_single_line(node_text(child, source), 80);
            if !s.is_empty() {
                return Some(s);
            }
        }
        if ck.contains("signature") {
            if let Some(found) = extract_dart_callable_name(child, source) {
                return Some(found);
            }
        }
    }
    None
}

pub fn classify_symbol(lang: LangId, node: Node, source: &str) -> Option<SymbolNode> {
    let kind = node.kind();
    let start_line = node.start_position().row + 1;
    let end_line = node.end_position().row + 1;

    match lang {
        LangId::Rust => classify_rust(node, kind, start_line, end_line, source),
        LangId::TypeScript | LangId::Tsx | LangId::JavaScript => {
            classify_ts_js(node, kind, start_line, end_line, source)
        }
        LangId::Python => classify_python(node, kind, start_line, end_line, source),
        LangId::Java => classify_java(node, kind, start_line, end_line, source),
        LangId::C | LangId::Cpp => classify_c_cpp(node, kind, start_line, end_line, source),
        LangId::Go => classify_go(node, kind, start_line, end_line, source),
        LangId::Dart => classify_dart(node, kind, start_line, end_line, source),
    }
}

fn classify_rust(
    node: Node,
    kind: &str,
    start_line: usize,
    end_line: usize,
    source: &str,
) -> Option<SymbolNode> {
    let sym_kind = match kind {
        "function_item" | "function_signature_item" => {
            let is_impl_or_trait_method = node.parent().is_some_and(|p| {
                p.kind() == "declaration_list"
                    && p.parent()
                        .is_some_and(|gp| matches!(gp.kind(), "impl_item" | "trait_item"))
            });
            if is_impl_or_trait_method {
                "method"
            } else {
                "fn"
            }
        }
        "struct_item" => "struct",
        "enum_item" => "enum",
        "trait_item" => "trait",
        "impl_item" => "impl",
        "type_item" => "type",
        "mod_item" => "mod",
        "const_item" | "static_item" => "const",
        "macro_definition" => "macro",
        _ => return None,
    };

    let name = if kind == "impl_item" {
        extract_rust_impl_name(node, source)
    } else {
        field_or_ident_name(node, "name", source)?
    };

    Some(SymbolNode {
        kind: sym_kind,
        name,
        start_line,
        end_line,
        signature: extract_signature_header(node, source),
        children: Vec::new(),
    })
}

fn extract_rust_impl_name(node: Node, source: &str) -> String {
    let ty = node
        .child_by_field_name("type")
        .map(|n| collapse_single_line(node_text(n, source), 80))
        .unwrap_or_else(|| "impl".to_string());
    if let Some(tr) = node.child_by_field_name("trait") {
        let tr_name = collapse_single_line(node_text(tr, source), 60);
        format!("{tr_name} for {ty}")
    } else {
        ty
    }
}

fn classify_ts_js(
    node: Node,
    kind: &str,
    start_line: usize,
    end_line: usize,
    source: &str,
) -> Option<SymbolNode> {
    match kind {
        "function_declaration" | "function_signature" | "generator_function_declaration" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "fn",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "class_declaration" | "abstract_class_declaration" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "class",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "interface_declaration" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "interface",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "type_alias_declaration" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "type",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "enum_declaration" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "enum",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "method_definition" | "method_signature" | "abstract_method_signature" => {
            let name = field_or_ident_name(node, "name", source)?;
            let sk = if name == "constructor" { "ctor" } else { "method" };
            Some(make_leaf(
                sk,
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "internal_module" | "module" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "mod",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "lexical_declaration" | "variable_declaration" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "variable_declarator" {
                    let name = field_or_ident_name(child, "name", source)?;
                    let val_kind = child
                        .child_by_field_name("value")
                        .map(|v| v.kind())
                        .unwrap_or("");
                    let sk = if matches!(
                        val_kind,
                        "arrow_function" | "function_expression" | "generator_function"
                    ) {
                        "fn"
                    } else {
                        "const"
                    };
                    return Some(make_leaf(
                        sk,
                        name,
                        start_line,
                        end_line,
                        extract_signature_header(node, source),
                    ));
                }
            }
            None
        }
        _ => None,
    }
}

fn classify_python(
    node: Node,
    kind: &str,
    start_line: usize,
    end_line: usize,
    source: &str,
) -> Option<SymbolNode> {
    match kind {
        "decorated_definition" => {
            let inner = node.child_by_field_name("definition")?;
            let mut sym = classify_python(inner, inner.kind(), start_line, end_line, source)?;
            sym.start_line = start_line;
            sym.end_line = end_line;
            Some(sym)
        }
        "function_definition" => {
            let name = field_or_ident_name(node, "name", source)?;
            let is_method = node.parent().is_some_and(|p| {
                p.kind() == "block"
                    && p.parent().is_some_and(|gp| gp.kind() == "class_definition")
            });
            let sk = if is_method { "method" } else { "fn" };
            Some(make_leaf(
                sk,
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "class_definition" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "class",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        _ => None,
    }
}

fn classify_java(
    node: Node,
    kind: &str,
    start_line: usize,
    end_line: usize,
    source: &str,
) -> Option<SymbolNode> {
    let sym_kind = match kind {
        "class_declaration" => "class",
        "interface_declaration" | "annotation_type_declaration" => "interface",
        "enum_declaration" => "enum",
        "record_declaration" => "struct",
        "method_declaration" => "method",
        "constructor_declaration" | "compact_constructor_declaration" => "ctor",
        _ => return None,
    };
    let name = field_or_ident_name(node, "name", source)?;
    Some(make_leaf(
        sym_kind,
        name,
        start_line,
        end_line,
        extract_signature_header(node, source),
    ))
}

fn classify_c_cpp(
    node: Node,
    kind: &str,
    start_line: usize,
    end_line: usize,
    source: &str,
) -> Option<SymbolNode> {
    match kind {
        "template_declaration" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() != "template_parameter_list" {
                    if let Some(mut sym) =
                        classify_c_cpp(child, child.kind(), start_line, end_line, source)
                    {
                        sym.start_line = start_line;
                        sym.end_line = end_line;
                        return Some(sym);
                    }
                }
            }
            None
        }
        "function_definition" => {
            let decl = node.child_by_field_name("declarator")?;
            let name = extract_c_declarator_name(decl, source)?;
            let in_class = node
                .parent()
                .is_some_and(|p| p.kind() == "field_declaration_list");
            let sk = if in_class { "method" } else { "fn" };
            Some(make_leaf(
                sk,
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "field_declaration" => {
            let decl = node.child_by_field_name("declarator")?;
            if !contains_function_declarator(decl) {
                return None;
            }
            let name = extract_c_declarator_name(decl, source)?;
            Some(make_leaf(
                "method",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "struct_specifier" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "struct",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "class_specifier" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "class",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "enum_specifier" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "enum",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "namespace_definition" => {
            let name = field_or_ident_name(node, "name", source)
                .unwrap_or_else(|| "anonymous".to_string());
            Some(make_leaf(
                "mod",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "type_definition" | "alias_declaration" => {
            let name = if let Some(d) = node.child_by_field_name("declarator") {
                extract_c_declarator_name(d, source)?
            } else {
                field_or_ident_name(node, "name", source)?
            };
            Some(make_leaf(
                "type",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "preproc_function_def" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "macro",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        _ => None,
    }
}

fn contains_function_declarator(node: Node) -> bool {
    if node.kind() == "function_declarator" {
        return true;
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if contains_function_declarator(child) {
            return true;
        }
    }
    false
}

fn extract_c_declarator_name(node: Node, source: &str) -> Option<String> {
    match node.kind() {
        "identifier"
        | "field_identifier"
        | "type_identifier"
        | "destructor_name"
        | "operator_name" => Some(collapse_single_line(node_text(node, source), 80)),
        "qualified_identifier" | "template_function" => {
            Some(collapse_single_line(node_text(node, source), 80))
        }
        _ => {
            if let Some(inner) = node.child_by_field_name("declarator") {
                if let Some(name) = extract_c_declarator_name(inner, source) {
                    return Some(name);
                }
            }
            if let Some(inner) = node.child_by_field_name("name") {
                if let Some(name) = extract_c_declarator_name(inner, source) {
                    return Some(name);
                }
            }
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() != "parameter_list" {
                    if let Some(name) = extract_c_declarator_name(child, source) {
                        return Some(name);
                    }
                }
            }
            None
        }
    }
}

fn classify_go(
    node: Node,
    kind: &str,
    start_line: usize,
    end_line: usize,
    source: &str,
) -> Option<SymbolNode> {
    match kind {
        "function_declaration" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "fn",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "method_declaration" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "method",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "type_spec" | "type_alias" => {
            let name = field_or_ident_name(node, "name", source)?;
            let ty_kind = node
                .child_by_field_name("type")
                .map(|t| t.kind())
                .unwrap_or("");
            let sk = match ty_kind {
                "struct_type" => "struct",
                "interface_type" => "interface",
                _ => "type",
            };
            Some(make_leaf(
                sk,
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        _ => None,
    }
}

fn classify_dart(
    node: Node,
    kind: &str,
    start_line: usize,
    end_line: usize,
    source: &str,
) -> Option<SymbolNode> {
    match kind {
        "class_definition" | "extension_type_declaration" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "class",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "function_declaration" => {
            let name = extract_dart_callable_name(node, source)?;
            Some(make_leaf(
                "fn",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "method_declaration" => {
            let name = extract_dart_callable_name(node, source)?;
            let is_ctor = {
                let mut c = node.walk();
                let mut found_ctor = false;
                for ch in node.named_children(&mut c) {
                    if ch.kind().contains("constructor") {
                        found_ctor = true;
                        break;
                    }
                }
                found_ctor
            };
            Some(make_leaf(
                if is_ctor { "ctor" } else { "method" },
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "mixin_declaration" => {
            let name = find_first_identifier(node, source)?;
            Some(make_leaf(
                "mixin",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "extension_declaration" => {
            let name =
                find_first_identifier(node, source).unwrap_or_else(|| "extension".to_string());
            Some(make_leaf(
                "extension",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "enum_declaration" => {
            let name = field_or_ident_name(node, "name", source)?;
            Some(make_leaf(
                "enum",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "type_alias" => {
            let name = find_first_identifier(node, source)?;
            Some(make_leaf(
                "type",
                name,
                start_line,
                end_line,
                extract_signature_header(node, source),
            ))
        }
        "lambda_expression" => {
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if is_dart_signature_kind(child.kind()) {
                    return build_dart_signature_symbol(child, end_line, source);
                }
            }
            None
        }
        _ => None,
    }
}

fn find_body_container<'a>(lang: LangId, node: Node<'a>) -> Option<Node<'a>> {
    let target = if node.kind() == "decorated_definition" {
        node.child_by_field_name("definition")?
    } else if node.kind() == "template_declaration" {
        let mut c = node.walk();
        let mut found = None;
        for ch in node.named_children(&mut c) {
            if ch.kind() != "template_parameter_list" {
                found = Some(ch);
                break;
            }
        }
        found?
    } else {
        node
    };

    if let Some(body) = target.child_by_field_name("body") {
        if is_container_body_kind(lang, body.kind()) {
            return Some(body);
        }
    }
    let mut cursor = target.walk();
    let mut found_body = None;
    for ch in target.named_children(&mut cursor) {
        if is_container_body_kind(lang, ch.kind()) {
            found_body = Some(ch);
            break;
        }
    }
    found_body
}

fn is_container_body_kind(lang: LangId, kind: &str) -> bool {
    match lang {
        LangId::Rust => kind == "declaration_list",
        LangId::TypeScript | LangId::Tsx | LangId::JavaScript => {
            matches!(kind, "class_body" | "interface_body" | "object_type" | "statement_block")
        }
        LangId::Python => kind == "block",
        LangId::Java => matches!(
            kind,
            "class_body" | "interface_body" | "enum_body" | "record_declaration_body"
        ),
        LangId::C | LangId::Cpp => matches!(kind, "field_declaration_list" | "declaration_list"),
        LangId::Go => false,
        LangId::Dart => matches!(kind, "class_body" | "extension_body"),
    }
}

fn make_leaf(
    kind: &'static str,
    name: String,
    start_line: usize,
    end_line: usize,
    signature: String,
) -> SymbolNode {
    SymbolNode {
        kind,
        name,
        start_line,
        end_line,
        signature,
        children: Vec::new(),
    }
}

fn field_or_ident_name(node: Node, field: &str, source: &str) -> Option<String> {
    if let Some(f) = node.child_by_field_name(field) {
        let s = collapse_single_line(node_text(f, source), 80);
        if !s.is_empty() {
            return Some(s);
        }
    }
    find_first_identifier(node, source)
}

fn find_first_identifier(node: Node, source: &str) -> Option<String> {
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        let k = child.kind();
        if k == "identifier"
            || k == "type_identifier"
            || k == "property_identifier"
            || k == "field_identifier"
        {
            let s = collapse_single_line(node_text(child, source), 80);
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

fn extract_signature_header(node: Node, source: &str) -> String {
    let raw = node_text(node, source);
    let mut cut_end = raw.len();
    for (idx, ch) in raw.char_indices() {
        if ch == '{' || ch == '\n' || ch == ';' {
            cut_end = idx;
            break;
        }
    }
    let slice = raw[..cut_end].trim().trim_end_matches(':').trim();
    collapse_single_line(slice, MAX_SIGNATURE_CHARS)
}

pub fn node_text<'a>(node: Node, source: &'a str) -> &'a str {
    let range = node.byte_range();
    let start = range.start.min(source.len());
    let end = range.end.min(source.len());
    if start <= end && source.is_char_boundary(start) && source.is_char_boundary(end) {
        &source[start..end]
    } else {
        ""
    }
}

pub fn collapse_single_line(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let truncated: String = collapsed.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{truncated}...")
    }
}

fn collect_syntax_errors(node: Node, source: &str, out: &mut Vec<SyntaxIssue>) {
    if out.len() >= MAX_SYNTAX_ERRORS_PER_FILE {
        return;
    }
    if node.is_missing() {
        let pos = node.start_position();
        out.push(SyntaxIssue {
            line: pos.row + 1,
            col: pos.column + 1,
            kind: "MISSING",
            snippet: node.kind().to_string(),
        });
        return;
    }
    if node.is_error() {
        let pos = node.start_position();
        let snippet = collapse_single_line(node_text(node, source), 60);
        out.push(SyntaxIssue {
            line: pos.row + 1,
            col: pos.column + 1,
            kind: "ERROR",
            snippet: if snippet.is_empty() {
                "<unexpected token>".to_string()
            } else {
                snippet
            },
        });
        return;
    }
    if !node.has_error() {
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_syntax_errors(child, source, out);
        if out.len() >= MAX_SYNTAX_ERRORS_PER_FILE {
            break;
        }
    }
}
