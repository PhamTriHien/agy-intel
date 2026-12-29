use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use ignore::WalkBuilder;
use lsp_types::Uri;
use url::Url;

use crate::ast::languages::LangId;

const MAX_SOURCE_FILE_BYTES: u64 = 2 * 1024 * 1024;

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

#[derive(Debug, Clone)]
pub struct CollectedSourceFiles {
    pub files: Vec<PathBuf>,
    pub total_matched: usize,
    pub truncated: bool,
}

struct ThreadPathBuffer {
    local: Vec<PathBuf>,
    shared: Arc<Mutex<Vec<PathBuf>>>,
}

impl Drop for ThreadPathBuffer {
    fn drop(&mut self) {
        if !self.local.is_empty() {
            if let Ok(mut guard) = self.shared.lock() {
                guard.append(&mut self.local);
            }
        }
    }
}

pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

pub fn normalize_existing_path(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(canon) => strip_verbatim_prefix(&canon),
        Err(_) => strip_verbatim_prefix(path),
    }
}

pub fn resolve_cwd(cwd: Option<&str>) -> Result<PathBuf, String> {
    if let Some(raw) = cwd {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            if trimmed.contains('\0') {
                return Err("cwd contains null byte".to_string());
            }
            let candidate = PathBuf::from(trimmed);
            let abs = if candidate.is_absolute() {
                candidate
            } else {
                std::env::current_dir()
                    .map_err(|e| format!("failed to read current_dir: {e}"))?
                    .join(candidate)
            };
            if !abs.exists() {
                return Err(format!("cwd does not exist: {}", abs.display()));
            }
            return Ok(normalize_existing_path(&abs));
        }
    }
    let cur = std::env::current_dir().map_err(|e| format!("failed to read current_dir: {e}"))?;
    Ok(normalize_existing_path(&cur))
}

pub fn resolve_path(cwd: Option<&str>, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty file path".to_string());
    }
    if trimmed.contains('\0') {
        return Err("path contains null byte".to_string());
    }
    let candidate = PathBuf::from(trimmed);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        resolve_cwd(cwd)?.join(candidate)
    };
    Ok(normalize_existing_path(&joined))
}

pub fn display_relative(base: &Path, target: &Path) -> String {
    let clean_base = strip_verbatim_prefix(base);
    let clean_target = strip_verbatim_prefix(target);
    if let Ok(rel) = clean_target.strip_prefix(&clean_base) {
        let s = rel.to_string_lossy().replace('\\', "/");
        if !s.is_empty() {
            return s;
        }
    }
    clean_target.to_string_lossy().replace('\\', "/")
}

pub fn path_to_lsp_uri(path: &Path) -> Result<Uri, String> {
    let clean = if path.is_absolute() {
        normalize_existing_path(path)
    } else {
        let base = std::env::current_dir().map_err(|e| e.to_string())?;
        normalize_existing_path(&base.join(path))
    };
    let url = Url::from_file_path(&clean)
        .map_err(|()| format!("failed to convert path to file URI: {}", clean.display()))?;
    Uri::from_str(url.as_str())
        .map_err(|e| format!("invalid LSP URI '{}': {e}", url.as_str()))
}

pub fn lsp_uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let url = Url::parse(uri.as_str()).ok()?;
    let path = url.to_file_path().ok()?;
    Some(normalize_existing_path(&path))
}

pub fn utf8_byte_to_utf16_col(line_text: &str, byte_offset: usize) -> u32 {
    let clamped = byte_offset.min(line_text.len());
    let mut utf16_col = 0u32;
    for (idx, ch) in line_text.char_indices() {
        if idx >= clamped {
            break;
        }
        utf16_col += ch.len_utf16() as u32;
    }
    utf16_col
}

