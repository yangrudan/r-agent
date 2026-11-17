mod api;
mod cli;
mod config;
mod files;
mod sse;
mod tui;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cli::run().await
}
