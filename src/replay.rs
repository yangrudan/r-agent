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
    println!("{}",serde_json::to_string_pretty(&inspect(config).await?)?);Ok(())
}
pub async fn inspect(config: &Config) -> Result<Value> {
    let file = std::fs::File::open(config.replay.as_ref().unwrap()).context("无法打开回放文件")?;
    let mut reader = BufReader::new(file);
    let mut selected: Option<String> = None;
    let mut model = String::new();
    let mut capture: Option<Value> = None;
    let mut recorded_error = Value::Null;
    let mut total = 0usize;
    let mut events=Vec::new();
    let mut execution_context=Value::Null;
    let mut execution_contract=Value::Null;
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
            events.clear();
            execution_context=row["data"]["execution_context"].clone();
            execution_contract=row["data"]["execution_contract"].clone();
        }
        if selected.as_deref() != Some(id) {
            continue;
        }
        let event=row["event"].as_str().unwrap_or("");
        if event.starts_with("verification_") || event.starts_with("outputs_verification_") || matches!(event,"parser_decision"|"parser_error"|"generation_recovery"|"tool_result"|"approval_decision") {
            let mut data=row["data"].clone();
            if let Some(object)=data.as_object_mut(){object.retain(|key,_|matches!(key.as_str(),"kind"|"name"|"ok"|"error"|"gate"|"check_index"|"verification_id"|"failure"|"action"|"duration_ms"));}
            if events.len()<512 {events.push(json!({"event":event,"data":data}));}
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
        "recorded_error":recorded_error,"tools_executed":false,"checks_executed":false,"execution_allowed":false,"candidate_only":true,"redacted":true,
        "execution_context":execution_context,"execution_contract":execution_contract,"recorded_events":events});
    match result {
        Err(error) => {
            if error.downcast_ref::<crate::recovery::OutputFault>().is_some() {
                output["generation_failure"] = json!("anomalous");
            }
            output["stream_error"] = json!(format!("{error:#}"));
        },
        Ok(report) => {
            output["finish_reason"] = json!(report.finish_reason);
            output["usage"] = json!(report.usage);
            let failure=crate::recovery::classify(&content,&report);
            output["generation_failure"]=json!(failure.map(|f|f.code()));
            let action = if capture["complete"] != true {
                Err(anyhow::anyhow!("原始流记录不完整，不能判定完整响应"))
            } else if capture["truncated"] == true {
                Err(anyhow::anyhow!("原始流记录已截断，不能判定完整响应"))
            } else if let Some(failure)=failure {
                Err(anyhow::anyhow!("生成阶段不可用：{}",failure.label()))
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
                Ok(parser::Action::Stop(status, detail)) => {
                    output["action"] = json!({"kind":"stop","status":status,"content":detail})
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
    output["recorded_online_decision"]=output["recorded_events"].as_array().and_then(|a|a.iter().rev().find(|e|e["event"]=="parser_decision" || e["event"]=="parser_error")).cloned().unwrap_or(Value::Null);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn replay_enforces_generation_integrity_and_keeps_recorded_gates() {
        use clap::Parser;
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("trace.jsonl");
        for (body,complete,failure) in [("okay",false,None),("<｜end▁of▁repo▁name｜>bad",true,Some("anomalous")),("",true,Some("empty")),("okay",true,None)] {
            let wire=format!("data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",json!({"choices":[{"delta":{"content":body}}]}),json!({"choices":[{"delta":{},"finish_reason":"stop"}]}));
            let rows=[json!({"event":"model_request","request_id":"r","data":{"model":"test","execution_context":{"source_required":true}}}),
                json!({"event":"sse_capture","request_id":"r","data":{"hex":encode(wire.as_bytes()),"complete":complete,"truncated":false}}),
                json!({"event":"verification_failed","request_id":"r","data":{"gate":"agent","error":"missing source"}}),
                json!({"event":"parser_error","request_id":"r","data":{"error":"missing source"}})];
            std::fs::write(&path,rows.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
            let config=Config::parse_from(["R","--replay",path.to_str().unwrap()]);let output=inspect(&config).await.unwrap();
            assert_eq!(output["execution_allowed"],false);assert_eq!(output["tools_executed"],false);
            assert_eq!(output["generation_failure"],json!(failure));
            assert_eq!(output["recorded_online_decision"]["event"],"parser_error");
            if !complete || failure.is_some(){assert!(output.get("action").is_none());}
            else {assert_eq!(output["action"]["kind"],"final");assert_eq!(output["candidate_only"],true);}
        }
        println!("TRACE_REPLAY: incomplete/empty/anomalous rejected; online gate retained; no tools executed");
    }
    #[test]
    fn wire_encoding_preserves_invalid_utf8_and_rejects_invalid_hex() {
        let bytes = b"data: \xff\xe4\n\n";
        assert_eq!(decode(&encode(bytes)).unwrap(), bytes);
        assert!(decode("abc").is_err());
        assert!(decode("zz").is_err());
    }
}
