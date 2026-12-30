use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::AsyncReadExt;

use crate::lsp::registry::{fast_detect_lsp_label, LspFamily};
use crate::util::paths::{is_drive_or_fs_root, normalize_existing_path};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const MAX_SNAPSHOT_BYTES: usize = 1480;
const RULE_FILE_CAP_BYTES: u64 = 24_000;

const PROJECT_MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "tsconfig.json",
    "pubspec.yaml",
    "pyproject.toml",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "CMakeLists.txt",
];

const IGNORED_LAYOUT_NAMES: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "build",
    ".dart_tool",
    ".gradle",
    "__pycache__",
    ".venv",
    ".next",
];

pub async fn run_session_start_hook() {
    let output = match try_build_hook_response().await {
        Some(resp) => serde_json::to_string(&resp).unwrap_or_else(|_| "{}".to_string()),
        None => "{}".to_string(),
    };
    println!("{output}");
}

async fn try_build_hook_response() -> Option<Value> {
    let mut raw = String::new();
    let read_res = tokio::time::timeout(
        Duration::from_millis(400),
        tokio::io::stdin().read_to_string(&mut raw),
    )
    .await;
    if read_res.is_err() || raw.trim().is_empty() {
        return None;
    }

    let payload: Value = serde_json::from_str(raw.trim()).ok()?;
    let workspace = extract_workspace_dir(&payload)?;
    let snapshot = build_snapshot_text(&workspace).await;
    if snapshot.trim().is_empty() {
        return None;
    }

    Some(json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": snapshot
                }
            }
        ]
    }))
}

pub fn extract_workspace_dir(payload: &Value) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for key in [
        "workspacePaths",
        "workspace_paths",
        "workspaceRoots",
        "workspace_roots",
    ] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for item in arr.iter().filter_map(Value::as_str) {
                if let Some(dir) = validate_dir(item) {
                    candidates.push(dir);
                }
            }
        }
    }

    if let Some(non_root) = candidates.iter().find(|p| !is_drive_or_fs_root(p)) {
        return Some(non_root.clone());
    }

    if let Some(raw_cwd) = payload.get("cwd").and_then(Value::as_str) {
        if let Some(cwd_dir) = validate_dir(raw_cwd) {
            if !is_drive_or_fs_root(&cwd_dir) || candidates.is_empty() {
                return Some(cwd_dir);
            }
        }
    }

    candidates.into_iter().next()
}

fn validate_dir(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/").or_else(|| trimmed.strip_prefix("~\\")) {
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    if !expanded.is_absolute() || !expanded.is_dir() {
        return None;
    }
    Some(normalize_existing_path(&expanded))
}

pub async fn build_snapshot_text(workspace: &Path) -> String {
    let mut out = String::with_capacity(1024);
    let _ = writeln!(
        out,
        "[agy-intel startup snapshot] Workspace: {}",
        workspace.display()
    );

    let is_root = is_drive_or_fs_root(workspace);
    if !is_root && has_git_repo(workspace) {
        if let Some(git_block) = collect_git_summary(workspace).await {
            out.push_str(&git_block);
        }
    }

    if !is_root {
        let root_manifests: Vec<&'static str> = PROJECT_MANIFESTS
            .iter()
            .copied()
            .filter(|m| workspace.join(m).is_file())
            .collect();
        if !root_manifests.is_empty() {
            let _ = writeln!(out, "Project: {}", root_manifests.join(", "));
        }

        let (sub_entries, sub_manifests) = collect_depth1_subprojects(workspace);
        if !sub_entries.is_empty() {
            let total_subs = sub_entries.len();
            let mut preview: Vec<String> = sub_entries.into_iter().take(5).collect();
            if total_subs > 5 {
                preview.push(format!("+{} more", total_subs - 5));
            }
            let _ = writeln!(out, "Subprojects: {}", preview.join(", "));
        }

        let mut all_manifests = root_manifests;
        for sm in sub_manifests {
            if !all_manifests.contains(&sm) {
                all_manifests.push(sm);
            }
        }
        if !all_manifests.is_empty() {
            let ready_lsps = detect_ready_lsps_for_manifests(&all_manifests);
            if !ready_lsps.is_empty() {
                let _ = writeln!(out, "Live LSP ready: {}", ready_lsps.join(", "));
            }
        }
    }

    out.push_str(&collect_directory_layout(workspace, is_root));

    for warn in detect_oversized_rules(workspace) {
        let _ = writeln!(out, "[agy-intel rule warning] {warn}");
    }

    let _ = write!(
        out,
        "[agy-intel compat] apply_edits.edits: pass as compact JSON array string (<=8 KB; use edit_file/write_file for large blocks)."
    );

    if out.len() > MAX_SNAPSHOT_BYTES {
        let mut cut = MAX_SNAPSHOT_BYTES.saturating_sub(4);
        while cut > 0 && !out.is_char_boundary(cut) {
            cut -= 1;
        }
        out.truncate(cut);
        out.push_str("...");
    }

    out
}

