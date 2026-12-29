use std::collections::HashSet;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::lsp::pool::LspPool;
use crate::ops::checks::{
    allow_outside_cwd, fold_compact_output, lexical_normalize, path_within_workspace,
    run_single_shell_command,
};
use crate::util::paths::{
    display_relative, normalize_existing_path, resolve_cwd, strip_verbatim_prefix,
};

const MAX_EDIT_FILES: usize = 50;
const MAX_EDIT_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DRIFT_LINES: usize = 50;

#[derive(Debug, Clone, Deserialize)]
pub struct FileEditSpec {
    pub path: String,
    pub hunks: Option<Vec<EditHunk>>,
    pub create: Option<String>,
    pub overwrite: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EditHunk {
    pub target: String,
    pub replacement: String,
    #[serde(rename = "startLine")]
    pub start_line: Option<usize>,
    #[serde(rename = "endLine")]
    pub end_line: Option<usize>,
    #[serde(rename = "replaceAll")]
    pub replace_all: Option<bool>,
}

struct StagedWrite {
    path: PathBuf,
    rel_display: String,
    final_bytes: Vec<u8>,
    original_bytes: Option<Vec<u8>>,
    lsp_change_type: u8,
    summary: String,
    diff_preview: Option<String>,
}

pub async fn execute_apply_edits(args: &Value) -> Result<String, String> {
    execute_apply_edits_with_lsp(args, None).await
}

pub async fn execute_apply_edits_with_lsp(
    args: &Value,
    lsp_pool: Option<&LspPool>,
) -> Result<String, String> {
    let base_cwd = resolve_cwd(args.get("cwd").and_then(Value::as_str))?;
    let raw_edits = args
        .get("edits")
        .ok_or_else(|| "missing required 'edits' parameter".to_string())?;

    let specs: Vec<FileEditSpec> = if let Some(json_str) = raw_edits.as_str() {
        serde_json::from_str(json_str).map_err(|e| {
            format!("'edits' is not a valid JSON array string ({e}); keep JSON compact or use edit_file/write_file")
        })?
    } else {
        serde_json::from_value(raw_edits.clone())
            .map_err(|e| format!("invalid 'edits' array: {e}"))?
    };

    if specs.is_empty() {
        return Err("'edits' must contain at least 1 file entry".to_string());
    }
    if specs.len() > MAX_EDIT_FILES {
        return Err(format!("'edits' accepts at most {MAX_EDIT_FILES} files per call"));
    }

    let dry_run = args.get("dryRun").and_then(Value::as_bool).unwrap_or(false);
    let best_effort = args
        .get("bestEffort")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let want_diff = args.get("diff").and_then(Value::as_bool).unwrap_or(false);
    let allow_outside = allow_outside_cwd();

    let mut staged: Vec<StagedWrite> = Vec::new();
    let mut errors: Vec<(String, String)> = Vec::new();
    let mut seen_targets: HashSet<String> = HashSet::with_capacity(specs.len());

    for spec in &specs {
        match stage_single_file(&base_cwd, spec, allow_outside, want_diff, &mut seen_targets) {
            Ok(sw) => staged.push(sw),
            Err(err) => {
                errors.push((spec.path.clone(), err));
                if !best_effort {
                    break;
                }
            }
        }
    }

    if !errors.is_empty() && !best_effort {
        let mut msg = String::from("apply_edits aborted atomically (0 files modified):\n");
        for (p, e) in &errors {
            let _ = writeln!(msg, "  - {p}: {e}");
        }
        return Err(msg.trim_end().to_string());
    }

    let mut committed: Vec<&StagedWrite> = Vec::new();
    if !dry_run {
        for sw in &staged {
            if let Some(parent) = sw.path.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    if !best_effort {
                        let rb = rollback_committed_writes(&committed);
                        return Err(format!(
                            "failed creating parent directory for '{}': {e} (rolled back {rb} prior file(s))",
                            sw.rel_display
                        ));
                    }
                    errors.push((
                        sw.rel_display.clone(),
                        format!("failed to create parent directory: {e}"),
                    ));
                    continue;
                }
            }
            if let Err(e) = std::fs::write(&sw.path, &sw.final_bytes) {
                if !best_effort {
                    let rb = rollback_committed_writes(&committed);
                    return Err(format!(
                        "disk write error on '{}': {e} (rolled back {rb} prior file(s))",
                        sw.rel_display
                    ));
                }
                errors.push((sw.rel_display.clone(), format!("disk write error: {e}")));
                continue;
            }
            committed.push(sw);
        }

