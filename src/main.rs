mod agent;
mod document;
mod budget;
mod engine;
mod api;
mod cli;
mod diagnose;
mod config;
mod files;
mod message;
mod model;
mod operation;
mod parser;
mod pool;
mod replay;
mod session;
mod skills;
mod sse;
mod task;
mod tools;
mod mcp;
mod trace;
mod trace_summary;
mod tui;
mod usage;
mod workflow;
mod node_state;
mod verification;
mod recovery;
mod review;
mod source_evidence;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cli::run().await
}
