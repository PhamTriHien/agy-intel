use std::fmt::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Semaphore;

use crate::util::paths::{normalize_existing_path, resolve_cwd, strip_verbatim_prefix};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Deserialize)]
pub struct CheckCommandSpec {
    pub name: Option<String>,
    pub command: String,
    pub cwd: Option<String>,
    #[serde(rename = "timeoutSec")]
    pub timeout_sec: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct ShellRunResult {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u128,
    pub combined_output: String,
}

pub async fn execute_run_checks(args: &Value) -> Result<String, String> {
    let base_cwd = resolve_cwd(args.get("cwd").and_then(Value::as_str))?;
    let raw_cmds = args
        .get("commands")
        .ok_or_else(|| "missing required 'commands' array".to_string())?;

    let specs: Vec<CheckCommandSpec> = if let Some(s) = raw_cmds.as_str() {
        serde_json::from_str(s)
            .map_err(|e| format!("failed to parse stringified 'commands' JSON: {e}"))?
    } else {
        serde_json::from_value(raw_cmds.clone())
            .map_err(|e| format!("invalid 'commands' array: {e}"))?
    };

    if specs.is_empty() {
        return Err("'commands' must contain at least 1 command".to_string());
    }
    if specs.len() > 12 {
        return Err("'commands' accepts at most 12 commands per call".to_string());
    }

    let concurrency = args
        .get("concurrency")
        .and_then(Value::as_u64)
        .unwrap_or(4)
        .clamp(1, 8) as usize;
    let default_timeout = args
        .get("timeoutSec")
        .and_then(Value::as_u64)
        .unwrap_or(45)
        .clamp(5, 120);
    let fail_fast = args
        .get("failFast")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let full_mode = args
        .get("outputMode")
        .and_then(Value::as_str)
        .is_some_and(|m| m.eq_ignore_ascii_case("full"));

    let allow_outside = allow_outside_cwd();
    let sem = Arc::new(Semaphore::new(concurrency));
    let cancelled = Arc::new(AtomicBool::new(false));

    let mut handles = Vec::with_capacity(specs.len());
    for (idx, spec) in specs.into_iter().enumerate() {
        let sem_clone = Arc::clone(&sem);
        let cancel_clone = Arc::clone(&cancelled);
        let root_clone = base_cwd.clone();

        handles.push(tokio::spawn(async move {
            let label = spec
                .name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("check-{}", idx + 1));

            let Ok(_permit) = sem_clone.acquire().await else {
                return (label, spec.command, Err("semaphore closed".to_string()));
            };

            if fail_fast && cancel_clone.load(Ordering::Acquire) {
                return (
                    label,
                    spec.command,
                    Err("skipped due to failFast after earlier failure".to_string()),
                );
            }

            let work_dir = match resolve_bounded_cwd(&root_clone, spec.cwd.as_deref(), allow_outside)
            {
                Ok(d) => d,
                Err(e) => {
                    if fail_fast {
                        cancel_clone.store(true, Ordering::Release);
                    }
                    return (label, spec.command, Err(e));
                }
            };

            let t_sec = spec.timeout_sec.unwrap_or(default_timeout).clamp(5, 120);
            let res = run_single_shell_command(&spec.command, &work_dir, t_sec).await;
            if fail_fast && (res.timed_out || res.exit_code != Some(0)) {
                cancel_clone.store(true, Ordering::Release);
            }
            (label, spec.command, Ok(res))
        }));
    }

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut body = String::new();

    for h in handles {
        let (label, cmd_str, outcome) = match h.await {
            Ok(v) => v,
            Err(e) => (
                "check".to_string(),
                String::new(),
                Err(format!("worker join error: {e}")),
            ),
        };

        match outcome {
            Ok(res) => {
                let ok = !res.timed_out && res.exit_code == Some(0);
                if ok {
                    passed += 1;
                } else {
                    failed += 1;
                }
                let status_str = if res.timed_out {
                    "TIMEOUT".to_string()
                } else if ok {
                    "PASS (exit 0)".to_string()
                } else {
                    format!(
                        "FAIL (exit {})",
                        res.exit_code
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "signal".to_string())
                    )
                };
                let _ = writeln!(
                    body,
                    "== [{status_str}] {label} ({}ms) ==\n  cmd: {cmd_str}",
                    res.duration_ms
                );
                let formatted = if full_mode {
                    res.combined_output.trim().to_string()
                } else {
                    fold_compact_output(&res.combined_output, ok)
                };
                if !formatted.is_empty() {
                    for line in formatted.lines() {
                        let _ = writeln!(body, "  {line}");
                    }
                }
            }
            Err(err) => {
                failed += 1;
                let _ = writeln!(body, "== [SKIPPED/ERROR] {label} ==\n  cmd: {cmd_str}\n  {err}");
            }
        }
        body.push('\n');
    }

    let summary = format!(
        "Checks summary: {passed} passed, {failed} failed/skipped (mode={})\n\n{}",
        if full_mode { "full" } else { "compact" },
        body.trim_end()
    );
    Ok(summary)
}

