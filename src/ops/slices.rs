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
        if let Some(matched) = find_symbol_in_tree(&outline.symbols, sym_query, None) {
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

fn find_symbol_in_tree<'a>(
    nodes: &'a [SymbolNode],
    query: &str,
    parent_name: Option<&str>,
) -> Option<&'a SymbolNode> {
    let normalized_q = query.replace("::", ".");
    for node in nodes {
        if node.name == query {
            return Some(node);
        }
        if let Some(parent) = parent_name {
            let dot_qual = format!("{parent}.{}", node.name);
            if dot_qual == normalized_q || parent.ends_with(&format!(" {}", query.split('.').next().unwrap_or(""))) && node.name == query.rsplit('.').next().unwrap_or("") {
                return Some(node);
            }
        }
        if let Some(child_hit) = find_symbol_in_tree(&node.children, query, Some(&node.name)) {
            return Some(child_hit);
        }
    }
    None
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
