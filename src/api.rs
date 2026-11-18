use crate::{config::Config, sse::SseParser};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::timeout;

#[derive(Debug)]
pub enum Delta {
    Content(String),
    Reasoning(String),
}

#[derive(Debug, Default)]
pub struct StreamReport {
    pub finish_reason: Option<String>,
    pub content_bytes: usize,
    pub reasoning_bytes: usize,
    pub completion_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}
impl StreamReport {
    pub fn truncated(&self) -> bool {
        self.finish_reason.as_deref() == Some("length")
    }
    pub fn diagnostic(&self) -> String {
        format!(
            "正文 {} B，思考 {} B，finish_reason={}，completion_tokens={}，reasoning_tokens={}",
            self.content_bytes,
            self.reasoning_bytes,
            self.finish_reason.as_deref().unwrap_or("未提供"),
            self.completion_tokens
                .map_or("未提供".into(), |n| n.to_string()),
            self.reasoning_tokens
                .map_or("未提供".into(), |n| n.to_string())
        )
    }
}

pub fn client(config: &Config) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(config.connect_timeout))
        .build()?)
}

pub async fn models(config: &Config) -> Result<Vec<String>> {
    let client = client(config)?;
    let mut request = client.get(config.models_endpoint()?);
    if let Some(key) = &config.api_key {
        request = request.bearer_auth(key);
    }
    let value: Value = timeout(config.idle_duration(), async {
        request.send().await?.error_for_status()?.json().await
    })
    .await
    .context("读取模型列表超时")??;
    let data = value
        .get("data")
        .and_then(Value::as_array)
        .context("模型列表缺少 data 数组")?;
    let mut ids = Vec::new();
    for item in data {
        if let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        {
            if !ids.iter().any(|existing| existing == id) {
                ids.push(id.to_owned());
            }
        }
    }
    if ids.is_empty() {
        bail!("服务返回空模型列表");
    }
    Ok(ids)
}

pub async fn stream(
    config: &Config,
    messages: &[Value],
    mut emit: impl FnMut(Delta) -> Result<()>,
) -> Result<StreamReport> {
    let started = std::time::Instant::now();
    if let Some(trace) = &config.trace {
        let mut data = json!({"model":config.model,"endpoint":config.endpoint()?.to_string(),"messages":messages.len(),"request_bytes":serde_json::to_vec(messages)?.len(),"max_tokens":config.max_tokens});
        if trace.content_enabled() {
            data["conversation"] = json!(messages);
        }
        trace.log("model_request", data);
        trace.check()?;
    }
    let client = client(config)?;
    let mut request = client
        .post(config.endpoint()?)
        .header("Accept", "text/event-stream")
        .json(&json!({"model": config.model, "messages": messages, "stream": true, "max_tokens": config.max_tokens}));
    if let Some(key) = &config.api_key {
        request = request.bearer_auth(key);
    }
    let response = timeout(config.idle_duration(), request.send())
        .await
        .context("等待模型响应头超时")?
        .context("连接模型服务失败")?;
    if !response.status().is_success() {
        if let Some(trace) = &config.trace {
            trace.log("http_error",json!({"status":response.status().as_u16(),"elapsed_ms":started.elapsed().as_millis()}));
        }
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
    let mut report = StreamReport::default();
    let detailed = config.trace.as_ref().is_some_and(|t| t.content_enabled());
    let mut body = String::new();
    let mut reasoning_body = String::new();
    let mut prefix = String::new();
    loop {
        let chunk = timeout(config.idle_duration(), stream.next())
            .await
            .context("等待模型后续数据超时")?;
        let Some(chunk) = chunk else {
            bail!("模型连接提前关闭，未收到 [DONE]；已输出内容可能不完整");
        };
        for event in parser.push(&chunk.context("读取模型流失败")?)? {
            if event.trim() == "[DONE]" {
                if let Some(trace) = &config.trace {
                    let hint = if prefix.contains("<｜DSML｜") {
                        "dsml"
                    } else if prefix.trim_start().starts_with(['{', '[']) {
                        "json"
                    } else {
                        "text"
                    };
                    let mut data = json!({"finish_reason":report.finish_reason,"content_bytes":report.content_bytes,"reasoning_bytes":report.reasoning_bytes,"completion_tokens":report.completion_tokens,"reasoning_tokens":report.reasoning_tokens,"elapsed_ms":started.elapsed().as_millis(),"protocol_hint":hint});
                    if detailed {
                        data["content"] = json!(body);
                        data["reasoning"] = json!(reasoning_body);
                    }
                    trace.log("model_response", data);
                    trace.check()?;
                }
                return Ok(report);
            }
            let value: Value = serde_json::from_str(&event).context("模型返回了无效的 SSE JSON")?;
            if let Some(error) = value.get("error") {
                bail!("模型返回错误：{error}");
            }
            if value.pointer("/choices/0/delta/tool_calls").is_some() {
                bail!("当前使用文本工具协议，模型意外返回原生 tool_calls");
            }
            if let Some(reason) = value
                .pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
            {
                report.finish_reason = Some(reason.to_owned());
                if reason == "content_filter" {
                    bail!("模型输出被过滤，不能执行工具调用");
                }
            }
            if let Some(tokens) = value
                .pointer("/usage/completion_tokens")
                .and_then(Value::as_u64)
            {
                report.completion_tokens = Some(tokens);
            }
            if let Some(tokens) = value
                .pointer("/usage/completion_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64)
            {
                report.reasoning_tokens = Some(tokens);
            }
            for (field, reasoning) in [("reasoning_content", true), ("content", false)] {
                if let Some(text) = value
                    .pointer(&format!("/choices/0/delta/{field}"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if reasoning {
                        report.reasoning_bytes += text.len();
                        if detailed {
                            reasoning_body.push_str(text);
                        }
                    } else {
                        report.content_bytes += text.len();
                        if detailed {
                            body.push_str(text);
                        }
                        if prefix.len() < 512 {
                            prefix.extend(text.chars().take(128));
                        }
                    }
                    emit(if reasoning {
                        Delta::Reasoning(text.to_owned())
                    } else {
                        Delta::Content(text.to_owned())
                    })?;
                }
            }
        }
    }
}
