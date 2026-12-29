use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Instant;

use agy_intel::ops::checks::execute_run_checks;
use agy_intel::ops::edits::execute_apply_edits;
use agy_intel::ops::search::execute_batch_search;
use agy_intel::ops::slices::execute_read_slices;
use serde_json::{json, Value};

#[tokio::test]
async fn batch_search_text_regex_glob_fuzzy_lockfile_and_readonly_git() {
    let dir = tempfile::tempdir().unwrap();
    let src_dir = dir.path().join("src");
    std::fs::create_dir_all(&src_dir).unwrap();

    std::fs::write(
        src_dir.join("alpha.rs"),
        "pub fn compute_alpha(x: i32) -> i32 {\n    x + 1\n}\n",
    )
    .unwrap();
    std::fs::write(
        src_dir.join("beta.ts"),
        "export function computeBeta(v: number): number {\n  return v * 2;\n}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("Cargo.lock"),
        "[[package]]\nname = \"compute_alpha_lock_hidden\"\n",
    )
    .unwrap();

    let cwd = dir.path().to_string_lossy().to_string();

    let out = execute_batch_search(&json!({
        "cwd": cwd,
        "queries": [
            { "type": "text", "pattern": "compute_alpha" },
            { "type": "regex", "pattern": "compute(Alpha|Beta)", "caseSensitive": true },
            { "type": "glob", "pattern": "*.rs|*.ts" },
            { "type": "fuzzy", "pattern": "betats" }
        ]
    }))
    .await
    .unwrap();

    assert!(out.contains("src/alpha.rs:L1"), "expected alpha.rs match in:\n{out}");
    assert!(
        !out.contains("Cargo.lock"),
        "expected Cargo.lock skipped by default in text search:\n{out}"
    );
    assert!(out.contains("src/beta.ts:L1"), "expected regex match in:\n{out}");
    assert!(out.contains("src/beta.ts"), "expected glob/fuzzy match in:\n{out}");

    // Explicit path override searches Cargo.lock when asked
    let lock_out = execute_batch_search(&json!({
        "cwd": cwd,
        "queries": [
            { "type": "text", "pattern": "compute_alpha_lock_hidden", "path": "Cargo.lock" }
        ]
    }))
    .await
    .unwrap();
    assert!(lock_out.contains("Cargo.lock:L2"));

    // Read-only git works on repo root, mutating git rejected
    let repo_root = env!("CARGO_MANIFEST_DIR");
    let git_out = execute_batch_search(&json!({
        "cwd": repo_root,
        "queries": [
            { "type": "git", "pattern": "log --oneline -1" },
            { "type": "git", "pattern": "commit -m forbidden" },
            { "type": "git", "pattern": "-c core.editor=calc status" }
        ]
    }))
    .await
    .unwrap();
    assert!(git_out.contains("initial release") || git_out.contains("AGENTS.md") || git_out.contains("fix(rust)"));
    assert!(git_out.contains("not in read-only allowlist"));
    assert!(git_out.contains("disallowed in read-only mode"));
}

#[test]
fn read_slices_supports_windows_absolute_line_ranges_and_ast_symbols() {
    let dir = tempfile::tempdir().unwrap();
    let rs_path = dir.path().join("sample.rs");
    std::fs::write(
        &rs_path,
        "pub struct Calc;\nimpl Calc {\n    pub fn double(v: i32) -> i32 {\n        v * 2\n    }\n}\npub fn greet() -> &'static str {\n    \"hi\"\n}\n",
    )
    .unwrap();

    let abs_spec = format!("{}:1-3,7-9", rs_path.display());
    let out = execute_read_slices(&json!({
        "cwd": dir.path().to_string_lossy(),
        "lineRanges": [abs_spec],
        "symbols": ["sample.rs::greet,Calc.double"]
    }))
    .unwrap();

    assert!(out.contains("[L1-L3 of 9]"), "got:\n{out}");
    assert!(out.contains("fn greet [L7-L9]"), "got:\n{out}");
    assert!(out.contains("method double [L3-L5]"), "got:\n{out}");
}