fn collect_depth1_subprojects(workspace: &Path) -> (Vec<String>, Vec<&'static str>) {
    let Ok(rd) = std::fs::read_dir(workspace) else {
        return (Vec::new(), Vec::new());
    };
    let mut subdirs = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || IGNORED_LAYOUT_NAMES.contains(&name.as_str()) {
            continue;
        }
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            subdirs.push((name, entry.path()));
        }
    }
    subdirs.sort_by_key(|a| a.0.to_ascii_lowercase());

    let mut raw_pairs: Vec<(String, &'static str)> = Vec::new();
    let mut distinct_manifests: Vec<&'static str> = Vec::new();

    for (dname, dpath) in subdirs.into_iter().take(32) {
        for &m in PROJECT_MANIFESTS {
            if dpath.join(m).is_file() {
                if !distinct_manifests.contains(&m) {
                    distinct_manifests.push(m);
                }
                raw_pairs.push((dname.clone(), m));
            }
        }
    }

    // Place the first occurrence of each distinct manifest type ahead of duplicates so multi-language monorepos stay visible
    let mut seen_types: Vec<&'static str> = Vec::new();
    let mut primary = Vec::new();
    let mut secondary = Vec::new();
    for (dname, m) in raw_pairs {
        let label = format!("{dname}/{m}");
        if !seen_types.contains(&m) {
            seen_types.push(m);
            primary.push(label);
        } else {
            secondary.push(label);
        }
    }
    primary.extend(secondary);
    (primary, distinct_manifests)
}

fn detect_ready_lsps_for_manifests(manifests: &[&str]) -> Vec<&'static str> {
    let mut families = Vec::new();
    for m in manifests {
        let fam = match *m {
            "Cargo.toml" => Some(LspFamily::Rust),
            "pubspec.yaml" => Some(LspFamily::Dart),
            "tsconfig.json" | "package.json" => Some(LspFamily::TypeScript),
            "pyproject.toml" => Some(LspFamily::Python),
            "go.mod" => Some(LspFamily::Go),
            "CMakeLists.txt" => Some(LspFamily::Cpp),
            "pom.xml" | "build.gradle" | "build.gradle.kts" => Some(LspFamily::Java),
            _ => None,
        };
        if let Some(f) = fam {
            if !families.contains(&f) {
                families.push(f);
            }
        }
    }
    families
        .into_iter()
        .filter_map(fast_detect_lsp_label)
        .collect()
}

fn has_git_repo(dir: &Path) -> bool {
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if is_drive_or_fs_root(d) {
            break;
        }
        if d.join(".git").exists() {
            return true;
        }
        cur = d.parent();
    }
    false
}

