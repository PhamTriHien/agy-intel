use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use globset::{GlobBuilder, GlobMatcher};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{
    BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind, SinkMatch,
};
use ignore::WalkBuilder;
use serde::Deserialize;
use serde_json::Value;

use crate::util::paths::{
    display_relative, is_drive_or_fs_root, normalize_existing_path, resolve_cwd, resolve_path,
    strip_verbatim_prefix,
};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_SEARCH_FILE_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_MAX_RESULTS: usize = 60;
const MAX_RESULTS_CAP: usize = 200;

const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "build",
    "dist",
    ".dart_tool",
    ".gradle",
    ".idea",
    ".next",
    "__pycache__",
    ".venv",
    "venv",
];

const DEFAULT_SKIPPED_LOCKFILES: &[&str] = &[
    "cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "composer.lock",
    "gemfile.lock",
    "poetry.lock",
    "pubspec.lock",
];

const ALLOWED_GIT_SUBCOMMANDS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "branch",
    "rev-parse",
    "ls-files",
    "blame",
    "shortlog",
    "describe",
    "tag",
    "remote",
];

#[derive(Debug, Clone, Deserialize)]
pub struct SearchQuery {
    #[serde(rename = "type")]
    pub query_type: String,
    pub pattern: String,
    pub path: Option<String>,
    pub glob: Option<String>,
    #[serde(rename = "fileType")]
    pub file_type: Option<String>,
    pub multiline: Option<bool>,
    #[serde(rename = "outputMode")]
    pub output_mode: Option<String>,
    #[serde(rename = "sortBy")]
    pub sort_by: Option<String>,
    #[serde(rename = "caseSensitive")]
    pub case_sensitive: Option<bool>,
    #[serde(rename = "contextLines")]
    pub context_lines: Option<usize>,
    #[serde(rename = "maxResults")]
    pub max_results: Option<usize>,
    #[serde(rename = "includeIgnored")]
    pub include_ignored: Option<bool>,
}

type WalkCacheKey = (PathBuf, bool);
type WalkCacheMap = HashMap<WalkCacheKey, Arc<Vec<PathBuf>>>;

pub async fn execute_batch_search(args: &Value) -> Result<String, String> {
    let cwd = args.get("cwd").and_then(Value::as_str);
    let base_cwd = resolve_cwd(cwd)?;

    let raw_queries = args
        .get("queries")
        .ok_or_else(|| "missing required 'queries' array".to_string())?;
    let queries: Vec<SearchQuery> = if let Some(s) = raw_queries.as_str() {
        serde_json::from_str(s)
            .map_err(|e| format!("failed to parse stringified 'queries' JSON: {e}"))?
    } else {
        serde_json::from_value(raw_queries.clone())
            .map_err(|e| format!("invalid 'queries' array: {e}"))?
    };

    if queries.is_empty() {
        return Err("'queries' must contain at least 1 query".to_string());
    }
    if queries.len() > 20 {
        return Err("'queries' accepts at most 20 queries per call".to_string());
    }

    let mut unique_walk_roots: HashSet<WalkCacheKey> = HashSet::new();
    for q in &queries {
        if q.query_type.trim().eq_ignore_ascii_case("git") {
            continue;
        }
        let candidate_root = match q.path.as_deref() {
            Some(p) if !p.trim().is_empty() => {
                match resolve_path(Some(&base_cwd.to_string_lossy()), p) {
                    Ok(r) if r.exists() => r,
                    _ => continue,
                }
            }
            _ => base_cwd.clone(),
        };
        if candidate_root.is_dir() && !is_drive_or_fs_root(&candidate_root) {
            let inc_ign = q.include_ignored.unwrap_or(false);
            unique_walk_roots.insert((normalize_existing_path(&candidate_root), inc_ign));
        }
    }

    let mut walk_handles = Vec::with_capacity(unique_walk_roots.len());
    for (root, inc_ign) in unique_walk_roots {
        walk_handles.push(tokio::task::spawn_blocking(move || {
            let files = walk_directory_parallel(&root, inc_ign);
            ((root, inc_ign), Arc::new(files))
        }));
    }

    let mut walk_cache_map: WalkCacheMap = HashMap::new();
    for wh in walk_handles {
        if let Ok((key, files)) = wh.await {
            walk_cache_map.insert(key, files);
        }
    }
    let walk_cache = Arc::new(walk_cache_map);

    let mut handles = Vec::with_capacity(queries.len());
    for (idx, q) in queries.into_iter().enumerate() {
        let cwd_clone = base_cwd.clone();
        let cache_clone = Arc::clone(&walk_cache);
        handles.push(tokio::spawn(async move {
            run_single_query(idx + 1, &cwd_clone, q, cache_clone).await
        }));
    }

    let mut out = String::new();
    for (idx, h) in handles.into_iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        match h.await {
            Ok(section) => out.push_str(&section),
            Err(join_err) => {
                let _ = write!(out, "## Query {} [ERROR]\n  task panicked: {join_err}", idx + 1);
            }
        }
    }

    Ok(out)
}

