use crate::{
    api::{self, Delta},
    config::Config,
};
use anyhow::Result;
use clap::Parser;
use serde_json::json;
use std::io::{self, Write};

pub async fn run() -> Result<()> {
    let config = Config::parse();
    config.endpoint()?;
    let Some(prompt) = &config.prompt else {
        return crate::tui::run(config).await;
    };
    let (prompt, _) = crate::files::prepare(prompt.clone()).await?;
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    api::stream(
        &config,
        &[json!({"role": "user", "content": prompt})],
        |delta| {
            match delta {
                Delta::Content(content) => {
                    stdout.write_all(content.as_bytes())?;
                    stdout.flush()?;
                }
                Delta::Reasoning(text) if config.show_reasoning => {
                    stderr.write_all(text.as_bytes())?;
                    stderr.flush()?;
                }
                _ => {}
            }
            Ok(())
        },
    )
    .await?;
    writeln!(stdout)?;
    stdout.flush()?;
    Ok(())
}
