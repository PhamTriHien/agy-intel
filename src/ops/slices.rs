use std::fmt::Write;
use std::path::Path;

use serde_json::Value;

use crate::ast::symbols::{extract_file_symbols, SymbolNode, SymbolOptions};
use crate::util::paths::{display_relative, resolve_cwd, resolve_path};

const MAX_SLICE_ITEMS: usize = 30;
const MAX_SLICE_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub fn execute_read_slices(args: &Value) -> Result<String, String> {
    let cwd = args.get("cwd").and_then(Value::as_str);
    let base_cwd = resolve_cwd(cwd)?;

    let line_ranges = parse_str_list(args.get("lineRanges")).unwrap_or_default();
    let symbols = parse_str_list(args.get("symbols")).unwrap_or_default();

    if line_ranges.is_empty() && symbols.is_empty() {
        return Err("read_slices requires 'lineRanges' and/or 'symbols'".to_string());
    }
    if line_ranges.len() > MAX_SLICE_ITEMS || symbols.len() > MAX_SLICE_ITEMS {
        return Err(format!(
            "read_slices accepts at most {MAX_SLICE_ITEMS} items per list"
        ));
    }

    let mut sections = Vec::new();

    for spec in &line_ranges {
        sections.push(read_line_range_spec(&base_cwd, spec));
    }

    for spec in &symbols {
        sections.push(read_symbol_spec(&base_cwd, spec));
    }

    Ok(sections.join("\n\n"))
}

fn read_line_range_spec(base_cwd: &Path, spec: &str) -> String {
    let Some((raw_path, raw_ranges)) = spec.rsplit_once(':') else {
        return format!("== {spec} [ERROR] ==\n  expected format 'path:start-end[,start2-end2]'");
    };
    if raw_path.trim().is_empty() || !raw_ranges.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return format!("== {spec} [ERROR] ==\n  expected format 'path:start-end[,start2-end2]'");
    }

    let file_path = match resolve_path(Some(&base_cwd.to_string_lossy()), raw_path) {
        Ok(p) => p,
        Err(e) => return format!("== {raw_path} [ERROR] ==\n  {e}"),
    };
    let rel = display_relative(base_cwd, &file_path);

    let lines = match read_utf8_lines(&file_path) {
        Ok(l) => l,
        Err(e) => return format!("== {rel} [ERROR] ==\n  {e}"),
    };

    let mut out = String::new();
    for (idx, token) in raw_ranges.split(',').map(str::trim).filter(|s| !s.is_empty()).enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        match parse_range_token(token) {
            Ok((start, end)) => {
                let total = lines.len();
                if total == 0 {
                    let _ = write!(out, "== {rel} [empty file] ==");
                    continue;
                }
                let s = start.max(1).min(total);
                let e = end.max(s).min(total);
                let _ = writeln!(out, "== {rel} [L{s}-L{e} of {total}] ==");
                for ln in s..=e {
                    let _ = writeln!(out, "{ln:>5}: {}", lines[ln - 1]);
                }
            }
            Err(err) => {
                let _ = write!(out, "== {rel} [{token} ERROR] ==\n  {err}");
            }
        }
    }
    out.trim_end().to_string()
}

fn parse_range_token(token: &str) -> Result<(usize, usize), String> {
    if let Some((a, b)) = token.split_once('-') {
        let start = a
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("invalid start line in '{token}'"))?;
        let end = b
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("invalid end line in '{token}'"))?;
        if start == 0 || end < start {
            return Err(format!("invalid line range '{token}'"));
        }
        Ok((start, end))
    } else {
        let single = token
            .parse::<usize>()
            .map_err(|_| format!("invalid line number '{token}'"))?;
        if single == 0 {
            return Err("line numbers are 1-based".to_string());
        }
        Ok((single, single))
    }
}