async fn run_single_query(
    index: usize,
    base_cwd: &Path,
    q: SearchQuery,
    walk_cache: Arc<WalkCacheMap>,
) -> String {
    let qtype = q.query_type.trim().to_ascii_lowercase();
    let header = format!("## Query {index} [{qtype}] {}", q.pattern.trim());

    let target_root = match q.path.as_deref() {
        Some(p) if !p.trim().is_empty() => {
            match resolve_path(Some(&base_cwd.to_string_lossy()), p) {
                Ok(resolved) => {
                    if !resolved.exists() {
                        return format!("{header}\n  [ERROR] path does not exist: {}", resolved.display());
                    }
                    resolved
                }
                Err(e) => return format!("{header}\n  [ERROR] {e}"),
            }
        }
        _ => base_cwd.to_path_buf(),
    };

    if qtype == "git" {
        return match run_readonly_git(&target_root, &q.pattern).await {
            Ok(body) => format!("{header}\n{body}"),
            Err(err) => format!("{header}\n  [ERROR] {err}"),
        };
    }

    if target_root.is_dir() && is_drive_or_fs_root(&target_root) {
        return format!(
            "{header}\n  [ERROR] refusing unbounded filesystem-root scan ({}); pass 'cwd' or per-query 'path'",
            target_root.display()
        );
    }

    let inc_ign = q.include_ignored.unwrap_or(false);
    let prewalked = if target_root.is_dir() {
        walk_cache
            .get(&(normalize_existing_path(&target_root), inc_ign))
            .cloned()
    } else {
        None
    };

    let base_owned = base_cwd.to_path_buf();
    let res = tokio::task::spawn_blocking(move || {
        let slice_opt = prewalked.as_deref().map(Vec::as_slice);
        match qtype.as_str() {
            "text" => run_grep_query(&base_owned, &target_root, &q, true, slice_opt),
            "regex" => run_grep_query(&base_owned, &target_root, &q, false, slice_opt),
            "glob" => run_glob_query(&base_owned, &target_root, &q, slice_opt),
            "fuzzy" => run_fuzzy_query(&base_owned, &target_root, &q, slice_opt),
            other => Err(format!(
                "unsupported query type '{other}'; expected: text, regex, glob, fuzzy, git"
            )),
        }
    })
    .await;

    match res {
        Ok(Ok(body)) => format!("{header}\n{body}"),
        Ok(Err(err)) => format!("{header}\n  [ERROR] {err}"),
        Err(e) => format!("{header}\n  [ERROR] worker error: {e}"),
    }
}