async fn collect_git_summary(workspace: &Path) -> Option<String> {
    let status_fut = run_fast_git(workspace, &["status", "--short", "--branch"]);
    let log_fut = run_fast_git(workspace, &["log", "--oneline", "-3"]);
    let (status_out, log_out) = tokio::join!(status_fut, log_fut);

    let status_text = status_out?;
    let mut lines = status_text.lines();
    let branch_header = lines.next().unwrap_or("").trim_start_matches("## ").trim();
    let dirty_count = lines.filter(|l| !l.trim().is_empty()).count();

    let mut s = String::new();
    if !branch_header.is_empty() {
        let _ = writeln!(s, "Git: `{branch_header}` ({})", if dirty_count == 0 {
            "clean".to_string()
        } else {
            format!("{dirty_count} changed/untracked")
        });
    }
    if let Some(commits) = log_out {
        let trimmed = commits.trim();
        if !trimmed.is_empty() {
            let _ = writeln!(s, "Recent commits:");
            for c in trimmed.lines().take(3) {
                let short: String = c.chars().take(76).collect();
                let _ = writeln!(s, "  - {short}");
            }
        }
    }
    Some(s)
}

async fn run_fast_git(workspace: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg("--no-pager")
        .args(args)
        .current_dir(workspace)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = cmd.spawn().ok()?;
    let out = tokio::time::timeout(Duration::from_millis(800), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn collect_directory_layout(workspace: &Path, one_level_only: bool) -> String {
    let Ok(rd) = std::fs::read_dir(workspace) else {
        return String::new();
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if IGNORED_LAYOUT_NAMES.contains(&name.as_str()) {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            dirs.push((name, entry.path()));
        } else if ft.is_file() {
            files.push(name);
        }
    }

    dirs.sort_by_key(|a| a.0.to_ascii_lowercase());
    files.sort_by_key(|a| a.to_ascii_lowercase());

    let total_top = dirs.len() + files.len();
    let use_two_levels = !one_level_only && total_top <= 24;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Layout ({}):",
        if use_two_levels { "2 levels" } else { "1 level" }
    );

    let max_entries = 20usize;
    let mut shown = 0usize;

    for (dname, dpath) in &dirs {
        if shown >= max_entries {
            break;
        }
        if use_two_levels {
            let sub = summarize_subdirs(dpath, 6);
            if sub.is_empty() {
                let _ = writeln!(out, "  {dname}/");
            } else {
                let _ = writeln!(out, "  {dname}/ ({sub})");
            }
        } else {
            let _ = writeln!(out, "  {dname}/");
        }
        shown += 1;
    }

    for fname in &files {
        if shown >= max_entries {
            break;
        }
        let _ = writeln!(out, "  {fname}");
        shown += 1;
    }

    if total_top > shown {
        let _ = writeln!(out, "  ... (+{} more top-level entries)", total_top - shown);
    }
    out
}

fn summarize_subdirs(dir: &Path, cap: usize) -> String {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return String::new();
    };
    let mut items = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if IGNORED_LAYOUT_NAMES.contains(&name.as_str()) {
            continue;
        }
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        items.push(if is_dir { format!("{name}/") } else { name });
    }
    items.sort_by_key(|a| a.to_ascii_lowercase());
    let total = items.len();
    let mut head: Vec<String> = items.into_iter().take(cap).collect();
    if total > cap {
        head.push(format!("+{}", total - cap));
    }
    head.join(", ")
}

fn detect_oversized_rules(workspace: &Path) -> Vec<String> {
    let mut candidates = vec![workspace.join("GEMINI.md"), workspace.join("AGENTS.md")];
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        candidates.push(PathBuf::from(home).join(".gemini").join("GEMINI.md"));
    }

    let mut warnings = Vec::new();
    for p in candidates {
        if let Ok(meta) = std::fs::metadata(&p) {
            if meta.is_file() && meta.len() > RULE_FILE_CAP_BYTES {
                warnings.push(format!(
                    "{} is {} B (>24,000 B Antigravity truncation cap)",
                    p.display(),
                    meta.len()
                ));
            }
        }
    }
    warnings
}
