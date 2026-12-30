use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Instant;

use agy_intel::ops::checks::execute_run_checks;
use agy_intel::ops::edits::execute_apply_edits;
use agy_intel::ops::search::execute_batch_search;
use agy_intel::ops::slices::execute_read_slices;
use serde_json::{json, Value};

fn run_git_init_fixture(dir: &std::path::Path) {
    for args in [
        &["init"][..],
        &["config", "user.name", "Fixture Tester"][..],
        &["config", "user.email", "fixture@example.com"][..],
        &["add", "."][..],
        &["commit", "-m", "seed fixture commit"][..],
    ] {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git fixture setup command failed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[tokio::test]
async fn batch_search_parallel_walk_lockfile_and_hardened_readonly_git() {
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
    std::fs::write(dir.path().join(".gitignore"), "ignored_secret.log\n").unwrap();
    std::fs::write(
        dir.path().join("ignored_secret.log"),
        "TOKEN_HIDDEN_BY_GITIGNORE=1\n",
    )
    .unwrap();

    run_git_init_fixture(dir.path());
    let cwd = dir.path().to_string_lossy().to_string();

    let out = execute_batch_search(&json!({
        "cwd": cwd,
        "queries": [
            { "type": "text", "pattern": "compute_alpha" },
            { "type": "regex", "pattern": "compute(Alpha|Beta)", "caseSensitive": true },
            { "type": "glob", "pattern": "*.rs|*.ts" },
            { "type": "fuzzy", "pattern": "betats" },
            { "type": "text", "pattern": "TOKEN_HIDDEN_BY_GITIGNORE" },
            { "type": "text", "pattern": "TOKEN_HIDDEN_BY_GITIGNORE", "includeIgnored": true }
        ]
    }))
    .await
    .unwrap();

    assert!(
        out.contains("src/alpha.rs:L1"),
        "expected alpha.rs match in:\n{out}"
    );
    assert!(
        !out.contains("Cargo.lock"),
        "expected Cargo.lock skipped by default in text search:\n{out}"
    );
    assert!(
        out.contains("src/beta.ts:L1"),
        "expected regex match in:\n{out}"
    );
    assert!(
        out.contains("src/beta.ts"),
        "expected glob/fuzzy match in:\n{out}"
    );
    assert!(
        out.contains("## Query 5 [text] TOKEN_HIDDEN_BY_GITIGNORE\n  (no matches)"),
        "expected .gitignore respected by default in:\n{out}"
    );
    assert!(
        out.contains("## Query 6 [text] TOKEN_HIDDEN_BY_GITIGNORE\n  ignored_secret.log:L1"),
        "expected includeIgnored=true to find ignored_secret.log in:\n{out}"
    );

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

    // Read-only git queries work; branch creation & mutating commands rejected
    let git_out = execute_batch_search(&json!({
        "cwd": cwd,
        "queries": [
            { "type": "git", "pattern": "log --oneline -1" },
            { "type": "git", "pattern": "branch --show-current" },
            { "type": "git", "pattern": "branch -a" },
            { "type": "git", "pattern": "branch evil-created-branch" },
            { "type": "git", "pattern": "branch -D main" },
            { "type": "git", "pattern": "commit -m forbidden" },
            { "type": "git", "pattern": "-c core.editor=calc status" }
        ]
    }))
    .await
    .unwrap();

    assert!(
        git_out.contains("seed fixture commit"),
        "expected deterministic temp commit in:\n{git_out}"
    );
    assert!(
        git_out.contains("rejects positional branch names"),
        "expected branch creation rejection in:\n{git_out}"
    );
    assert!(
        git_out.contains("mutating or unsupported git branch flag rejected"),
        "expected branch -D rejection in:\n{git_out}"
    );
    assert!(git_out.contains("not in read-only allowlist"));
    assert!(git_out.contains("disallowed in read-only mode"));

    // Confirm evil-created-branch was truly NOT created in git
    let check_branch = Command::new("git")
        .args(["branch", "--list", "evil-created-branch"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&check_branch.stdout).trim().is_empty(),
        "evil-created-branch must not exist"
    );
}

#[test]
fn read_slices_supports_windows_absolute_line_ranges_generics_and_multilang_symbols() {
    let dir = tempfile::tempdir().unwrap();
    let rs_path = dir.path().join("sample.rs");
    std::fs::write(
        &rs_path,
        concat!(
            "pub struct Cache<K, V>(std::marker::PhantomData<(K, V)>);\n",
            "impl<K, V> Cache<K, V> {\n",
            "    pub fn get(&self) -> usize {\n",
            "        42\n",
            "    }\n",
            "}\n",
            "impl<K, V> std::fmt::Display for Cache<K, V> {\n",
            "    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {\n",
            "        write!(f, \"cache\")\n",
            "    }\n",
            "}\n",
            "pub fn greet() -> &'static str {\n",
            "    \"hi\"\n",
            "}\n",
        ),
    )
    .unwrap();

    std::fs::write(
        dir.path().join("service.ts"),
        "export class Service {\n  start(): number {\n    return 7;\n  }\n}\n",
    )
    .unwrap();

    std::fs::write(
        dir.path().join("pipe.py"),
        "class Pipeline:\n    def process(self, x: int) -> int:\n        return x + 1\n",
    )
    .unwrap();

    std::fs::write(
        dir.path().join("store.dart"),
        "class CounterStore {\n  int value = 0;\n  void increment() {\n    value += 1;\n  }\n}\n",
    )
    .unwrap();

    let abs_spec = format!("{}:1-5,12-14", rs_path.display());
    let out = execute_read_slices(&json!({
        "cwd": dir.path().to_string_lossy(),
        "lineRanges": [abs_spec],
        "symbols": [
            "sample.rs::greet,Cache.get,Cache<K, V>::get,Display.fmt,WrongParent.greet",
            "service.ts::Service.start",
            "pipe.py::Pipeline.process",
            "store.dart::CounterStore.increment"
        ]
    }))
    .unwrap();

    assert!(out.contains("[L1-L5 of 14]"), "got:\n{out}");
    assert!(out.contains("fn greet [L12-L14]"), "got:\n{out}");
    assert!(out.contains("method get [L3-L5]"), "got:\n{out}");
    assert!(out.contains("method fmt [L8-L10]"), "got:\n{out}");
    assert!(
        out.contains("WrongParent.greet [NOT FOUND]"),
        "qualified mismatch must not match top-level greet:\n{out}"
    );
    assert!(out.contains("service.ts :: method start [L2-L4]"), "got:\n{out}");
    assert!(out.contains("pipe.py :: method process [L2-L3]"), "got:\n{out}");
    assert!(
        out.contains("store.dart :: method increment [L3-L5]"),
        "got:\n{out}"
    );
}

#[tokio::test]
async fn apply_edits_atomicity_crlf_bom_drift_duplicate_rollback_best_effort_and_verify() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().to_string();

    // 1. CRLF + UTF-8 BOM preservation + drift auto-recovery + inline verify
    let crlf_file = dir.path().join("win.rs");
    let mut initial_bytes = Vec::new();
    initial_bytes.extend_from_slice("\u{feff}".as_bytes());
    initial_bytes.extend_from_slice(
        b"fn one() -> i32 {\r\n    1\r\n}\r\nfn two() -> i32 {\r\n    2\r\n}\r\n",
    );
    std::fs::write(&crlf_file, &initial_bytes).unwrap();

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

    assert!(
        res.contains("auto-recovered"),
        "expected drift recovery in:\n{res}"
    );
    assert!(
        res.contains("VERIFY_OK"),
        "expected inline verify output in:\n{res}"
    );
    assert!(dir.path().join("sub/created.txt").is_file());

    let updated_bytes = std::fs::read(&crlf_file).unwrap();
    assert!(
        updated_bytes.starts_with("\u{feff}".as_bytes()),
        "UTF-8 BOM must be preserved"
    );
    let updated_str = std::str::from_utf8(&updated_bytes).unwrap();
    assert!(
        updated_str.contains("    22\r\n"),
        "CRLF line endings must be preserved"
    );

    // 2. Duplicate target file in same batch is rejected atomically
    let before_dup = std::fs::read(&crlf_file).unwrap();
    let dup_res = execute_apply_edits(&json!({
        "cwd": cwd,
        "bestEffort": false,
        "edits": [
            { "path": "win.rs", "hunks": [{ "target": "    1", "replacement": "    11" }] },
            { "path": "win.rs", "hunks": [{ "target": "    22", "replacement": "    33" }] }
        ]
    }))
    .await;
    assert!(dup_res.is_err());
    assert!(
        dup_res.unwrap_err().contains("duplicate target file"),
        "expected duplicate file rejection"
    );
    assert_eq!(std::fs::read(&crlf_file).unwrap(), before_dup);

    // 3. True disk rollback when mid-batch write fails (readonly second file)
    let file_a = dir.path().join("rollback_a.txt");
    let file_b = dir.path().join("rollback_b.txt");
    std::fs::write(&file_a, "original_a\n").unwrap();
    std::fs::write(&file_b, "original_b\n").unwrap();

    let mut perms_b = std::fs::metadata(&file_b).unwrap().permissions();
    perms_b.set_readonly(true);
    std::fs::set_permissions(&file_b, perms_b.clone()).unwrap();

    let rb_res = execute_apply_edits(&json!({
        "cwd": cwd,
        "bestEffort": false,
        "edits": [
            { "path": "rollback_a.txt", "hunks": [{ "target": "original_a", "replacement": "mutated_a" }] },
            { "path": "rollback_b.txt", "hunks": [{ "target": "original_b", "replacement": "mutated_b" }] }
        ]
    }))
    .await;

    // Clear readonly immediately so TempDir cleans up cleanly on Windows
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file_b, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    #[cfg(not(unix))]
    {
        #[allow(clippy::permissions_set_readonly_false)]
        perms_b.set_readonly(false);
        std::fs::set_permissions(&file_b, perms_b).unwrap();
    }

    assert!(rb_res.is_err(), "expected disk write failure on readonly file");
    let rb_err = rb_res.unwrap_err();
    assert!(
        rb_err.contains("rolled back 1 prior file(s)"),
        "expected rollback confirmation in:\n{rb_err}"
    );
    assert_eq!(
        std::fs::read_to_string(&file_a).unwrap(),
        "original_a\n",
        "rollback_a.txt must be restored verbatim after rollback_b.txt failed"
    );

    // 4. bestEffort=true applies valid file while reporting failing file
    let be_out = execute_apply_edits(&json!({
        "cwd": cwd,
        "bestEffort": true,
        "edits": [
            { "path": "rollback_a.txt", "hunks": [{ "target": "original_a", "replacement": "partial_ok_a" }] },
            { "path": "missing_file.txt", "hunks": [{ "target": "x", "replacement": "y" }] }
        ]
    }))
    .await
    .unwrap();
    assert!(be_out.contains("1 file(s) succeeded, 1 failed"), "got:\n{be_out}");
    assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "partial_ok_a\n");

    // 5. Workspace boundary escape & .git write blocked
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
async fn run_checks_concurrent_full_compact_fail_fast_timeout_and_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_string_lossy().to_string();

    // 1. Full mode preserves every line
    let full_out = execute_run_checks(&json!({
        "cwd": cwd,
        "outputMode": "full",
        "commands": [
            { "name": "echo-a", "command": "Write-Output 'WARN_VISIBLE_A'" },
            { "name": "echo-b", "command": "Write-Output 'OK_B'" }
        ]
    }))
    .await
    .unwrap();
    assert!(
        full_out.contains("2 passed, 0 failed/skipped (mode=full)"),
        "got:\n{full_out}"
    );
    assert!(full_out.contains("WARN_VISIBLE_A") && full_out.contains("OK_B"));

    // 2. Compact mode folds long logs
    let compact_out = execute_run_checks(&json!({
        "cwd": cwd,
        "outputMode": "compact",
        "commands": [
            { "name": "verbose", "command": "1..30 | ForEach-Object { Write-Output \"line-$_\" }" }
        ]
    }))
    .await
    .unwrap();
    assert!(
        compact_out.contains("line(s) folded"),
        "expected compact folding in:\n{compact_out}"
    );

    // 3. failFast skips subsequent commands when concurrency=1
    let ff_out = execute_run_checks(&json!({
        "cwd": cwd,
        "concurrency": 1,
        "failFast": true,
        "commands": [
            { "name": "step-fail", "command": "exit 1" },
            { "name": "step-skip", "command": "Write-Output ('MARKER_' + 'UNREACHED')" }
        ]
    }))
    .await
    .unwrap();
    assert!(
        ff_out.contains("skipped due to failFast") && !ff_out.contains("MARKER_UNREACHED"),
        "expected failFast skip in:\n{ff_out}"
    );

    // 4. Timeout kills hung child process tree + boundary check rejects escaping cwd
    let t0 = Instant::now();
    let timeout_and_esc = execute_run_checks(&json!({
        "cwd": cwd,
        "commands": [
            { "name": "slow-sleep", "command": "Start-Sleep -Seconds 30", "timeoutSec": 5 },
            { "name": "escape-cwd", "command": "Write-Output 'NO'", "cwd": ".." }
        ]
    }))
    .await
    .unwrap();
    let elapsed_secs = t0.elapsed().as_secs();
    assert!(
        timeout_and_esc.contains("[TIMEOUT] slow-sleep"),
        "expected TIMEOUT status in:\n{timeout_and_esc}"
    );
    assert!(
        elapsed_secs < 15,
        "expected process-tree kill shortly after 5s timeout, took {elapsed_secs}s"
    );
    assert!(
        timeout_and_esc.contains("escapes workspace boundary"),
        "expected cwd boundary rejection in:\n{timeout_and_esc}"
    );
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
    assert!(
        msg.contains("Live LSP ready: rust (rust-analyzer)"),
        "expected Live LSP readiness hint in:\n{msg}"
    );
    assert!(
        msg.len() <= 1500,
        "snapshot exceeded 1500B: {}",
        msg.len()
    );
    assert!(
        elapsed_ms < 1000,
        "expected fast native hook startup, took {elapsed_ms}ms"
    );
}

