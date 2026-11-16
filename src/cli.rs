use crate::{config::Config, sse::SseParser};
use anyhow::{bail, Context, Result};
use clap::Parser;
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{
    io::{self, Write},
    time::Duration,
};
use tokio::time::timeout;

pub async fn run() -> Result<()> {
    let config = Config::parse();
    let endpoint = config.endpoint()?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(config.connect_timeout))
        .build()?;
    let mut request = client.post(endpoint)
        .header("Accept", "text/event-stream")
        .json(&json!({"model": config.model, "messages": [{"role": "user", "content": config.prompt}], "stream": true}));
    if let Some(key) = &config.api_key {
        request = request.bearer_auth(key);
    }
    let response = timeout(config.idle_duration(), request.send())
        .await
        .context("等待模型响应头超时")?
        .context("连接模型服务失败")?;
    if !response.status().is_success() {
        bail!(
            "模型服务返回 HTTP {}，请检查 API 地址、模型名及密钥",
            response.status()
        );
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("text/event-stream")
    {
        bail!("模型未返回 text/event-stream（收到 {content_type:?}），请确认使用推理 API 且支持 stream=true");
    }
    let mut stream = response.bytes_stream();
    let mut parser = SseParser::default();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    loop {
        let chunk = timeout(config.idle_duration(), stream.next())
            .await
            .context("等待模型后续数据超时")?;
        let Some(chunk) = chunk else {
            bail!("模型连接提前关闭，未收到 [DONE]；已输出内容可能不完整");
        };
        for event in parser.push(&chunk.context("读取模型流失败")?)? {
            if event.trim() == "[DONE]" {
                writeln!(stdout)?;
                stdout.flush()?;
                return Ok(());
            }
            let value: Value = serde_json::from_str(&event).context("模型返回了无效的 SSE JSON")?;
            if let Some(error) = value.get("error") {
                bail!("模型返回错误：{error}");
            }
            if config.show_reasoning {
                if let Some(reasoning) = value
                    .pointer("/choices/0/delta/reasoning_content")
                    .and_then(Value::as_str)
                {
                    stderr.write_all(reasoning.as_bytes())?;
                    stderr.flush()?;
                }
            }
            if let Some(content) = value
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
            {
                stdout.write_all(content.as_bytes())?;
                stdout.flush()?;
            }
        }
    }
}