fn run_grep_query(
    base_cwd: &Path,
    target_root: &Path,
    q: &SearchQuery,
    is_literal: bool,
    prewalked: Option<&[PathBuf]>,
) -> Result<String, String> {
    if q.pattern.is_empty() {
        return Err("pattern cannot be empty for text/regex query".to_string());
    }
    let max_results = q
        .max_results
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .clamp(1, MAX_RESULTS_CAP);
    let case_sensitive = q.case_sensitive.unwrap_or(true);
    let multiline = q.multiline.unwrap_or(false);
    let ctx_lines = q.context_lines.unwrap_or(0).min(10);
    let output_mode = q
        .output_mode
        .as_deref()
        .unwrap_or("content")
        .trim()
        .to_ascii_lowercase();

    let regex_pat = if is_literal {
        regex::escape(&q.pattern)
    } else {
        q.pattern.clone()
    };

    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(!case_sensitive)
        .multi_line(multiline)
        .build(&regex_pat)
        .map_err(|e| format!("invalid search pattern '{}': {e}", q.pattern))?;

    let glob_filter = match q.glob.as_deref() {
        Some(g) if !g.trim().is_empty() => Some(compile_glob(g, false)?),
        _ => None,
    };

    let explicit_file_or_glob = target_root.is_file() || glob_filter.is_some();
    let files = filter_candidate_files(
        target_root,
        prewalked,
        q.include_ignored.unwrap_or(false),
        glob_filter.as_ref(),
        q.file_type.as_deref(),
        !explicit_file_or_glob,
    );

    let mut searcher = SearcherBuilder::new()
        .binary_detection(BinaryDetection::quit(b'\x00'))
        .line_number(true)
        .multi_line(multiline)
        .before_context(if output_mode == "content" { ctx_lines } else { 0 })
        .after_context(if output_mode == "content" { ctx_lines } else { 0 })
        .build();

    let mut rendered_lines = Vec::new();
    let mut total_matches = 0usize;

    for file in files {
        if rendered_lines.len() >= max_results {
            break;
        }
        let rel = display_relative(base_cwd, &file);
        let remaining = max_results.saturating_sub(rendered_lines.len());
        let count_only = output_mode == "count" || output_mode == "files_with_matches";
        let mut sink = CollectSink {
            rel_path: &rel,
            max_hits: remaining,
            hit_count: 0,
            lines: Vec::new(),
            count_only,
        };

        if searcher.search_path(&matcher, &file, &mut sink).is_err() {
            continue;
        }

        if sink.hit_count > 0 {
            total_matches += sink.hit_count;
            match output_mode.as_str() {
                "files_with_matches" => rendered_lines.push(format!("  {rel}")),
                "count" => rendered_lines.push(format!("  {rel}: {}", sink.hit_count)),
                _ => rendered_lines.extend(sink.lines),
            }
        }
    }

    if rendered_lines.is_empty() {
        return Ok("  (no matches)".to_string());
    }

    let mut out = rendered_lines.join("\n");
    if rendered_lines.len() >= max_results {
        let _ = write!(out, "\n  ... (capped at {max_results} entries; {total_matches} matches seen)");
    }
    Ok(out)
}

struct CollectSink<'a> {
    rel_path: &'a str,
    max_hits: usize,
    hit_count: usize,
    lines: Vec<String>,
    count_only: bool,
}

