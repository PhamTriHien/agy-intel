use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

#[test]
fn mcp_newline_framing_end_to_end() {
    let bin = env!("CARGO_BIN_EXE_agy-intel");
    let repo_root = env!("CARGO_MANIFEST_DIR");

    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn agy-intel");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    fn send_recv(
        stdin: &mut std::process::ChildStdin,
        reader: &mut BufReader<std::process::ChildStdout>,
        req: Value,
    ) -> Value {
        let line = serde_json::to_string(&req).unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).unwrap();
        serde_json::from_str(&resp_line).expect("valid JSON-RPC response")
    }

    // 1. initialize
    let init_resp = send_recv(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" }
            }
        }),
    );
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "agy-intel");

    // 2. notification (no response expected)
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }))
        .unwrap()
    )
    .unwrap();
    stdin.flush().unwrap();

    // 3. tools/list
    let list_resp = send_recv(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }),
    );
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
    assert_eq!(
        names,
        vec![
            "batch_search",
            "read_slices",
            "apply_edits",
            "run_checks",
            "ast_symbols",
            "ast_query",
            "lsp_query",
            "intel_status",
        ]
    );

    // 3b. tools/call -> batch_search + read_slices + apply_edits(dryRun)
    let search_resp = send_recv(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": repo_root,
                    "queries": [
                        { "type": "text", "pattern": "McpServer", "path": "src/main.rs" },
                        { "type": "glob", "pattern": "*.toml" }
                    ]
                }
            }
        }),
    );
    assert_eq!(search_resp["result"]["isError"], false);
    let search_txt = search_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(search_txt.contains("Cargo.toml") && search_txt.contains("src/main.rs"));

    let dry_edit_resp = send_recv(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {
                "name": "apply_edits",
                "arguments": {
                    "cwd": repo_root,
                    "dryRun": true,
                    "edits": "[{\"path\":\"src/lib.rs\",\"hunks\":[{\"target\":\"pub mod ast;\",\"replacement\":\"pub mod ast;\"}]}]"
                }
            }
        }),
    );
    assert_eq!(dry_edit_resp["result"]["isError"], false);
    assert!(dry_edit_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("[DRY-RUN] 1 file(s) succeeded"));

    // 4. tools/call -> ast_symbols on src/main.rs
    let sym_resp = send_recv(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "ast_symbols",
                "arguments": {
                    "cwd": repo_root,
                    "paths": ["src/main.rs"]
                }
            }
        }),
    );
    assert_eq!(sym_resp["result"]["isError"], false);
    let text = sym_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("fn main"), "expected fn main in:\n{text}");

    // 5. tools/call -> ast_symbols with tight maxChars=1000 on multiple files to verify spill file
    let spill_resp = send_recv(
        &mut stdin,
        &mut reader,
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "ast_symbols",
                "arguments": {
                    "cwd": repo_root,
                    "paths": ["src/ast/symbols.rs", "src/ast/query.rs", "src/lsp/client.rs", "src/lsp/pool.rs"],
                    "maxChars": 1000
                }
            }
        }),
    );
    let truncated_text = spill_resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        truncated_text.len() <= 1000,
        "output exceeded 1000 bytes: {}",
        truncated_text.len()
    );
    assert!(
        truncated_text.contains("Full output saved:"),
        "expected spill path notice in:\n{truncated_text}"
    );

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "expected exit 0 on EOF");
}

#[test]
fn mcp_content_length_framing_works() {
    let bin = env!("CARGO_BIN_EXE_agy-intel");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    let payload = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "ping"
    }))
    .unwrap();
    write!(
        stdin,
        "Content-Length: {}\r\n\r\n{}",
        payload.len(),
        payload
    )
    .unwrap();
    stdin.flush().unwrap();

    let mut header = String::new();
    reader.read_line(&mut header).unwrap();
    assert!(
        header.to_ascii_lowercase().starts_with("content-length:"),
        "expected Content-Length response header, got: {header}"
    );
    let len: usize = header
        .split(':')
        .nth(1)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let mut blank = String::new();
    reader.read_line(&mut blank).unwrap();
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).unwrap();
    let resp: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(resp["id"], 10);

    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn mcp_concurrent_requests_do_not_block_fast_calls() {
    let bin = env!("CARGO_BIN_EXE_agy-intel");
    let repo_root = env!("CARGO_MANIFEST_DIR");

    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn agy-intel");

    let mut stdin = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());

    // Handshake first
    writeln!(
        stdin,
        "{}",
        serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "concurrency-test", "version": "1.0" }
            }
        }))
        .unwrap()
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut init_line = String::new();
    reader.read_line(&mut init_line).unwrap();

    // Fire slow request #101 (3s sleep) and fast request #102 (ping) back-to-back without waiting
    let slow_req = json!({
        "jsonrpc": "2.0",
        "id": 101,
        "method": "tools/call",
        "params": {
            "name": "run_checks",
            "arguments": {
                "cwd": repo_root,
                "commands": [
                    { "name": "hold-3s", "command": "Start-Sleep -Seconds 3" }
                ]
            }
        }
    });
    let fast_req = json!({
        "jsonrpc": "2.0",
        "id": 102,
        "method": "ping"
    });

    writeln!(stdin, "{}", serde_json::to_string(&slow_req).unwrap()).unwrap();
    writeln!(stdin, "{}", serde_json::to_string(&fast_req).unwrap()).unwrap();
    stdin.flush().unwrap();

    let mut first_line = String::new();
    reader.read_line(&mut first_line).unwrap();
    let first_resp: Value = serde_json::from_str(&first_line).unwrap();

    let mut second_line = String::new();
    reader.read_line(&mut second_line).unwrap();
    let second_resp: Value = serde_json::from_str(&second_line).unwrap();

    assert_eq!(
        first_resp["id"], 102,
        "fast concurrent request #102 must finish before slow #101; got first={first_resp}, second={second_resp}"
    );
    assert_eq!(second_resp["id"], 101);

    drop(stdin);
    assert!(child.wait().unwrap().success());
}