#[tokio::test]
async fn apply_edits_atomicity_crlf_bom_drift_boundary_and_verify() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().to_string();

    // 1. CRLF + UTF-8 BOM preservation
    let crlf_file = dir.path().join("win.rs");
    let mut initial_bytes = Vec::new();
    initial_bytes.extend_from_slice("\u{feff}".as_bytes());
    initial_bytes.extend_from_slice(b"fn one() -> i32 {\r\n    1\r\n}\r\nfn two() -> i32 {\r\n    2\r\n}\r\n");
    std::fs::write(&crlf_file, &initial_bytes).unwrap();

    // Pass stringified JSON edits (hub-2.43.1 lazy mode format) + drifted startLine (L30 instead of L4, drift <= 50)
    let edits_str = serde_json::to_string(&json!([
        {
            "path": "win.rs",
            "hunks": [
                {
                    "target": "fn two() -> i32 {\n    2\n}",
                    "replacement": "fn two() -> i32 {\n    22\n}",
                    "startLine": 30,
                    "endLine": 35
                }
            ]
        },
        {
            "path": "sub/created.txt",
            "create": "hello world\n"
        }
    ]))
    .unwrap();

    let res = execute_apply_edits(&json!({
        "cwd": cwd,
        "edits": edits_str,
        "diff": true,
        "verify": "Write-Output 'VERIFY_OK'"
    }))
    .await
    .unwrap();

    assert!(res.contains("auto-recovered"), "expected drift recovery in:\n{res}");
    assert!(res.contains("VERIFY_OK"), "expected inline verify output in:\n{res}");
    assert!(dir.path().join("sub/created.txt").is_file());

    let updated_bytes = std::fs::read(&crlf_file).unwrap();
    assert!(updated_bytes.starts_with("\u{feff}".as_bytes()), "UTF-8 BOM must be preserved");
    let updated_str = std::str::from_utf8(&updated_bytes).unwrap();
    assert!(updated_str.contains("    22\r\n"), "CRLF line endings must be preserved");

    // 2. Atomic rollback when bestEffort=false and second file fails
    let before_rollback = std::fs::read(&crlf_file).unwrap();
    let bad_batch = execute_apply_edits(&json!({
        "cwd": cwd,
        "bestEffort": false,
        "edits": [
            {
                "path": "win.rs",
                "hunks": [{ "target": "22", "replacement": "999" }]
            },
            {
                "path": "win.rs",
                "hunks": [{ "target": "NON_EXISTENT_LINE_XYZ", "replacement": "0" }]
            }
        ]
    }))
    .await;
    assert!(bad_batch.is_err(), "expected atomic failure");
    assert_eq!(
        std::fs::read(&crlf_file).unwrap(),
        before_rollback,
        "0 bytes should change on atomic failure"
    );

    // 3. Workspace boundary escape & .git write blocked
    let esc = execute_apply_edits(&json!({
        "cwd": cwd,
        "edits": [{ "path": "../escape.txt", "create": "bad" }]
    }))
    .await;
    assert!(esc.is_err() && esc.unwrap_err().contains("escapes workspace"));

    let git_esc = execute_apply_edits(&json!({
        "cwd": cwd,
        "edits": [{ "path": ".git/config", "create": "bad" }]
    }))
    .await;
    assert!(git_esc.is_err() && git_esc.unwrap_err().contains(".git"));
}

#[tokio::test]
async fn run_checks_concurrent_and_full_mode() {
    let dir = tempfile::tempdir().unwrap();
    let out = execute_run_checks(&json!({
        "cwd": dir.path().to_string_lossy(),
        "outputMode": "full",
        "commands": [
            { "name": "echo-a", "command": "Write-Output 'WARN_VISIBLE_A'" },
            { "name": "echo-b", "command": "Write-Output 'OK_B'" }
        ]
    }))
    .await
    .unwrap();

    assert!(out.contains("2 passed, 0 failed/skipped (mode=full)"), "got:\n{out}");
    assert!(out.contains("WARN_VISIBLE_A") && out.contains("OK_B"));
}

#[test]
fn native_session_start_hook_outputs_valid_inject_steps_fast() {
    let bin = env!("CARGO_BIN_EXE_agy-intel");
    let repo_root = env!("CARGO_MANIFEST_DIR");

    let t0 = Instant::now();
    let mut child = Command::new(bin)
        .args(["--hook", "session-start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn hook");

    let payload = json!({ "cwd": repo_root }).to_string();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();

    let output = child.wait_with_output().unwrap();
    let elapsed_ms = t0.elapsed().as_millis();
    assert!(output.status.success());

    let parsed: Value =
        serde_json::from_slice(&output.stdout).expect("valid SessionStart hook JSON");
    let msg = parsed["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("injectSteps systemMessage present");

    assert!(msg.contains("[agy-intel startup snapshot]"), "got:\n{msg}");
    assert!(msg.contains("Cargo.toml"), "expected Cargo.toml in:\n{msg}");
    assert!(msg.len() <= 1500, "snapshot exceeded 1500B: {}", msg.len());
    assert!(
        elapsed_ms < 1000,
        "expected fast native hook startup, took {elapsed_ms}ms"
    );
}
