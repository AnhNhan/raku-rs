//! `rakuten-mcp` — an MCP server (stdio) over the `rakuten-drive` core.
//!
//! Speaks JSON-RPC on stdin/stdout; all diagnostics go to stderr so the
//! protocol channel stays clean. Tools: `resolve_link`, `list_files`,
//! `download` (background job), `job_status`.

mod jobs;
mod tools;

use rmcp::{transport::stdio, ServiceExt};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // stderr only — stdout is the MCP wire.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing_subscriber::filter::LevelFilter::WARN.into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    let service = tools::RakutenMcp::new().serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}
