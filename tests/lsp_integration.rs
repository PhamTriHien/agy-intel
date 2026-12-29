use std::time::Duration;

use agy_intel::lsp::pool::{LspPool, LspQueryItem};
use agy_intel::lsp::registry::{probe_lsp_family, LspAvailability, LspFamily};
use agy_intel::ops::edits::execute_apply_edits_with_lsp;
use serde_json::json;

#[tokio::test]
async fn honest_error_when_lsp_server_missing() {
    let probe = probe_lsp_family(LspFamily::Go, false).await;
    if matches!(probe, LspAvailability::Available(_)) {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("go.mod"), "module example.com/test\ngo 1.22\n").unwrap();
    std::fs::write(dir.path().join("main.go"), "package main\nfunc main() {}\n").unwrap();

    let pool = LspPool::new();
    let out = pool
        .execute_batch(
            Some(&dir.path().to_string_lossy()),
            &[LspQueryItem {
                op: "hover".to_string(),
                file: Some("main.go".to_string()),
                line: Some(2),
                symbol: Some("main".to_string()),
                language: Some("go".to_string()),
                ..Default::default()
            }],
            Some(10),
        )
        .await
        .unwrap();

    assert!(
        out.contains("unavailable") && out.contains("gopls"),
        "expected honest missing server error, got:\n{out}"
    );
}