pub fn one_based_col_to_utf16(line_text: &str, col_1based: u32) -> u32 {
    let target_char_idx = col_1based.saturating_sub(1) as usize;
    let mut utf16_col = 0u32;
    for (char_idx, ch) in line_text.chars().enumerate() {
        if char_idx >= target_char_idx {
            break;
        }
        utf16_col += ch.len_utf16() as u32;
    }
    utf16_col
}

pub fn utf16_col_to_one_based_char(line_text: &str, utf16_col: u32) -> u32 {
    let mut acc_utf16 = 0u32;
    let mut char_count = 0u32;
    for ch in line_text.chars() {
        if acc_utf16 >= utf16_col {
            break;
        }
        acc_utf16 += ch.len_utf16() as u32;
        char_count += 1;
    }
    char_count + 1
}

pub fn is_drive_or_fs_root(path: &Path) -> bool {
    let clean = strip_verbatim_prefix(path);
    clean.parent().is_none()
}

pub fn collect_source_files(
    base_cwd: &Path,
    paths: Option<&[String]>,
    lang_filter: Option<LangId>,
    max_files: usize,
) -> Result<CollectedSourceFiles, String> {
    let mut targets = Vec::new();
    if let Some(raw_list) = paths {
        if !raw_list.is_empty() {
            for raw in raw_list {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let candidate = PathBuf::from(trimmed);
                let resolved = if candidate.is_absolute() {
                    normalize_existing_path(&candidate)
                } else {
                    normalize_existing_path(&base_cwd.join(candidate))
                };
                if !resolved.exists() {
                    return Err(format!("path not found: {}", resolved.display()));
                }
                targets.push(resolved);
            }
        }
    }
    if targets.is_empty() {
        if is_drive_or_fs_root(base_cwd) {
            return Err(
                "refusing unbounded workspace walk on filesystem root (e.g. C:\\); pass explicit 'cwd' to a project directory or specify 'paths'"
                    .to_string(),
            );
        }
        targets.push(normalize_existing_path(base_cwd));
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 6))
        .unwrap_or(4);
    let shared: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));

    for target in targets {
        if target.is_file() {
            if matches_language(&target, lang_filter) && within_size_limit(&target) {
                if let Ok(mut guard) = shared.lock() {
                    guard.push(target);
                }
            }
            continue;
        }

        let mut builder = WalkBuilder::new(&target);
        builder
            .threads(threads)
            .hidden(false)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(true)
            .max_filesize(Some(MAX_SOURCE_FILE_BYTES))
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

        builder.build_parallel().run(|| {
            let mut buf = ThreadPathBuffer {
                local: Vec::with_capacity(64),
                shared: Arc::clone(&shared),
            };
            Box::new(move |res| {
                if let Ok(entry) = res {
                    if entry.file_type().is_some_and(|ft| ft.is_file()) {
                        let file_path = entry.path();
                        if matches_language(file_path, lang_filter) {
                            buf.local.push(strip_verbatim_prefix(file_path));
                        }
                    }
                }
                ignore::WalkState::Continue
            })
        });
    }

    let mut collected = match Arc::try_unwrap(shared) {
        Ok(m) => m.into_inner().unwrap_or_default(),
        Err(arc) => arc.lock().map(|g| g.clone()).unwrap_or_default(),
    };

    collected.sort();
    collected.dedup();

    let total_matched = collected.len();
    let truncated = total_matched > max_files;
    if truncated {
        collected.truncate(max_files);
    }

    Ok(CollectedSourceFiles {
        files: collected,
        total_matched,
        truncated,
    })
}

fn matches_language(path: &Path, filter: Option<LangId>) -> bool {
    let Some(detected) = LangId::from_extension(path) else {
        return false;
    };
    match filter {
        Some(expected) => {
            if detected == expected {
                return true;
            }
            expected == LangId::Cpp
                && detected == LangId::C
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("h"))
        }
        None => true,
    }
}

fn within_size_limit(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.len() <= MAX_SOURCE_FILE_BYTES)
        .unwrap_or(false)
}
