//! Offline diagnostics only: reuse the live decoder, never create a client or run tools.
use crate::{api, config::Config, parser};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read};

pub fn encode(bytes: &[u8]) -> String {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}

fn decode(hex: &str) -> Result<Vec<u8>> {
    if hex.len() > 16 * 1024 * 1024 || !hex.len().is_multiple_of(2) {
        bail!("回放原始流长度无效或超过 8 MiB");
    }
    hex.as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16).context("非法 hex")?;
            let low = (pair[1] as char).to_digit(16).context("非法 hex")?;
            Ok(((high << 4) | low) as u8)
        })
        .collect()
}

pub async fn run(config: &Config) -> Result<()> {
    let file = std::fs::File::open(config.replay.as_ref().unwrap()).context("无法打开回放文件")?;
    let mut reader = BufReader::new(file);
    let mut selected: Option<String> = None;
    let mut model = String::new();
    let mut capture: Option<Value> = None;
    let mut recorded_error = Value::Null;
    let mut total = 0usize;
    loop {
        let mut line = String::new();
        let n = reader
            .by_ref()
            .take(20 * 1024 * 1024 + 1)
            .read_line(&mut line)?;
        if n == 0 {
            break;
        }
        total += n;
        if n > 20 * 1024 * 1024 || total > 256 * 1024 * 1024 {
            bail!(
                "trace 超过回放读取上限（单行20 MiB、文件256 MiB），请先按 run_id/request_id 筛选"
            );
        }
        let row: Value =
            serde_json::from_str(&line).context("trace 不是完整 JSONL；请停止写入后重试")?;
        let Some(id) = row["request_id"].as_str() else {
            continue;
        };
        if row["event"] == "model_request"
            && config
                .replay_request
                .as_ref()
                .is_none_or(|wanted| wanted == id)
        {
            selected = Some(id.to_owned());
            model = row["data"]["model"].as_str().unwrap_or("").to_owned();
            capture = None;
            recorded_error = Value::Null;
        }
        if selected.as_deref() != Some(id) {
            continue;
        }
        if row["event"] == "model_selected" {
            if let Some(actual) = row["data"]["model"].as_str() {
                model = actual.to_owned();
            }
        }
        if row["event"] == "sse_capture" {
            capture = Some(row["data"].clone());
        }
        if matches!(
            row["event"].as_str(),
            Some("parser_error" | "model_interrupted")
        ) {
            recorded_error = row["data"].clone();
        }
    }
    let id =
        selected.context("未找到模型请求；指定的 request_id 不存在，或 trace 版本不支持回放")?;
    let capture = capture.context("该请求没有原始 SSE；需以 --trace-file 路径 --trace-content 记录并正常退出。响应头前失败或进程被强杀可能没有流记录")?;
    let wire = decode(capture["hex"].as_str().context("SSE 记录缺少 hex")?)?;
    let mut offline = config.clone();
    offline.model = model.clone();
    offline.trace = None;
    let mut content = String::new();
    let mut reasoning_bytes = 0usize;
    // Use fresh chunk boundaries to exercise UTF-8 and protocol markers across boundaries.
    let chunks = wire.chunks(97).map(|c| c.to_vec()).collect();
    let result = api::replay_stream(&offline, chunks, |delta| {
        match delta {
            api::Delta::Content(text) => content.push_str(&text),
            api::Delta::Reasoning(text) => reasoning_bytes += text.len(),
            _ => {}
        }
        Ok(())
    })
    .await;
    let mut output = json!({"mode":"offline_replay","request_id":id,"model":model,
        "recorded_complete":capture["complete"],"capture_truncated":capture["truncated"],
        "recorded_error":recorded_error,"tools_executed":false,"redacted":true});
    match result {
        Err(error) => output["stream_error"] = json!(format!("{error:#}")),
        Ok(report) => {
            output["finish_reason"] = json!(report.finish_reason);
            output["usage"] = json!(report.usage);
            let action = if capture["truncated"] == true {
                Err(anyhow::anyhow!("原始流记录已截断，不能判定完整响应"))
            } else if let Some(error) = report.protocol_error {
                Err(anyhow::anyhow!(error))
            } else if report.finish_reason.as_deref() == Some("length") {
                Err(anyhow::anyhow!(
                    "生成预算截断，线上会进入生成恢复而不执行工具"
                ))
            } else {
                let candidate = report
                    .tool_call
                    .map(|call| serde_json::to_string(&call))
                    .transpose()?;
                parser::parse(candidate.as_deref().unwrap_or(&content)).and_then(|action| {
                    if let parser::Action::Tool(call) = &action {
                        crate::tools::validate(call)?;
                    }
                    Ok(action)
                })
            };
            match action {
                Ok(parser::Action::Tool(call)) => {
                    output["action"] = json!({"kind":"tool_preview_only","call":call})
                }
                Ok(parser::Action::Final(answer)) => {
                    output["action"] = json!({"kind":"final","content":answer})
                }
                Err(error) => output["parser_error"] = json!(format!("{error:#}")),
            }
        }
    }
    output["normalized_content"] = json!(content);
    output["reasoning_bytes"] = json!(reasoning_bytes);
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wire_encoding_preserves_invalid_utf8_and_rejects_invalid_hex() {
        let bytes = b"data: \xff\xe4\n\n";
        assert_eq!(decode(&encode(bytes)).unwrap(), bytes);
        assert!(decode("abc").is_err());
        assert!(decode("zz").is_err());
    }
}
