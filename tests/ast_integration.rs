use agy_intel::ast::languages::LangId;
use agy_intel::ast::query::{run_ast_query, AstQueryMode, AstQueryParams};
use agy_intel::ast::symbols::{extract_file_symbols, extract_source_symbols, SymbolOptions};
use agy_intel::util::paths::collect_source_files;

#[test]
fn parses_all_ten_dialects_cleanly() {
    let opts = SymbolOptions {
        kinds: Vec::new(),
        include_signatures: true,
        include_imports: true,
        include_errors: true,
    };

    let cases: &[(LangId, &str, &[&str])] = &[
        (
            LangId::Rust,
            "use std::sync::Arc;\npub trait Runner { fn run(&self); }\npub struct Engine;\nimpl Runner for Engine { fn run(&self) {} }\npub fn boot() {}\n",
            &["Runner", "Engine", "Runner for Engine", "boot"],
        ),
        (
            LangId::TypeScript,
            "import { readFile } from 'node:fs';\nexport interface Config { port: number; }\nexport class Service { start(): void {} }\nexport const launch = async (): Promise<void> => {};\n",
            &["Config", "Service", "launch"],
        ),
        (
            LangId::Tsx,
            "import React from 'react';\nexport function Badge(props: { label: string }) { return <span>{props.label}</span>; }\n",
            &["Badge"],
        ),
        (
            LangId::JavaScript,
            "import path from 'node:path';\nexport class Worker { execute() { return 42; } }\nfunction helper() {}\n",
            &["Worker", "helper"],
        ),
        (
            LangId::Python,
            "import os\nclass Pipeline:\n    def process(self, item: str) -> int:\n        return len(item)\ndef run_all():\n    pass\n",
            &["Pipeline", "run_all"],
        ),
        (
            LangId::Java,
            "import java.util.List;\npublic class Registry {\n    public Registry() {}\n    public int countItems(List<String> items) { return items.size(); }\n}\n",
            &["Registry"],
        ),
        (
            LangId::C,
            "#include <stdint.h>\ntypedef struct Packet { uint32_t id; } Packet;\nint decode_packet(const Packet* pkt) { return (int)pkt->id; }\n",
            &["Packet", "decode_packet"],
        ),
        (
            LangId::Cpp,
            "#include <vector>\nnamespace core {\nclass Dispatcher {\npublic:\n    void dispatch(int code) {}\n};\n}\n",
            &["core"],
        ),
        (
            LangId::Go,
            "package main\nimport \"fmt\"\ntype Broker struct { Port int }\nfunc (b *Broker) Serve() { fmt.Println(b.Port) }\nfunc NewBroker() *Broker { return &Broker{} }\n",
            &["Broker", "Serve", "NewBroker"],
        ),
        (
            LangId::Dart,
            "import 'dart:async';\nclass CounterStore {\n  int value = 0;\n  void increment() { value += 1; }\n}\nint computeDouble(int x) => x * 2;\n",
            &["CounterStore", "computeDouble"],
        ),
    ];

    for (lang, src, expected_top_names) in cases {
        let outline = extract_source_symbols(*lang, src, &opts)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", lang.as_str()));
        assert!(
            outline.errors.is_empty(),
            "unexpected syntax errors in {}: {:?}",
            lang.as_str(),
            outline.errors
        );
        assert!(
            !outline.imports.is_empty(),
            "expected imports extracted for {}",
            lang.as_str()
        );
        let top_names: Vec<&str> = outline.symbols.iter().map(|s| s.name.as_str()).collect();
        for exp in *expected_top_names {
            assert!(
                top_names.contains(exp),
                "lang {}: expected symbol '{}' in {:?}",
                lang.as_str(),
                exp,
                top_names
            );
        }
    }
}

#[test]
fn detects_syntax_errors_accurately() {
    let broken_rust = "pub fn broken(a: i32 -> i32 {\n    let x = ;\n}\n";
    let outline =
        extract_source_symbols(LangId::Rust, broken_rust, &SymbolOptions::default()).unwrap();
    assert!(
        !outline.errors.is_empty(),
        "expected syntax errors on malformed Rust code"
    );
}

#[test]
fn rust_mod_functions_are_fn_while_impl_and_trait_are_method() {
    let src = r#"
pub trait Handler {
    fn on_event(&self);
}
pub struct Worker;
impl Handler for Worker {
    fn on_event(&self) {}
}
mod tests {
    fn test_helper() {}
}
"#;
    let outline = extract_source_symbols(LangId::Rust, src, &SymbolOptions::default()).unwrap();
    let trait_node = outline.symbols.iter().find(|s| s.name == "Handler").unwrap();
    assert_eq!(trait_node.children[0].kind, "method");
    assert_eq!(trait_node.children[0].name, "on_event");

    let impl_node = outline
        .symbols
        .iter()
        .find(|s| s.name == "Handler for Worker")
        .unwrap();
    assert_eq!(impl_node.children[0].kind, "method");

    let mod_node = outline.symbols.iter().find(|s| s.name == "tests").unwrap();
    assert_eq!(mod_node.kind, "mod");
    assert_eq!(mod_node.children[0].kind, "fn");
    assert_eq!(mod_node.children[0].name, "test_helper");
}

