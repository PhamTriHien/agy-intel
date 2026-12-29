use agy_intel::lsp::pool::LspPool;
use agy_intel::mcp::server::{render_intel_status, McpServer};
use tokio::io::BufReader;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("agy-intel {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "agy-intel {} — Native Rust Tree-sitter AST & Live LSP MCP Server\n\nUsage:\n  agy-intel            Run MCP stdio server (default)\n  agy-intel --mcp      Run MCP stdio server\n  agy-intel --status   Print Tree-sitter & local LSP status and exit\n  agy-intel --version  Print version",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }

    if args.iter().any(|a| a == "--status") {
        let pool = LspPool::new();
        let report = render_intel_status(&pool, false, true).await;
        print!("{report}");
        return;
    }

    let server = McpServer::new();
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    if let Err(err) = server.serve_stdio(stdin, stdout).await {
        eprintln!("agy-intel fatal error: {err}");
        std::process::exit(1);
    }
}