#[test]
fn native_session_start_hook_detects_monorepo_subproject_lsps() {
    let bin = env!("CARGO_BIN_EXE_agy-intel");
    let dir = tempfile::tempdir().unwrap();

    // Monorepo root has Gradle (no jdtls), while depth-1 subfolders have Rust + TypeScript
    std::fs::write(dir.path().join("build.gradle"), "plugins {}\n").unwrap();
    for sub in ["alpha-mod", "beta-mod", "gamma-mod", "delta-mod"] {
        let p = dir.path().join(sub);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("build.gradle"), "// sub\n").unwrap();
    }
    let rust_sub = dir.path().join("rust-core");
    std::fs::create_dir_all(&rust_sub).unwrap();
    std::fs::write(
        rust_sub.join("Cargo.toml"),
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();

    let web_sub = dir.path().join("web-client");
    std::fs::create_dir_all(&web_sub).unwrap();
    std::fs::write(web_sub.join("package.json"), "{\"name\":\"web\"}\n").unwrap();

    let mut child = Command::new(bin)
        .args(["--hook", "session-start"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn hook");

    let payload = json!({ "cwd": dir.path().to_string_lossy() }).to_string();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();

    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());

    let parsed: Value = serde_json::from_slice(&output.stdout).unwrap();
    let msg = parsed["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .unwrap();

    assert!(msg.contains("Project: build.gradle"), "got:\n{msg}");
    assert!(
        msg.contains("Subprojects:")
            && msg.contains("rust-core/Cargo.toml")
            && msg.contains("web-client/package.json"),
        "expected distinct subprojects prioritized in:\n{msg}"
    );
    assert!(
        msg.contains("Live LSP ready: rust (rust-analyzer), ts/js (typescript-language-server)"),
        "expected monorepo subproject LSPs detected in:\n{msg}"
    );
}
