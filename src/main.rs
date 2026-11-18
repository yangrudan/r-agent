mod agent;
mod api;
mod cli;
mod config;
mod files;
mod parser;
mod sse;
mod tools;
mod trace;
mod tui;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cli::run().await
}