pub fn allow_outside_cwd() -> bool {
    std::env::var("AGY_INTEL_ALLOW_OUTSIDE_CWD")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE"))
}

pub fn resolve_bounded_cwd(
    workspace_root: &Path,
    sub_cwd: Option<&str>,
    allow_outside: bool,
) -> Result<PathBuf, String> {
    let clean_root = normalize_existing_path(workspace_root);
    let Some(raw) = sub_cwd.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(clean_root);
    };
    let candidate = PathBuf::from(raw);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        clean_root.join(candidate)
    };
    if !joined.is_dir() {
        return Err(format!("check cwd is not an existing directory: {}", joined.display()));
    }
    let clean_target = normalize_existing_path(&joined);
    if !allow_outside && !path_within_workspace(&clean_target, &clean_root) {
        return Err(format!(
            "cwd '{}' escapes workspace boundary '{}'",
            clean_target.display(),
            clean_root.display()
        ));
    }
    Ok(clean_target)
}

pub fn path_within_workspace(target: &Path, root: &Path) -> bool {
    let t = lexical_normalize(&strip_verbatim_prefix(target));
    let r = lexical_normalize(&strip_verbatim_prefix(root));
    let t_comps: Vec<String> = t
        .components()
        .map(|c| component_key(&c))
        .collect();
    let r_comps: Vec<String> = r
        .components()
        .map(|c| component_key(&c))
        .collect();
    if t_comps.len() < r_comps.len() {
        return false;
    }
    t_comps[..r_comps.len()] == r_comps[..]
}

pub fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn component_key(c: &Component<'_>) -> String {
    let s = c.as_os_str().to_string_lossy();
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

pub async fn run_single_shell_command(
    cmd_text: &str,
    work_dir: &Path,
    timeout_sec: u64,
) -> ShellRunResult {
    let started = Instant::now();
    let mut cmd = build_platform_shell(cmd_text);
    cmd.current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if std::env::var_os("CI").is_none() {
        cmd.env("CI", "1");
    }
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return ShellRunResult {
                exit_code: Some(-1),
                timed_out: false,
                duration_ms: started.elapsed().as_millis(),
                combined_output: format!("failed to spawn shell command: {e}"),
            };
        }
    };

    let child_pid = child.id();
    match tokio::time::timeout(Duration::from_secs(timeout_sec), child.wait_with_output()).await {
        Ok(Ok(output)) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let combined = merge_streams(&stdout, &stderr);
            ShellRunResult {
                exit_code: output.status.code(),
                timed_out: false,
                duration_ms: started.elapsed().as_millis(),
                combined_output: combined,
            }
        }
        Ok(Err(e)) => ShellRunResult {
            exit_code: Some(-1),
            timed_out: false,
            duration_ms: started.elapsed().as_millis(),
            combined_output: format!("command wait failed: {e}"),
        },
        Err(_) => {
            if let Some(pid) = child_pid {
                kill_process_tree(pid).await;
            }
            ShellRunResult {
                exit_code: None,
                timed_out: true,
                duration_ms: started.elapsed().as_millis(),
                combined_output: format!("command timed out after {timeout_sec}s"),
            }
        }
    }
}

fn build_platform_shell(cmd_text: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut c = tokio::process::Command::new("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-Command", cmd_text]);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = tokio::process::Command::new("sh");
        c.args(["-c", cmd_text]);
        c
    }
}

async fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let mut tk = tokio::process::Command::new("taskkill.exe");
        tk.args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = tk.status().await;
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
    }
}

fn merge_streams(stdout: &str, stderr: &str) -> String {
    let a = stdout.trim_end();
    let b = stderr.trim_end();
    match (a.is_empty(), b.is_empty()) {
        (true, true) => String::new(),
        (false, true) => a.to_string(),
        (true, false) => b.to_string(),
        (false, false) => format!("{a}\n{b}"),
    }
}

pub fn fold_compact_output(raw: &str, succeeded: bool) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }

    let max_keep = if succeeded { 12 } else { 40 };
    if lines.len() <= max_keep {
        return lines.join("\n");
    }

    let head = max_keep / 2;
    let tail = max_keep - head;
    let omitted = lines.len() - max_keep;
    let mut out = Vec::with_capacity(max_keep + 1);
    out.extend_from_slice(&lines[..head]);
    out.push("");
    let mut joined = out.join("\n");
    let _ = writeln!(joined, "... ({omitted} line(s) folded; pass outputMode='full' for complete log) ...");
    joined.push_str(&lines[lines.len() - tail..].join("\n"));
    joined
}