#[tokio::test]
async fn live_dart_lsp_semantic_queries_and_diagnostics() {
    let probe = probe_lsp_family(LspFamily::Dart, true).await;
    assert!(
        matches!(probe, LspAvailability::Available(_)),
        "expected Dart SDK LSP to be detected on this machine, got: {probe:?}"
    );

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("pubspec.yaml"),
        "name: agy_intel_dart_fixture\nenvironment:\n  sdk: '^3.0.0'\n",
    )
    .unwrap();
    let lib_dir = dir.path().join("lib");
    std::fs::create_dir_all(&lib_dir).unwrap();

    std::fs::write(
        lib_dir.join("math_ops.dart"),
        "int computeSum(int a, int b) {\n  return a + b;\n}\n",
    )
    .unwrap();

    std::fs::write(
        lib_dir.join("consumer.dart"),
        "import 'math_ops.dart';\n\nint runCalc() {\n  return computeSum(10, 20);\n}\n",
    )
    .unwrap();

    std::fs::write(
        lib_dir.join("broken.dart"),
        "int badAssign() {\n  int x = 'not_an_int';\n  return x;\n}\n",
    )
    .unwrap();

    let pool = LspPool::new();
    let cwd_str = dir.path().to_string_lossy().to_string();

    let batch_out = pool
        .execute_batch(
            Some(&cwd_str),
            &[
                LspQueryItem {
                    op: "hover".to_string(),
                    file: Some("lib/consumer.dart".to_string()),
                    line: Some(4),
                    symbol: Some("computeSum".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "definition".to_string(),
                    file: Some("lib/consumer.dart".to_string()),
                    line: Some(4),
                    symbol: Some("computeSum".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "references".to_string(),
                    file: Some("lib/math_ops.dart".to_string()),
                    line: Some(1),
                    symbol: Some("computeSum".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "document_symbols".to_string(),
                    file: Some("lib/math_ops.dart".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "diagnostics".to_string(),
                    file: Some("lib/broken.dart".to_string()),
                    ..Default::default()
                },
            ],
            Some(30),
        )
        .await
        .expect("live Dart LSP batch should succeed");

    assert!(
        batch_out.contains("int computeSum(int a, int b)"),
        "expected hover/definition signature in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("lib/math_ops.dart:L1"),
        "expected definition jump to lib/math_ops.dart:L1 in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("lib/consumer.dart:L4"),
        "expected reference in lib/consumer.dart:L4 in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("ERROR") && batch_out.contains("broken.dart"),
        "expected real compiler diagnostic ERROR on broken.dart in:\n{batch_out}"
    );

    let active = pool.active_sessions_info().await;
    assert_eq!(active.len(), 1, "expected 1 warm Dart LSP session");

    let closed = pool.shutdown_all().await;
    assert_eq!(closed, 1);
    assert!(pool.active_sessions_info().await.is_empty());
}

#[tokio::test]
async fn live_rust_analyzer_full_ops_rename_preview_and_cross_file_sync() {
    let probe = probe_lsp_family(LspFamily::Rust, true).await;
    assert!(
        matches!(probe, LspAvailability::Available(_)),
        "expected rust-analyzer to be installed and detected, got: {probe:?}"
    );

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"agy_intel_ra_fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let src_dir = dir.path().join("src");
    std::fs::create_dir_all(&src_dir).unwrap();

    let lib_src = concat!(
        "pub struct Pair {\n",
        "    pub left: i64,\n",
        "    pub right: i64,\n",
        "}\n",
        "pub trait Compute {\n",
        "    fn eval(&self) -> i64;\n",
        "}\n",
        "impl Compute for Pair {\n",
        "    fn eval(&self) -> i64 {\n",
        "        self.left + self.right\n",
        "    }\n",
        "}\n",
        "pub fn add_pair(p: Pair) -> i64 {\n",
        "    p.eval()\n",
        "}\n",
    );
    std::fs::write(src_dir.join("lib.rs"), lib_src).unwrap();

    let main_src = concat!(
        "use agy_intel_ra_fixture::{add_pair, Pair};\n\n",
        "fn run_helper() -> i64 {\n",
        "    add_pair(Pair { left: 7, right: 11 })\n",
        "}\n\n",
        "fn main() {\n",
        "    let total = run_helper();\n",
        "    println!(\"{total}\");\n",
        "}\n",
    );
    std::fs::write(src_dir.join("main.rs"), main_src).unwrap();

    let pool = LspPool::new();
    let cwd_str = dir.path().to_string_lossy().to_string();

    let batch_out = pool
        .execute_batch(
            Some(&cwd_str),
            &[
                LspQueryItem {
                    op: "hover".to_string(),
                    file: Some("src/main.rs".to_string()),
                    line: Some(4),
                    symbol: Some("add_pair".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "definition".to_string(),
                    file: Some("src/main.rs".to_string()),
                    line: Some(4),
                    symbol: Some("add_pair".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "type_definition".to_string(),
                    file: Some("src/lib.rs".to_string()),
                    line: Some(13),
                    symbol: Some("p".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "implementation".to_string(),
                    file: Some("src/lib.rs".to_string()),
                    line: Some(5),
                    symbol: Some("Compute".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "references".to_string(),
                    file: Some("src/lib.rs".to_string()),
                    line: Some(13),
                    symbol: Some("add_pair".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "incoming_calls".to_string(),
                    file: Some("src/lib.rs".to_string()),
                    line: Some(13),
                    symbol: Some("add_pair".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "outgoing_calls".to_string(),
                    file: Some("src/main.rs".to_string()),
                    line: Some(3),
                    symbol: Some("run_helper".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "workspace_symbols".to_string(),
                    symbol: Some("add_pair".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "rename_preview".to_string(),
                    file: Some("src/lib.rs".to_string()),
                    line: Some(13),
                    symbol: Some("add_pair".to_string()),
                    new_name: Some("sum_pair".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "diagnostics".to_string(),
                    file: Some("src/main.rs".to_string()),
                    ..Default::default()
                },
            ],
            Some(40),
        )
        .await
        .expect("live rust-analyzer full batch should succeed");

    assert!(
        batch_out.contains("add_pair") && batch_out.contains("i64"),
        "expected Rust hover type signature in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("src/lib.rs:L13"),
        "expected definition jump to src/lib.rs:L13 in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("src/lib.rs:L1"),
        "expected type_definition jump to struct Pair at L1 in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("src/lib.rs:L8"),
        "expected trait implementation jump to L8 in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("caller run_helper"),
        "expected incoming caller run_helper in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("callee add_pair"),
        "expected outgoing callee add_pair in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("Function add_pair") || batch_out.contains("add_pair (src/lib.rs"),
        "expected workspace_symbols match in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("preview rename -> 'sum_pair'") && batch_out.contains("disk untouched"),
        "expected rename_preview output in:\n{batch_out}"
    );
    assert_eq!(
        std::fs::read_to_string(src_dir.join("lib.rs")).unwrap(),
        lib_src,
        "rename_preview must never modify files on disk"
    );

    // Cross-file edit via apply_edits_with_lsp notifies warm rust-analyzer -> fresh error on main.rs
    execute_apply_edits_with_lsp(
        &json!({
            "cwd": cwd_str,
            "edits": [
                {
                    "path": "src/lib.rs",
                    "hunks": [
                        {
                            "target": "pub fn add_pair(p: Pair) -> i64 {",
                            "replacement": "pub fn add_pair(p: Pair, extra: i64) -> i64 {"
                        }
                    ]
                }
            ]
        }),
        Some(&pool),
    )
    .await
    .unwrap();

    let diag_after = pool
        .execute_batch(
            Some(&cwd_str),
            &[LspQueryItem {
                op: "diagnostics".to_string(),
                file: Some("src/main.rs".to_string()),
                ..Default::default()
            }],
            Some(30),
        )
        .await
        .unwrap();

    assert!(
        diag_after.contains("ERROR") && diag_after.contains("src/main.rs"),
        "expected fresh cross-file arity ERROR on src/main.rs after apply_edits sync:\n{diag_after}"
    );

    let closed = pool.shutdown_all().await;
    assert_eq!(closed, 1);
    assert!(pool.active_sessions_info().await.is_empty());
}

#[tokio::test]
async fn live_typescript_lsp_semantic_queries_and_rename_preview() {
    let probe = probe_lsp_family(LspFamily::TypeScript, true).await;
    assert!(
        matches!(probe, LspAvailability::Available(_)),
        "expected TypeScript LSP to be installed and detected, got: {probe:?}"
    );

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("tsconfig.json"),
        "{\n  \"compilerOptions\": {\n    \"strict\": true,\n    \"target\": \"ES2022\",\n    \"module\": \"ESNext\",\n    \"moduleResolution\": \"node\"\n  }\n}\n",
    )
    .unwrap();
    let src_dir = dir.path().join("src");
    std::fs::create_dir_all(&src_dir).unwrap();

    std::fs::write(
        src_dir.join("math.ts"),
        "export function multiplyPair(a: number, b: number): number {\n  return a * b;\n}\n",
    )
    .unwrap();
    std::fs::write(
        src_dir.join("app.ts"),
        "import { multiplyPair } from './math';\n\nexport const productValue = multiplyPair(6, 7);\n",
    )
    .unwrap();
    std::fs::write(
        src_dir.join("broken.ts"),
        "export const badNumber: number = 'not-a-number';\n",
    )
    .unwrap();

    let pool = LspPool::new();
    let cwd_str = dir.path().to_string_lossy().to_string();

    let out = pool
        .execute_batch(
            Some(&cwd_str),
            &[
                LspQueryItem {
                    op: "hover".to_string(),
                    file: Some("src/app.ts".to_string()),
                    line: Some(3),
                    symbol: Some("multiplyPair".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "definition".to_string(),
                    file: Some("src/app.ts".to_string()),
                    line: Some(3),
                    symbol: Some("multiplyPair".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "rename_preview".to_string(),
                    file: Some("src/math.ts".to_string()),
                    line: Some(1),
                    symbol: Some("multiplyPair".to_string()),
                    new_name: Some("scalePair".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "diagnostics".to_string(),
                    file: Some("src/broken.ts".to_string()),
                    ..Default::default()
                },
            ],
            Some(30),
        )
        .await
        .expect("live TypeScript LSP batch should succeed");

    assert!(
        out.contains("multiplyPair") && out.contains("number"),
        "expected TS hover signature in:\n{out}"
    );
    assert!(
        out.contains("src/math.ts:L1"),
        "expected TS definition jump in:\n{out}"
    );
    assert!(
        out.contains("preview rename -> 'scalePair'"),
        "expected TS rename_preview in:\n{out}"
    );
    assert!(
        out.contains("ERROR") && out.contains("broken.ts"),
        "expected TS type ERROR on broken.ts in:\n{out}"
    );

    assert_eq!(pool.shutdown_all().await, 1);
}

#[tokio::test]
async fn live_python_basedpyright_lsp_semantic_queries_and_rename_preview() {
    let probe = probe_lsp_family(LspFamily::Python, true).await;
    assert!(
        matches!(probe, LspAvailability::Available(_)),
        "expected basedpyright Python LSP to be installed and detected, got: {probe:?}"
    );

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("pyproject.toml"),
        "[project]\nname = \"agy-py-fixture\"\nversion = \"0.1.0\"\n\n[tool.basedpyright]\ntypeCheckingMode = \"standard\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("calc.py"),
        "def compute_area(width: int, height: int) -> int:\n    return width * height\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("app.py"),
        "from calc import compute_area\n\narea_val: int = compute_area(4, 5)\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("broken.py"),
        "bad_count: int = \"wrong_type\"\n",
    )
    .unwrap();

    let pool = LspPool::new();
    let cwd_str = dir.path().to_string_lossy().to_string();

    let out = pool
        .execute_batch(
            Some(&cwd_str),
            &[
                LspQueryItem {
                    op: "hover".to_string(),
                    file: Some("app.py".to_string()),
                    line: Some(3),
                    symbol: Some("compute_area".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "definition".to_string(),
                    file: Some("app.py".to_string()),
                    line: Some(3),
                    symbol: Some("compute_area".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "rename_preview".to_string(),
                    file: Some("calc.py".to_string()),
                    line: Some(1),
                    symbol: Some("compute_area".to_string()),
                    new_name: Some("calc_rect_area".to_string()),
                    ..Default::default()
                },
                LspQueryItem {
                    op: "diagnostics".to_string(),
                    file: Some("broken.py".to_string()),
                    ..Default::default()
                },
            ],
            Some(30),
        )
        .await
        .expect("live Python basedpyright LSP batch should succeed");

    assert!(
        out.contains("compute_area") && out.contains("int"),
        "expected Python hover signature in:\n{out}"
    );
    assert!(
        out.contains("calc.py:L1"),
        "expected Python definition jump in:\n{out}"
    );
    assert!(
        out.contains("preview rename -> 'calc_rect_area'"),
        "expected Python rename_preview in:\n{out}"
    );
    assert!(
        out.contains("ERROR") && out.contains("broken.py"),
        "expected Python type ERROR on broken.py in:\n{out}"
    );

    assert_eq!(pool.shutdown_all().await, 1);
}

#[tokio::test]
async fn lsp_pool_lru_eviction_and_idle_ttl_auto_reaper() {
    let ws_a = tempfile::tempdir().unwrap();
    std::fs::write(ws_a.path().join("tsconfig.json"), "{}\n").unwrap();
    std::fs::write(
        ws_a.path().join("a.ts"),
        "export const alphaVal: number = 10;\n",
    )
    .unwrap();

    let ws_b = tempfile::tempdir().unwrap();
    std::fs::write(ws_b.path().join("tsconfig.json"), "{}\n").unwrap();
    std::fs::write(
        ws_b.path().join("b.ts"),
        "export const betaVal: number = 20;\n",
    )
    .unwrap();

    // Pool with idle TTL = 2s and max_sessions = 1
    let pool = LspPool::with_limits(Some(Duration::from_secs(2)), 1);

    pool.execute_batch(
        Some(&ws_a.path().to_string_lossy()),
        &[LspQueryItem {
            op: "hover".to_string(),
            file: Some("a.ts".to_string()),
            line: Some(1),
            symbol: Some("alphaVal".to_string()),
            ..Default::default()
        }],
        Some(25),
    )
    .await
    .unwrap();

    let s1 = pool.active_sessions_info().await;
    assert_eq!(s1.len(), 1);
    assert!(s1[0].root_dir.ends_with(ws_a.path().file_name().unwrap()));

    // Opening 2nd workspace with max_sessions=1 must LRU-evict ws_a
    pool.execute_batch(
        Some(&ws_b.path().to_string_lossy()),
        &[LspQueryItem {
            op: "hover".to_string(),
            file: Some("b.ts".to_string()),
            line: Some(1),
            symbol: Some("betaVal".to_string()),
            ..Default::default()
        }],
        Some(25),
    )
    .await
    .unwrap();

    let s2 = pool.active_sessions_info().await;
    assert_eq!(s2.len(), 1, "LRU cap=1 must keep at most 1 warm session");
    assert!(
        s2[0].root_dir.ends_with(ws_b.path().file_name().unwrap()),
        "ws_b should remain after evicting ws_a"
    );

    // Wait > 2s idle TTL for background reaper to shut down ws_b automatically
    tokio::time::sleep(Duration::from_millis(3200)).await;
    let s3 = pool.active_sessions_info().await;
    assert!(
        s3.is_empty(),
        "expected background idle reaper to close idle LSP session, remaining: {:?}",
        s3.len()
    );
}