fn read_symbol_spec(base_cwd: &Path, spec: &str) -> String {
    let Some((raw_path, raw_syms)) = spec.split_once("::") else {
        return format!("== {spec} [ERROR] ==\n  expected format 'path::sym1[,Type.method]'");
    };
    let file_path = match resolve_path(Some(&base_cwd.to_string_lossy()), raw_path) {
        Ok(p) => p,
        Err(e) => return format!("== {raw_path} [ERROR] ==\n  {e}"),
    };
    let rel = display_relative(base_cwd, &file_path);

    let lines = match read_utf8_lines(&file_path) {
        Ok(l) => l,
        Err(e) => return format!("== {rel} [ERROR] ==\n  {e}"),
    };

    let outline = match extract_file_symbols(&file_path, &SymbolOptions::default()) {
        Ok(o) => o,
        Err(e) => return format!("== {rel} [ERROR] ==\n  {e}"),
    };

    let mut out = String::new();
    for (idx, sym_query) in raw_syms.split(',').map(str::trim).filter(|s| !s.is_empty()).enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if let Some(matched) = find_symbol_in_tree(&outline.symbols, sym_query) {
            let s = matched.start_line.max(1).min(lines.len().max(1));
            let e = matched.end_line.max(s).min(lines.len().max(1));
            let _ = writeln!(
                out,
                "== {rel} :: {} {} [L{s}-L{e}] ==",
                matched.kind, matched.name
            );
            for ln in s..=e {
                if let Some(text) = lines.get(ln - 1) {
                    let _ = writeln!(out, "{ln:>5}: {text}");
                }
            }
        } else {
            let _ = write!(
                out,
                "== {rel} :: {sym_query} [NOT FOUND] ==\n  symbol '{sym_query}' not found in AST"
            );
        }
    }
    out.trim_end().to_string()
}

fn find_symbol_in_tree<'a>(nodes: &'a [SymbolNode], query: &str) -> Option<&'a SymbolNode> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((wanted_parent, wanted_leaf)) = split_qualified_symbol(trimmed) {
        find_qualified_symbol(nodes, wanted_parent, wanted_leaf, None, None)
    } else {
        find_unqualified_symbol(nodes, trimmed)
    }
}

fn find_unqualified_symbol<'a>(nodes: &'a [SymbolNode], wanted: &str) -> Option<&'a SymbolNode> {
    for node in nodes {
        if node.name == wanted {
            return Some(node);
        }
    }
    let wanted_no_gen = strip_generics(wanted);
    for node in nodes {
        if strip_generics(&node.name) == wanted_no_gen {
            return Some(node);
        }
    }
    for node in nodes {
        if let Some(hit) = find_unqualified_symbol(&node.children, wanted) {
            return Some(hit);
        }
    }
    None
}

fn find_qualified_symbol<'a>(
    nodes: &'a [SymbolNode],
    wanted_parent: &str,
    wanted_leaf: &str,
    immediate_parent: Option<&str>,
    qualified_parent: Option<&str>,
) -> Option<&'a SymbolNode> {
    if let Some(imm) = immediate_parent {
        if parent_matches(imm, qualified_parent, wanted_parent) {
            for node in nodes {
                if leaf_matches(&node.name, wanted_leaf) {
                    return Some(node);
                }
            }
        }
    }
    for node in nodes {
        let next_qual = match qualified_parent {
            Some(prefix) => format!("{prefix}.{}", node.name),
            None => node.name.clone(),
        };
        if let Some(hit) = find_qualified_symbol(
            &node.children,
            wanted_parent,
            wanted_leaf,
            Some(&node.name),
            Some(&next_qual),
        ) {
            return Some(hit);
        }
    }
    None
}