        if !committed.is_empty() {
            if let Some(pool) = lsp_pool {
                let changed: Vec<(PathBuf, u8)> = committed
                    .iter()
                    .map(|sw| (sw.path.clone(), sw.lsp_change_type))
                    .collect();
                pool.notify_files_changed(&changed).await;
            }
        }
    } else {
        committed.extend(staged.iter());
    }

    let mut out = String::new();
    let mode_tag = if dry_run { "DRY-RUN" } else { "APPLIED" };
    let _ = writeln!(
        out,
        "[{mode_tag}] {} file(s) succeeded, {} failed",
        committed.len(),
        errors.len()
    );

    for sw in &committed {
        let _ = writeln!(out, "  + {}: {}", sw.rel_display, sw.summary);
        if let Some(d) = &sw.diff_preview {
            for dl in d.lines() {
                let _ = writeln!(out, "      {dl}");
            }
        }
    }

    for (p, err) in &errors {
        let _ = writeln!(out, "  ! {p}: {err}");
    }

    if !dry_run && !committed.is_empty() {
        if let Some(verify_cmd) = args
            .get("verify")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let timeout_sec = args
                .get("verifyTimeoutSec")
                .and_then(Value::as_u64)
                .unwrap_or(45)
                .clamp(5, 60);
            let compact_verify = args
                .get("verifyOutputMode")
                .and_then(Value::as_str)
                .is_some_and(|m| m.eq_ignore_ascii_case("compact"));
            let vres = run_single_shell_command(verify_cmd, &base_cwd, timeout_sec).await;
            let ok = !vres.timed_out && vres.exit_code == Some(0);
            let vstatus = if vres.timed_out {
                "TIMEOUT".to_string()
            } else if ok {
                "PASS (exit 0)".to_string()
            } else {
                format!(
                    "FAIL (exit {})",
                    vres.exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".to_string())
                )
            };
            let _ = writeln!(
                out,
                "\n== Inline Verify [{vstatus}] ({}ms) ==\n  cmd: {verify_cmd}",
                vres.duration_ms
            );
            let vbody = if compact_verify {
                fold_compact_output(&vres.combined_output, ok)
            } else {
                vres.combined_output.trim().to_string()
            };
            if !vbody.is_empty() {
                for line in vbody.lines() {
                    let _ = writeln!(out, "  {line}");
                }
            }
        }
    }

    if committed.is_empty() && !errors.is_empty() {
        return Err(out.trim_end().to_string());
    }
    Ok(out.trim_end().to_string())
}

fn rollback_committed_writes(committed: &[&StagedWrite]) -> usize {
    let mut restored = 0usize;
    for sw in committed.iter().rev() {
        let res = match &sw.original_bytes {
            Some(orig) => std::fs::write(&sw.path, orig),
            None => std::fs::remove_file(&sw.path),
        };
        if res.is_ok() {
            restored += 1;
        }
    }
    restored
}