impl Sink for CollectSink<'_> {
    type Error = std::io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, Self::Error> {
        self.hit_count += 1;
        if self.count_only {
            return Ok(true);
        }
        let base_line = mat.line_number().unwrap_or(1);
        let raw = String::from_utf8_lossy(mat.bytes());
        for (offset, text_line) in raw.lines().enumerate() {
            let ln = base_line + offset as u64;
            self.lines.push(format!(
                "  {}:L{ln}: {}",
                self.rel_path,
                truncate_line(text_line, 220)
            ));
            if self.lines.len() >= self.max_hits {
                return Ok(false);
            }
        }
        Ok(self.lines.len() < self.max_hits)
    }

    fn context(
        &mut self,
        _searcher: &Searcher,
        ctx: &SinkContext<'_>,
    ) -> Result<bool, Self::Error> {
        if self.count_only || self.lines.len() >= self.max_hits {
            return Ok(true);
        }
        let ln = ctx.line_number().unwrap_or(1);
        let marker = match ctx.kind() {
            SinkContextKind::Before | SinkContextKind::After => "-",
            SinkContextKind::Other => ":",
        };
        let raw = String::from_utf8_lossy(ctx.bytes());
        let first = raw.lines().next().unwrap_or("");
        self.lines.push(format!(
            "  {}:L{ln}{marker} {}",
            self.rel_path,
            truncate_line(first, 220)
        ));
        Ok(true)
    }
}

fn run_glob_query(
    base_cwd: &Path,
    target_root: &Path,
    q: &SearchQuery,
    prewalked: Option<&[PathBuf]>,
) -> Result<String, String> {
    let max_results = q
        .max_results
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .clamp(1, MAX_RESULTS_CAP);
    let matcher = compile_glob(&q.pattern, true)?;
    let files = filter_candidate_files(
        target_root,
        prewalked,
        q.include_ignored.unwrap_or(false),
        None,
        q.file_type.as_deref(),
        false,
    );

    let sort_mtime = q
        .sort_by
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("mtime"));

    let mut matched: Vec<(PathBuf, String, u128)> = Vec::new();
    for file in files {
        let rel_to_target = display_relative(target_root, &file);
        let fname = file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if matcher.is_match(&rel_to_target) || matcher.is_match(fname) {
            let mtime = if sort_mtime {
                std::fs::metadata(&file)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis())
                    .unwrap_or(0)
            } else {
                0
            };
            let rel_disp = display_relative(base_cwd, &file);
            matched.push((file, rel_disp, mtime));
        }
    }

    if matched.is_empty() {
        return Ok("  (no files matched)".to_string());
    }

    if sort_mtime {
        matched.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
    } else {
        matched.sort_by(|a, b| a.1.cmp(&b.1));
    }

    let total = matched.len();
    let mut lines: Vec<String> = matched
        .into_iter()
        .take(max_results)
        .map(|(_, rel, _)| format!("  {rel}"))
        .collect();
    if total > max_results {
        lines.push(format!("  ... (+{} more files)", total - max_results));
    }
    Ok(lines.join("\n"))
}

fn run_fuzzy_query(
    base_cwd: &Path,
    target_root: &Path,
    q: &SearchQuery,
    prewalked: Option<&[PathBuf]>,
) -> Result<String, String> {
    let needle = q.pattern.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return Err("fuzzy pattern cannot be empty".to_string());
    }
    let max_results = q
        .max_results
        .unwrap_or(DEFAULT_MAX_RESULTS)
        .clamp(1, MAX_RESULTS_CAP);
    let files = filter_candidate_files(
        target_root,
        prewalked,
        q.include_ignored.unwrap_or(false),
        None,
        q.file_type.as_deref(),
        false,
    );

    let mut scored: Vec<(i32, String)> = Vec::new();
    for file in files {
        let rel = display_relative(base_cwd, &file);
        if let Some(score) = fuzzy_score(&rel, &needle) {
            scored.push((score, rel));
        }
    }

    if scored.is_empty() {
        return Ok("  (no fuzzy matches)".to_string());
    }

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.len().cmp(&b.1.len()).then_with(|| a.1.cmp(&b.1))));
    let total = scored.len();
    let mut lines: Vec<String> = scored
        .into_iter()
        .take(max_results)
        .map(|(_, rel)| format!("  {rel}"))
        .collect();
    if total > max_results {
        lines.push(format!("  ... (+{} more files)", total - max_results));
    }
    Ok(lines.join("\n"))
}