fn split_qualified_symbol(query: &str) -> Option<(&str, &str)> {
    let bytes = query.as_bytes();
    let mut depth = 0usize;
    let mut last_sep: Option<(usize, usize)> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'<' => {
                depth += 1;
                i += 1;
            }
            b'>' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b':' if depth == 0 && i + 1 < bytes.len() && bytes[i + 1] == b':' => {
                last_sep = Some((i, 2));
                i += 2;
            }
            b'.' if depth == 0 => {
                last_sep = Some((i, 1));
                i += 1;
            }
            _ => i += 1,
        }
    }
    let (pos, sep_len) = last_sep?;
    let left = query[..pos].trim();
    let right = query[pos + sep_len..].trim();
    if left.is_empty() || right.is_empty() {
        return None;
    }
    Some((left, right))
}

fn leaf_matches(node_name: &str, wanted_leaf: &str) -> bool {
    node_name == wanted_leaf || strip_generics(node_name) == strip_generics(wanted_leaf)
}

fn parent_matches(immediate_parent: &str, qualified_parent: Option<&str>, wanted_parent: &str) -> bool {
    let wanted_norm = wanted_parent.trim().replace("::", ".");
    let wanted_no_gen = strip_generics(wanted_parent);
    let wanted_no_gen_norm = wanted_no_gen.replace("::", ".");

    for stem in container_stems(immediate_parent) {
        let stem_norm = stem.replace("::", ".");
        if stem == wanted_parent
            || stem == wanted_no_gen
            || stem_norm == wanted_norm
            || stem_norm == wanted_no_gen_norm
        {
            return true;
        }
    }

    if let Some(qual) = qualified_parent {
        for stem in container_stems(qual) {
            let stem_norm = stem.replace("::", ".");
            if stem == wanted_parent
                || stem == wanted_no_gen
                || stem_norm == wanted_norm
                || stem_norm == wanted_no_gen_norm
            {
                return true;
            }
        }
    }
    false
}

fn container_stems(name: &str) -> Vec<String> {
    let mut stems = Vec::new();
    push_stem_variants(&mut stems, name);
    if let Some((trait_side, type_side)) = name.split_once(" for ") {
        push_stem_variants(&mut stems, trait_side);
        push_stem_variants(&mut stems, type_side);
    }
    stems
}

fn push_stem_variants(stems: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim().trim_start_matches("impl ").trim();
    if trimmed.is_empty() {
        return;
    }
    push_unique(stems, trimmed.to_string());

    let no_gen = strip_generics(trimmed);
    push_unique(stems, no_gen.clone());

    if let Some((_, tail)) = no_gen.rsplit_once("::") {
        let t = tail.trim();
        if !t.is_empty() {
            push_unique(stems, t.to_string());
        }
    }
    if let Some(lt) = trimmed.find('<') {
        if let Some((_, tail_head)) = trimmed[..lt].rsplit_once("::") {
            let combined = format!("{}{}", tail_head.trim(), &trimmed[lt..]);
            push_unique(stems, combined);
        }
    }
}

fn push_unique(vec: &mut Vec<String>, val: String) {
    if !val.is_empty() && !vec.contains(&val) {
        vec.push(val);
    }
}

fn strip_generics(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '<' => depth += 1,
            '>' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.trim().to_string()
}

fn read_utf8_lines(path: &Path) -> Result<Vec<String>, String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("failed to stat '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("not a regular file: {}", path.display()));
    }
    if meta.len() > MAX_SLICE_FILE_BYTES {
        return Err(format!("file exceeds 2 MiB limit ({} bytes)", meta.len()));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    if bytes.contains(&0) {
        return Err("binary file detected (contains NUL byte)".to_string());
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| "file is not valid UTF-8".to_string())?;
    Ok(text.lines().map(ToOwned::to_owned).collect())
}

fn parse_str_list(val: Option<&Value>) -> Option<Vec<String>> {
    let v = val?;
    if let Some(arr) = v.as_array() {
        return Some(
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        );
    }
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if t.starts_with('[') {
            if let Ok(parsed) = serde_json::from_str::<Vec<String>>(t) {
                return Some(parsed);
            }
        }
        if !t.is_empty() {
            return Some(vec![t.to_string()]);
        }
    }
    None
}