fn normalized_write_key(path: &Path) -> String {
    let clean = if path.exists() {
        normalize_existing_path(path)
    } else {
        lexical_normalize(&strip_verbatim_prefix(path))
    };
    let s = clean.to_string_lossy().replace('\\', "/");
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

fn stage_single_file(
    base_cwd: &Path,
    spec: &FileEditSpec,
    allow_outside: bool,
    want_diff: bool,
    seen_targets: &mut HashSet<String>,
) -> Result<StagedWrite, String> {
    let has_create = spec.create.is_some();
    let has_hunks = spec.hunks.as_ref().is_some_and(|h| !h.is_empty());
    if has_create == has_hunks {
        return Err("specify exactly one of 'create' or non-empty 'hunks'".to_string());
    }

    let resolved = resolve_guarded_write_path(base_cwd, &spec.path, allow_outside)?;
    let rel_display = display_relative(base_cwd, &resolved);
    let target_key = normalized_write_key(&resolved);
    if !seen_targets.insert(target_key) {
        return Err(format!(
            "duplicate target file '{rel_display}' in same apply_edits batch; combine all hunks for this file into one entry"
        ));
    }

    if let Some(create_content) = &spec.create {
        let overwrite = spec.overwrite.unwrap_or(false);
        let existed = resolved.exists();
        if existed && !overwrite {
            return Err("file already exists (set overwrite=true to replace)".to_string());
        }
        let original_bytes = if existed {
            let meta = std::fs::metadata(&resolved)
                .map_err(|e| format!("cannot stat existing '{}': {e}", resolved.display()))?;
            if !meta.is_file() {
                return Err("target exists and is not a regular file".to_string());
            }
            Some(
                std::fs::read(&resolved)
                    .map_err(|e| format!("failed to read existing '{}': {e}", resolved.display()))?,
            )
        } else {
            None
        };
        let line_count = create_content.lines().count();
        return Ok(StagedWrite {
            path: resolved,
            rel_display,
            final_bytes: create_content.as_bytes().to_vec(),
            original_bytes,
            lsp_change_type: if existed { 2 } else { 1 },
            summary: format!(
                "created ({} bytes, {} lines)",
                create_content.len(),
                line_count
            ),
            diff_preview: None,
        });
    }

    let hunks = spec.hunks.as_ref().ok_or("missing hunks")?;
    let meta = std::fs::metadata(&resolved)
        .map_err(|e| format!("cannot stat '{}': {e}", resolved.display()))?;
    if !meta.is_file() {
        return Err("target is not a regular file".to_string());
    }
    if meta.len() > MAX_EDIT_FILE_BYTES {
        return Err(format!("file exceeds 4 MiB edit cap ({} bytes)", meta.len()));
    }

    let raw_bytes = std::fs::read(&resolved)
        .map_err(|e| format!("failed to read '{}': {e}", resolved.display()))?;
    if raw_bytes.contains(&0) {
        return Err("refusing to edit binary file (NUL byte detected)".to_string());
    }
    let raw_text = std::str::from_utf8(&raw_bytes)
        .map_err(|_| "refusing to edit non-UTF-8 file".to_string())?;

    let has_bom = raw_text.starts_with('\u{feff}');
    let without_bom = if has_bom {
        &raw_text['\u{feff}'.len_utf8()..]
    } else {
        raw_text
    };
    let uses_crlf = without_bom.contains("\r\n");
    let lf_source = without_bom.replace("\r\n", "\n");
    let line_starts = compute_line_starts(&lf_source);

    let mut planned: Vec<(usize, usize, String, usize)> = Vec::new();
    let mut drift_notes = Vec::new();

    for (h_idx, hunk) in hunks.iter().enumerate() {
        if hunk.target.is_empty() {
            return Err(format!("hunk #{}: 'target' cannot be empty", h_idx + 1));
        }
        let target_lf = hunk.target.replace("\r\n", "\n");
        let repl_lf = hunk.replacement.replace("\r\n", "\n");
        let replace_all = hunk.replace_all.unwrap_or(false);

        let (search_start, search_end) =
            resolve_line_window(&lf_source, &line_starts, hunk.start_line, hunk.end_line)?;

        if replace_all {
            let matches = find_all_occurrences(&lf_source, &target_lf, search_start, search_end);
            if matches.is_empty() {
                return Err(format_mismatch_error(h_idx + 1, &lf_source, &target_lf));
            }
            for (ms, me) in matches {
                planned.push((ms, me, repl_lf.clone(), h_idx + 1));
            }
            continue;
        }

        let window_matches = find_all_occurrences(&lf_source, &target_lf, search_start, search_end);
        match window_matches.len() {
            1 => {
                let (ms, me) = window_matches[0];
                planned.push((ms, me, repl_lf, h_idx + 1));
            }
            n if n > 1 => {
                let lines_str: Vec<String> = window_matches
                    .iter()
                    .take(8)
                    .map(|(ms, _)| format!("L{}", byte_to_line(&line_starts, *ms)))
                    .collect();
                return Err(format!(
                    "hunk #{}: ambiguous target ({n} occurrences at {}); include more surrounding lines or set startLine/endLine/replaceAll",
                    h_idx + 1,
                    lines_str.join(", ")
                ));
            }
            _ => {
                if hunk.start_line.is_some() || hunk.end_line.is_some() {
                    let global_matches =
                        find_all_occurrences(&lf_source, &target_lf, 0, lf_source.len());
                    if global_matches.len() == 1 {
                        let (ms, me) = global_matches[0];
                        let actual_line = byte_to_line(&line_starts, ms);
                        let expected_anchor =
                            hunk.start_line.or(hunk.end_line).unwrap_or(actual_line);
                        let drift = actual_line.abs_diff(expected_anchor);
                        if drift <= MAX_DRIFT_LINES {
                            drift_notes.push(format!(
                                "hunk #{} auto-recovered at L{actual_line} (drift {drift}L)",
                                h_idx + 1
                            ));
                            planned.push((ms, me, repl_lf, h_idx + 1));
                            continue;
                        }
                    }
                }
                return Err(format_mismatch_error(h_idx + 1, &lf_source, &target_lf));
            }
        }
    }

    planned.sort_by_key(|(s, e, _, _)| (*s, *e));
    for pair in planned.windows(2) {
        let (_, prev_end, _, prev_id) = &pair[0];
        let (next_start, _, _, next_id) = &pair[1];
        if next_start < prev_end {
            return Err(format!(
                "overlapping hunks #{prev_id} and #{next_id} in same file; merge neighboring edits into one hunk"
            ));
        }
    }

    let mut updated_lf = String::with_capacity(lf_source.len());
    let mut cursor = 0usize;
    let mut diff_buf = String::new();

    for (ms, me, repl, hid) in &planned {
        updated_lf.push_str(&lf_source[cursor..*ms]);
        updated_lf.push_str(repl);
        cursor = *me;

        if want_diff {
            let line_no = byte_to_line(&line_starts, *ms);
            let _ = writeln!(diff_buf, "@@ hunk #{hid} (L{line_no}) @@");
            for old_l in lf_source[*ms..*me].lines().take(12) {
                let _ = writeln!(diff_buf, "- {old_l}");
            }
            for new_l in repl.lines().take(12) {
                let _ = writeln!(diff_buf, "+ {new_l}");
            }
        }
    }
    updated_lf.push_str(&lf_source[cursor..]);

    let encoded_body = if uses_crlf {
        updated_lf.replace('\n', "\r\n")
    } else {
        updated_lf
    };
    let mut final_bytes = Vec::with_capacity(encoded_body.len() + 3);
    if has_bom {
        final_bytes.extend_from_slice("\u{feff}".as_bytes());
    }
    final_bytes.extend_from_slice(encoded_body.as_bytes());

    let mut summary = format!("{} replacement(s) applied", planned.len());
    if !drift_notes.is_empty() {
        summary.push_str(&format!(" ({})", drift_notes.join("; ")));
    }

    Ok(StagedWrite {
        path: resolved,
        rel_display,
        final_bytes,
        original_bytes: Some(raw_bytes),
        lsp_change_type: 2,
        summary,
        diff_preview: if want_diff && !diff_buf.is_empty() {
            Some(diff_buf.trim_end().to_string())
        } else {
            None
        },
    })
}

fn resolve_guarded_write_path(
    base_cwd: &Path,
    raw_path: &str,
    allow_outside: bool,
) -> Result<PathBuf, String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err("empty file path".to_string());
    }
    if trimmed.contains('\0') {
        return Err("path contains NUL byte".to_string());
    }

    let clean_root = normalize_existing_path(base_cwd);
    let candidate = PathBuf::from(trimmed);
    let joined = if candidate.is_absolute() {
        lexical_normalize(&strip_verbatim_prefix(&candidate))
    } else {
        lexical_normalize(&clean_root.join(candidate))
    };

    if joined
        .components()
        .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
    {
        return Err("refusing to write inside .git directory".to_string());
    }

    if !allow_outside {
        if !path_within_workspace(&joined, &clean_root) {
            return Err(format!(
                "write target '{}' escapes workspace cwd '{}'",
                joined.display(),
                clean_root.display()
            ));
        }

        let mut existing_anc = joined.as_path();
        while !existing_anc.exists() {
            if let Some(p) = existing_anc.parent() {
                existing_anc = p;
            } else {
                break;
            }
        }
        if existing_anc.exists() {
            let real_anc = normalize_existing_path(existing_anc);
            if !path_within_workspace(&real_anc, &clean_root) {
                return Err(format!(
                    "symlink escape rejected: '{}' resolves to '{}' outside workspace '{}'",
                    joined.display(),
                    real_anc.display(),
                    clean_root.display()
                ));
            }
        }
    }

    Ok(joined)
}