fn fuzzy_score(rel_path: &str, needle_low: &str) -> Option<i32> {
    let hay = rel_path.to_ascii_lowercase();
    let basename = hay.rsplit('/').next().unwrap_or(&hay);
    if basename == needle_low {
        return Some(1000);
    }
    if basename.starts_with(needle_low) {
        return Some(850);
    }
    if basename.contains(needle_low) {
        return Some(700);
    }
    if hay.contains(needle_low) {
        return Some(500);
    }

    let mut chars = hay.chars();
    for nc in needle_low.chars() {
        chars.find(|hc| *hc == nc)?;
    }
    Some(200)
}

fn compile_glob(raw: &str, auto_recover_bare: bool) -> Result<GlobMatcher, String> {
    let mut pat = raw.trim().replace('\\', "/");
    if pat.is_empty() || pat == "*" {
        pat = "**/*".to_string();
    } else {
        if pat.contains('|') && !pat.contains('{') {
            let parts: Vec<&str> = pat.split('|').map(str::trim).filter(|s| !s.is_empty()).collect();
            if parts.len() > 1 {
                pat = format!("{{{}}}", parts.join(","));
            }
        }
        let has_meta = pat.contains('*') || pat.contains('?') || pat.contains('[') || pat.contains('{');
        if auto_recover_bare && !has_meta && !pat.contains('/') {
            pat = format!("**/*{pat}*");
        }
    }

    GlobBuilder::new(&pat)
        .case_insensitive(true)
        .literal_separator(false)
        .build()
        .map(|g| g.compile_matcher())
        .map_err(|e| format!("invalid glob '{raw}': {e}"))
}

struct ThreadFileBuffer {
    local: Vec<PathBuf>,
    shared: Arc<Mutex<Vec<PathBuf>>>,
}

impl Drop for ThreadFileBuffer {
    fn drop(&mut self) {
        if !self.local.is_empty() {
            if let Ok(mut guard) = self.shared.lock() {
                guard.append(&mut self.local);
            }
        }
    }
}

fn walk_directory_parallel(target_root: &Path, include_ignored: bool) -> Vec<PathBuf> {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4);
    let mut builder = WalkBuilder::new(target_root);
    builder
        .threads(threads)
        .hidden(false)
        .git_ignore(!include_ignored)
        .git_global(false)
        .git_exclude(!include_ignored)
        .max_filesize(Some(MAX_SEARCH_FILE_BYTES))
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                if let Some(name) = entry.file_name().to_str() {
                    return !SKIPPED_DIRS.contains(&name);
                }
            }
            true
        });

    let collected: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
    builder.build_parallel().run(|| {
        let mut buf = ThreadFileBuffer {
            local: Vec::with_capacity(64),
            shared: Arc::clone(&collected),
        };
        Box::new(move |res| {
            if let Ok(entry) = res {
                if entry.file_type().is_some_and(|ft| ft.is_file()) {
                    buf.local.push(strip_verbatim_prefix(entry.path()));
                }
            }
            ignore::WalkState::Continue
        })
    });

    let mut out = match Arc::try_unwrap(collected) {
        Ok(m) => m.into_inner().unwrap_or_default(),
        Err(arc) => arc.lock().map(|g| g.clone()).unwrap_or_default(),
    };
    out.sort();
    out
}

fn filter_candidate_files(
    target_root: &Path,
    prewalked: Option<&[PathBuf]>,
    include_ignored: bool,
    glob_filter: Option<&GlobMatcher>,
    file_type: Option<&str>,
    skip_noisy_bundles: bool,
) -> Vec<PathBuf> {
    if target_root.is_file() {
        return vec![normalize_existing_path(target_root)];
    }

    let owned_walk;
    let candidates: &[PathBuf] = match prewalked {
        Some(slice) => slice,
        None => {
            owned_walk = walk_directory_parallel(target_root, include_ignored);
            &owned_walk
        }
    };

    let mut out = Vec::with_capacity(candidates.len());
    for p in candidates {
        if skip_noisy_bundles && is_lock_or_minified(p) {
            continue;
        }
        if let Some(ft) = file_type {
            if !matches_file_type(p, ft) {
                continue;
            }
        }
        if let Some(gm) = glob_filter {
            let rel = display_relative(target_root, p);
            let fname = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if !gm.is_match(&rel) && !gm.is_match(fname) {
                continue;
            }
        }
        out.push(p.clone());
    }
    out
}