#[test]
fn ast_queries_exclude_comments_and_strings_and_capture_calls() {
    let dir = tempfile::tempdir().unwrap();
    let rs_file = dir.path().join("engine.rs");
    std::fs::write(
        &rs_file,
        r#"use std::collections::HashMap;

// compute_checksum mentioned in line comment should be ignored
pub fn compute_checksum(data: &[u8]) -> u32 {
    let note = "compute_checksum inside string literal must be ignored";
    let _ = note.len();
    data.len() as u32
}

pub fn verify_payload(buf: &[u8]) -> bool {
    let sum = compute_checksum(buf);
    sum > 0
}
"#,
    )
    .unwrap();

    // 1. References: should find declaration + real call in verify_payload, NOT comment or string
    let refs_out = run_ast_query(&AstQueryParams {
        base_cwd: dir.path().to_path_buf(),
        mode: AstQueryMode::References,
        symbols: vec!["compute_checksum".to_string()],
        paths: None,
        language: Some(LangId::Rust),
        query: None,
        max_results: Some(50),
    })
    .unwrap();
    assert!(
        refs_out.contains("2 match(es)"),
        "expected exactly 2 real code references, got:\n{refs_out}"
    );
    assert!(refs_out.contains("[in fn verify_payload]"));
    assert!(!refs_out.contains("must be ignored"));
    assert!(!refs_out.contains("should be ignored"));

    // 2. Calls: verify_payload -> compute_checksum
    let calls_out = run_ast_query(&AstQueryParams {
        base_cwd: dir.path().to_path_buf(),
        mode: AstQueryMode::Calls,
        symbols: vec!["compute_checksum".to_string()],
        paths: None,
        language: Some(LangId::Rust),
        query: None,
        max_results: Some(50),
    })
    .unwrap();
    assert!(
        calls_out.contains("[verify_payload -> compute_checksum]"),
        "expected caller->callee annotation, got:\n{calls_out}"
    );

    // 3. Definitions with wildcard
    let defs_out = run_ast_query(&AstQueryParams {
        base_cwd: dir.path().to_path_buf(),
        mode: AstQueryMode::Definitions,
        symbols: vec!["verify_*".to_string()],
        paths: None,
        language: None,
        query: None,
        max_results: Some(50),
    })
    .unwrap();
    assert!(defs_out.contains("verify_payload"));

    // 4. S-expression tree_sitter_query
    let sexpr_out = run_ast_query(&AstQueryParams {
        base_cwd: dir.path().to_path_buf(),
        mode: AstQueryMode::TreeSitterQuery,
        symbols: Vec::new(),
        paths: None,
        language: Some(LangId::Rust),
        query: Some("(function_item name: (identifier) @fn_name)".to_string()),
        max_results: Some(50),
    })
    .unwrap();
    assert!(sexpr_out.contains("@fn_name") && sexpr_out.contains("compute_checksum"));
    assert!(sexpr_out.contains("verify_payload"));
}

#[test]
fn cpp_header_auto_detected_while_plain_c_header_stays_c() {
    let dir = tempfile::tempdir().unwrap();
    let cpp_h = dir.path().join("widget.h");
    std::fs::write(
        &cpp_h,
        "#pragma once\nnamespace ui {\ntemplate <typename T>\nclass Button {\npublic:\n    void click(T payload) {}\n};\n}\n",
    )
    .unwrap();

    let c_h = dir.path().join("legacy.h");
    std::fs::write(
        &c_h,
        "#ifndef LEGACY_H\n#define LEGACY_H\ntypedef struct Packet { int id; } Packet;\nint parse_packet(const Packet* p);\n#endif\n",
    )
    .unwrap();

    let cpp_outline = extract_file_symbols(&cpp_h, &SymbolOptions::default()).unwrap();
    assert_eq!(cpp_outline.lang, LangId::Cpp);
    assert!(
        cpp_outline.errors.is_empty(),
        "unexpected C++ header syntax errors: {:?}",
        cpp_outline.errors
    );
    assert_eq!(cpp_outline.symbols[0].name, "ui");

    let c_outline = extract_file_symbols(&c_h, &SymbolOptions::default()).unwrap();
    assert_eq!(c_outline.lang, LangId::C);
    assert!(
        c_outline.errors.is_empty(),
        "unexpected plain C header syntax errors: {:?}",
        c_outline.errors
    );
}

#[test]
fn ast_query_parallel_multifile_and_truncation_reporting() {
    let dir = tempfile::tempdir().unwrap();
    for idx in 0..12 {
        let fname = format!("m{idx:02}.rs");
        std::fs::write(
            dir.path().join(fname),
            format!("pub fn worker_{idx:02}() -> usize {{ {idx} }}\n"),
        )
        .unwrap();
    }

    let out = run_ast_query(&AstQueryParams {
        base_cwd: dir.path().to_path_buf(),
        mode: AstQueryMode::Definitions,
        symbols: vec!["worker_*".to_string()],
        paths: None,
        language: Some(LangId::Rust),
        query: None,
        max_results: Some(50),
    })
    .unwrap();

    assert!(
        out.contains("12 match(es) (12 file(s) scanned)"),
        "expected parallel scan of all 12 files, got:\n{out}"
    );
    let pos_00 = out.find("m00.rs").expect("m00.rs present");
    let pos_11 = out.find("m11.rs").expect("m11.rs present");
    assert!(pos_00 < pos_11, "parallel AST results must stay in sorted file order");

    let capped = collect_source_files(dir.path(), None, Some(LangId::Rust), 5).unwrap();
    assert_eq!(capped.files.len(), 5);
    assert_eq!(capped.total_matched, 12);
    assert!(capped.truncated);
}