fn compute_line_starts(s: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in s.bytes().enumerate() {
        if b == b'\n' && idx < s.len() {
            starts.push(idx + 1);
        }
    }
    starts
}

fn byte_to_line(line_starts: &[usize], byte_offset: usize) -> usize {
    line_starts.partition_point(|&start| start <= byte_offset).max(1)
}

fn resolve_line_window(
    source: &str,
    line_starts: &[usize],
    start_line: Option<usize>,
    end_line: Option<usize>,
) -> Result<(usize, usize), String> {
    if start_line.is_none() && end_line.is_none() {
        return Ok((0, source.len()));
    }
    let total_lines = line_starts.len().max(1);
    let s_line = start_line.unwrap_or(1).max(1);
    let e_line = end_line.unwrap_or(total_lines).max(s_line);
    if s_line > total_lines {
        return Ok((source.len(), source.len()));
    }
    let byte_start = line_starts[s_line - 1];
    let byte_end = if e_line < total_lines {
        line_starts[e_line]
    } else {
        source.len()
    };
    Ok((byte_start, byte_end))
}

fn find_all_occurrences(
    source: &str,
    needle: &str,
    window_start: usize,
    window_end: usize,
) -> Vec<(usize, usize)> {
    if needle.is_empty() || window_start >= window_end || window_end > source.len() {
        return Vec::new();
    }
    let slice = &source[window_start..window_end];
    let mut hits = Vec::new();
    let mut offset = 0usize;
    while let Some(pos) = slice[offset..].find(needle) {
        let abs_start = window_start + offset + pos;
        let abs_end = abs_start + needle.len();
        hits.push((abs_start, abs_end));
        offset += pos + needle.len();
    }
    hits
}