fn is_lock_or_minified(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let low = name.to_ascii_lowercase();
    if DEFAULT_SKIPPED_LOCKFILES.contains(&low.as_str()) {
        return true;
    }
    low.ends_with(".min.js")
        || low.ends_with(".min.css")
        || low.ends_with(".min.mjs")
        || low.ends_with(".min.cjs")
        || low.ends_with(".map")
}

fn matches_file_type(path: &Path, raw_ft: &str) -> bool {
    let ft = raw_ft.trim().to_ascii_lowercase();
    if ft.is_empty() {
        return true;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ft.as_str() {
        "rust" | "rs" => ext == "rs",
        "typescript" | "ts" => matches!(ext.as_str(), "ts" | "tsx" | "mts" | "cts"),
        "javascript" | "js" => matches!(ext.as_str(), "js" | "jsx" | "mjs" | "cjs"),
        "python" | "py" => matches!(ext.as_str(), "py" | "pyi"),
        "java" => ext == "java",
        "c" => matches!(ext.as_str(), "c" | "h"),
        "cpp" | "c++" | "cxx" => matches!(ext.as_str(), "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "h"),
        "go" | "golang" => ext == "go",
        "dart" | "flutter" => ext == "dart",
        "json" => matches!(ext.as_str(), "json" | "jsonc"),
        "yaml" | "yml" => matches!(ext.as_str(), "yaml" | "yml"),
        "toml" => ext == "toml",
        "markdown" | "md" => matches!(ext.as_str(), "md" | "mdx"),
        "html" => matches!(ext.as_str(), "html" | "htm"),
        "css" => matches!(ext.as_str(), "css" | "scss" | "less"),
        "sql" => ext == "sql",
        "sh" | "shell" | "bash" => matches!(ext.as_str(), "sh" | "bash" | "zsh"),
        "ps1" | "powershell" => matches!(ext.as_str(), "ps1" | "psm1"),
        other => ext == other,
    }
}

async fn run_readonly_git(target_root: &Path, raw_args: &str) -> Result<String, String> {
    let git_dir = if target_root.is_file() {
        target_root.parent().unwrap_or(target_root)
    } else {
        target_root
    };
    let tokens = split_git_args(raw_args)?;
    let Some(sub) = tokens.first() else {
        return Err("empty git query".to_string());
    };
    let sub_low = sub.to_ascii_lowercase();
    if !ALLOWED_GIT_SUBCOMMANDS.contains(&sub_low.as_str()) {
        return Err(format!(
            "git subcommand '{sub}' is not in read-only allowlist ({})",
            ALLOWED_GIT_SUBCOMMANDS.join(", ")
        ));
    }

    for tok in &tokens[1..] {
        let low = tok.to_ascii_lowercase();
        if low == "--output"
            || low.starts_with("--output=")
            || low == "--exec"
            || low.starts_with("--exec=")
            || low == "--ext-diff"
            || low == "--textconv"
        {
            return Err(format!("disallowed git flag in read-only mode: '{tok}'"));
        }
        if sub_low == "branch" && tok.starts_with('-') {
            let allowed_branch_flag = matches!(
                tok.as_str(),
                "-l"
                    | "--list"
                    | "-a"
                    | "--all"
                    | "-r"
                    | "--remotes"
                    | "-v"
                    | "-vv"
                    | "--verbose"
                    | "--show-current"
                    | "--contains"
                    | "--no-contains"
                    | "--merged"
                    | "--no-merged"
                    | "--points-at"
                    | "-i"
                    | "--ignore-case"
                    | "--no-color"
                    | "--no-abbrev"
            ) || low.starts_with("--color=")
                || low.starts_with("--sort=")
                || low.starts_with("--format=")
                || low.starts_with("--abbrev=")
                || low.starts_with("--contains=")
                || low.starts_with("--no-contains=")
                || low.starts_with("--merged=")
                || low.starts_with("--no-merged=")
                || low.starts_with("--points-at=");
            if !allowed_branch_flag {
                return Err(format!("mutating or unsupported git branch flag rejected: '{tok}'"));
            }
        }
        if sub_low == "tag"
            && !matches!(tok.as_str(), "-l" | "--list" | "-n" | "--sort" | "--contains" | "--points-at")
            && !low.starts_with("--sort=")
            && !low.starts_with("--format=")
            && tok.starts_with('-')
        {
            return Err(format!("mutating/unsupported git tag flag rejected: '{tok}'"));
        }
    }

    if sub_low == "branch" && tokens.len() > 1 {
        let has_positional = tokens[1..].iter().any(|t| !t.starts_with('-'));
        if has_positional {
            let has_list_or_filter = tokens[1..].iter().any(|t| {
                let low = t.to_ascii_lowercase();
                matches!(
                    low.as_str(),
                    "-l"
                        | "--list"
                        | "--contains"
                        | "--no-contains"
                        | "--merged"
                        | "--no-merged"
                        | "--points-at"
                ) || low.starts_with("--contains=")
                    || low.starts_with("--no-contains=")
                    || low.starts_with("--merged=")
                    || low.starts_with("--no-merged=")
                    || low.starts_with("--points-at=")
            });
            if !has_list_or_filter {
                return Err(
                    "read-only git branch rejects positional branch names without '-l'/'--list' or filter flags ('--contains'/'--merged'/'--points-at')"
                        .to_string(),
                );
            }
        }
    }

    if sub_low == "tag" && tokens.len() > 1 && !tokens.iter().any(|t| t == "-l" || t == "--list") {
        return Err("read-only git tag requires '-l' or '--list'".to_string());
    }
    if sub_low == "remote"
        && tokens
            .get(1)
            .is_some_and(|t| !matches!(t.as_str(), "-v" | "--verbose" | "show" | "get-url"))
    {
        return Err("read-only git remote only permits '-v', 'show', or 'get-url'".to_string());
    }

    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("--no-pager")
        .args(&tokens)
        .current_dir(git_dir)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    let out = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .map_err(|_| "git query timed out after 15s".to_string())?
        .map_err(|e| format!("git wait error: {e}"))?;

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        return Err(stderr.trim().to_string());
    }
    if stdout.trim().is_empty() {
        Ok("  (clean / empty output)".to_string())
    } else {
        Ok(stdout.trim_end().to_string())
    }
}

fn split_git_args(raw: &str) -> Result<Vec<String>, String> {
    if raw.contains('\0') || raw.contains('\n') || raw.contains('\r') {
        return Err("invalid control character in git query".to_string());
    }
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;

    for ch in raw.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch.is_whitespace() {
                    if !cur.is_empty() {
                        tokens.push(std::mem::take(&mut cur));
                    }
                } else {
                    cur.push(ch);
                }
            }
        }
    }
    if quote.is_some() {
        return Err("unclosed quote in git query".to_string());
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    if tokens.first().is_some_and(|t| t.eq_ignore_ascii_case("git")) {
        tokens.remove(0);
    }
    if tokens.iter().any(|t| t == "-c" || t.starts_with("-c")) {
        return Err("git '-c' config override is disallowed in read-only mode".to_string());
    }
    Ok(tokens)
}

fn truncate_line(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim_end_matches('\r');
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(max_chars).collect();
        format!("{head}...")
    }
}
