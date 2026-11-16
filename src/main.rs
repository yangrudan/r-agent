mod cli;
mod config;
mod sse;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cli::run().await
}