fn format_mismatch_error(hunk_no: usize, source: &str, target_lf: &str) -> String {
    let first_non_empty = target_lf
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if first_non_empty.is_empty() {
        return format!("hunk #{hunk_no}: target text not found in file");
    }

    let needle_low = first_non_empty.to_ascii_lowercase();
    let mut best: Option<(usize, usize, &str)> = None;
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let score = line_similarity_score(&trimmed.to_ascii_lowercase(), &needle_low);
        if score > 0 && best.is_none_or(|(bs, _, _)| score > bs) {
            best = Some((score, idx + 1, trimmed));
        }
    }

    match best {
        Some((_, ln, closest)) => {
            let preview: String = closest.chars().take(120).collect();
            format!("hunk #{hunk_no}: target not found (closest line L{ln}: `{preview}`)")
        }
        None => format!("hunk #{hunk_no}: target text not found in file"),
    }
}

fn line_similarity_score(a: &str, b: &str) -> usize {
    if a == b {
        return 1000;
    }
    if a.contains(b) || b.contains(a) {
        return 500 + a.len().min(b.len());
    }
    let a_tokens: Vec<&str> = a
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| t.len() >= 3)
        .collect();
    if a_tokens.is_empty() {
        return 0;
    }
    a_tokens.into_iter().filter(|tok| b.contains(tok)).count() * 50
}
