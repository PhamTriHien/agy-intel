use agy_intel::lsp::pool::{LspPool, LspQueryItem};
use agy_intel::lsp::registry::{probe_lsp_family, LspAvailability, LspFamily};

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
                column: None,
                symbol: Some("main".to_string()),
                language: Some("go".to_string()),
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
                    column: None,
                    symbol: Some("computeSum".to_string()),
                    language: None,
                },
                LspQueryItem {
                    op: "definition".to_string(),
                    file: Some("lib/consumer.dart".to_string()),
                    line: Some(4),
                    column: None,
                    symbol: Some("computeSum".to_string()),
                    language: None,
                },
                LspQueryItem {
                    op: "references".to_string(),
                    file: Some("lib/math_ops.dart".to_string()),
                    line: Some(1),
                    column: None,
                    symbol: Some("computeSum".to_string()),
                    language: None,
                },
                LspQueryItem {
                    op: "document_symbols".to_string(),
                    file: Some("lib/math_ops.dart".to_string()),
                    line: None,
                    column: None,
                    symbol: None,
                    language: None,
                },
                LspQueryItem {
                    op: "diagnostics".to_string(),
                    file: Some("lib/broken.dart".to_string()),
                    line: None,
                    column: None,
                    symbol: None,
                    language: None,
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
async fn live_rust_analyzer_semantic_queries() {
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

    std::fs::write(
        src_dir.join("lib.rs"),
        "pub fn add_pair(left: i64, right: i64) -> i64 {\n    left + right\n}\n",
    )
    .unwrap();

    std::fs::write(
        src_dir.join("main.rs"),
        "use agy_intel_ra_fixture::add_pair;\n\nfn main() {\n    let total = add_pair(7, 11);\n    println!(\"{total}\");\n}\n",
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
                    file: Some("src/main.rs".to_string()),
                    line: Some(4),
                    column: None,
                    symbol: Some("add_pair".to_string()),
                    language: None,
                },
                LspQueryItem {
                    op: "definition".to_string(),
                    file: Some("src/main.rs".to_string()),
                    line: Some(4),
                    column: None,
                    symbol: Some("add_pair".to_string()),
                    language: None,
                },
                LspQueryItem {
                    op: "references".to_string(),
                    file: Some("src/lib.rs".to_string()),
                    line: Some(1),
                    column: None,
                    symbol: Some("add_pair".to_string()),
                    language: None,
                },
                LspQueryItem {
                    op: "diagnostics".to_string(),
                    file: Some("src/main.rs".to_string()),
                    line: None,
                    column: None,
                    symbol: None,
                    language: None,
                },
            ],
            Some(35),
        )
        .await
        .expect("live rust-analyzer batch should succeed");

    assert!(
        batch_out.contains("add_pair") && batch_out.contains("i64"),
        "expected Rust hover type signature in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("src/lib.rs:L1"),
        "expected definition jump to src/lib.rs:L1 in:\n{batch_out}"
    );
    assert!(
        batch_out.contains("src/main.rs:L4"),
        "expected reference in src/main.rs:L4 in:\n{batch_out}"
    );

    let closed = pool.shutdown_all().await;
    assert_eq!(closed, 1);
    assert!(pool.active_sessions_info().await.is_empty());
}
