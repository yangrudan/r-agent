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
    Started,
    Phase(&'static str),
    Usage {
        usage: crate::usage::TokenUsage,
        finished: bool,
        complete: bool,
    },
}

#[derive(Debug, Default)]
pub struct StreamReport {
    pub finish_reason: Option<String>,
    pub content_bytes: usize,
    pub reasoning_bytes: usize,
    pub completion_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub tool_call: Option<crate::parser::ToolCall>,
    pub protocol_error: Option<String>,
    pub raw_content_bytes: usize,
    pub usage: crate::usage::TokenUsage,
    pub usage_complete: bool,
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

struct StreamTrace {
    trace: Option<crate::trace::Trace>,
    started: std::time::Instant,
    last: std::time::Instant,
    phase: &'static str,
    finished: bool,
    events: usize,
    raw_bytes: usize,
    reasoning_bytes: usize,
    sample: String,
    wire: Vec<u8>,
    capture_truncated: bool,
    first_event_ms: Option<u128>,
    first_content_ms: Option<u128>,
    first_reasoning_ms: Option<u128>,
}
impl StreamTrace {
    fn progress(&mut self, report: &StreamReport) {
        self.events += 1;
        if report.content_bytes > 0 {
            self.first_content_ms
                .get_or_insert(self.started.elapsed().as_millis());
        }
        if report.reasoning_bytes > 0 {
            self.first_reasoning_ms
                .get_or_insert(self.started.elapsed().as_millis());
        }
        self.raw_bytes = report.raw_content_bytes;
        self.reasoning_bytes = report.reasoning_bytes;
        if self.events == 1 || self.last.elapsed() >= Duration::from_secs(5) {
            if let Some(trace) = &self.trace {
                trace.log("model_progress",json!({"phase":self.phase,"elapsed_ms":self.started.elapsed().as_millis(),"events":self.events,"raw_content_bytes":self.raw_bytes,"reasoning_bytes":self.reasoning_bytes}));
            }
            self.last = std::time::Instant::now();
        }
    }
}
impl Drop for StreamTrace {
    fn drop(&mut self) {
        if let Some(trace) = self.trace.as_ref().filter(|t| t.content_enabled()) {
            trace.log("sse_capture", json!({"hex":trace.wire_hex(&self.wire),"complete":self.finished,"truncated":self.capture_truncated}));
        }
        if !self.finished {
            if let Some(trace) = &self.trace {
                let mut data = json!({"phase":self.phase,"elapsed_ms":self.started.elapsed().as_millis(),"events":self.events,"raw_content_bytes":self.raw_bytes,"reasoning_bytes":self.reasoning_bytes});
                if trace.content_enabled() {
                    data["partial_content_sample"] = json!(self.sample);
                }
                trace.log("model_interrupted", data);
            }
        }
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
    if let Some(trace) = &config.trace {
        trace.begin_request();
    }
    let started = std::time::Instant::now();
    let mut observation = StreamTrace {
        trace: config.trace.clone(),
        started,
        last: started,
        phase: "connecting",
        finished: false,
        events: 0,
        raw_bytes: 0,
        reasoning_bytes: 0,
        sample: String::new(),
        wire: Vec::new(),
        capture_truncated: false,
        first_event_ms: None,
        first_content_ms: None,
        first_reasoning_ms: None,
    };
    if let Some(trace) = &config.trace {
        let mut data = json!({"model":config.model,"endpoint":config.endpoint()?.to_string(),"messages":messages.len(),"request_bytes":serde_json::to_vec(messages)?.len(),"max_tokens":config.max_tokens});
        if trace.content_enabled() {
            data["conversation"] = json!(messages);
        }
        trace.log("model_request", data);
        trace.check()?;
    }
    let client = client(config)?;
    let mut payload = json!({"model":config.model,"messages":messages,"stream":true,"max_tokens":config.max_tokens});
    if !config.no_stream_usage {
        payload["stream_options"] = json!({"include_usage":true});
    }
    emit(Delta::Started)?;
    emit(Delta::Phase("等待模型响应头"))?;
    if let Some(trace) = &config.trace {
        trace.log("http_attempt", json!({"attempt":1}));
    }
    let mut response = send(config, &client, &payload).await?;
    if !config.no_stream_usage && matches!(response.status().as_u16(), 400 | 422) {
        let status = response.status();
        let mut error = Vec::new();
        while let Some(chunk) = timeout(config.idle_duration(), response.chunk())
            .await
            .context("读取模型错误响应超时")??
        {
            let remaining = 8192usize.saturating_sub(error.len());
            error.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            if error.len() >= 8192 {
                break;
            }
        }
        let message = String::from_utf8_lossy(&error).to_ascii_lowercase();
        let unsupported = (message.contains("stream_options") || message.contains("include_usage"))
            && [
                "unsupported",
                "unknown",
                "not permitted",
                "extra_forbidden",
                "extra inputs",
                "unrecognized",
            ]
            .iter()
            .any(|word| message.contains(word));
        if unsupported {
            if let Some(trace) = &config.trace {
                trace.log("usage_options_fallback", json!({"status":status.as_u16()}));
            }
            payload.as_object_mut().unwrap().remove("stream_options");
            if let Some(trace) = &config.trace {
                trace.log("http_attempt", json!({"attempt":2}));
            }
            response = send(config, &client, &payload).await?;
        } else {
            bail!("模型服务返回 HTTP {status}，请检查 API 地址、模型名及请求参数");
        }
    }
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
    if let Some(trace) = &config.trace {
        trace.log(
            "response_headers",
            json!({"elapsed_ms":started.elapsed().as_millis(),"status":response.status().as_u16()}),
        );
    }
    observation.phase = "waiting_first_event";
    emit(Delta::Phase("等待模型首个事件"))?;
    let stream = response
        .bytes_stream()
        .map(|chunk| chunk.map(|b| b.to_vec()).map_err(anyhow::Error::from));
    decode_stream(config, stream, emit, observation).await
}

pub async fn replay_stream(
    config: &Config,
    chunks: Vec<Vec<u8>>,
    emit: impl FnMut(Delta) -> Result<()>,
) -> Result<StreamReport> {
    let now = std::time::Instant::now();
    let observation = StreamTrace {
        trace: None,
        started: now,
        last: now,
        phase: "replay",
        finished: false,
        events: 0,
        raw_bytes: 0,
        reasoning_bytes: 0,
        sample: String::new(),
        wire: Vec::new(),
        capture_truncated: false,
        first_event_ms: None,
        first_content_ms: None,
        first_reasoning_ms: None,
    };
    let mut offline = config.clone();
    offline.trace = None;
    decode_stream(
        &offline,
        futures_util::stream::iter(chunks.into_iter().map(Ok)),
        emit,
        observation,
    )
    .await
}

async fn decode_stream<S>(
    config: &Config,
    mut stream: S,
    mut emit: impl FnMut(Delta) -> Result<()>,
    mut observation: StreamTrace,
) -> Result<StreamReport>
where
    S: futures_util::Stream<Item = Result<Vec<u8>>> + Unpin,
{
    let started = observation.started;
    let mut parser = SseParser::default();
    let mut report = StreamReport::default();
    let detailed = config.trace.as_ref().is_some_and(|t| t.content_enabled());
    let mut body = String::new();
    let mut reasoning_body = String::new();
    let mut prefix = String::new();
    let mut normalized_content = String::new();
    let mut normalized_reasoning = String::new();
    let mut decoder = crate::model::Decoder::new(&config.model);
    let mut native = crate::model::NativeCall::default();
    let mut sequence = 0usize;
    let mut last_generated = 0usize;
    let mut last_usage = None;
    loop {
        let chunk = timeout(config.idle_duration(), stream.next())
            .await
            .context("等待模型后续数据超时")?;
        let Some(chunk) = chunk else {
            bail!("模型连接提前关闭，未收到 [DONE]；已输出内容可能不完整");
        };
        let chunk = chunk.context("读取模型流失败")?;
        if config.trace.as_ref().is_some_and(|t| t.content_enabled()) {
            let remaining = (8 * 1024 * 1024usize).saturating_sub(observation.wire.len());
            observation
                .wire
                .extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            observation.capture_truncated |= chunk.len() > remaining;
        }
        for event in parser.push(&chunk)? {
            if observation.events == 0 {
                emit(Delta::Phase("等待模型正文或思考"))?;
            }
            observation
                .first_event_ms
                .get_or_insert(started.elapsed().as_millis());
            observation.phase = "streaming";
            if event.trim() == "[DONE]" {
                if report.protocol_error.is_none() {
                    match decoder.finish() {
                        Ok(parts) => {
                            for piece in parts {
                                publish(
                                    piece,
                                    &mut report,
                                    &mut normalized_content,
                                    &mut normalized_reasoning,
                                    detailed,
                                    &mut emit,
                                )?;
                            }
                        }
                        Err(error) => report.protocol_error = Some(format!("{error:#}")),
                    }
                    match native.finish() {
                        Ok(call) => report.tool_call = call,
                        Err(error) => report.protocol_error = Some(format!("{error:#}")),
                    }
                    if let Some(call) = decoder.tool.take() {
                        if report.tool_call.is_some() {
                            report.protocol_error =
                                Some("混合了原生和 Kimi 通道调用，拒绝执行".into());
                        } else {
                            report.tool_call = Some(call);
                        }
                    }
                }
                if report.content_bytes > 0 {
                    observation
                        .first_content_ms
                        .get_or_insert(started.elapsed().as_millis());
                }
                if report.reasoning_bytes > 0 {
                    observation
                        .first_reasoning_ms
                        .get_or_insert(started.elapsed().as_millis());
                }
                report.usage_complete = last_usage.is_some_and(|event| event >= last_generated);
                if let Some(trace) = &config.trace {
                    let hint = if report.tool_call.is_some() {
                        "normalized-tool"
                    } else if prefix.contains("<|open|>") || prefix.contains("<|close|>") {
                        "kimi-xtml"
                    } else if prefix.contains("<｜DSML｜") {
                        "dsml"
                    } else if prefix.trim_start().starts_with(['{', '[']) {
                        "json"
                    } else {
                        "text"
                    };
                    let mut data = json!({"finish_reason":report.finish_reason,"content_bytes":report.content_bytes,"reasoning_bytes":report.reasoning_bytes,"completion_tokens":report.completion_tokens,"reasoning_tokens":report.reasoning_tokens,"elapsed_ms":started.elapsed().as_millis(),"protocol_hint":hint,"adapter":decoder.family,"raw_content_bytes":report.raw_content_bytes,"protocol_error":report.protocol_error,"usage":report.usage,"usage_complete":report.usage_complete,"first_event_ms":observation.first_event_ms,"first_content_ms":observation.first_content_ms,"first_reasoning_ms":observation.first_reasoning_ms});
                    if detailed {
                        data["content"] = json!(body);
                        data["reasoning"] = json!(reasoning_body);
                        data["normalized_content"] = json!(normalized_content);
                        data["normalized_reasoning"] = json!(normalized_reasoning);
                    }
                    trace.log("model_response", data);
                    trace.check()?;
                }
                emit(Delta::Usage {
                    usage: report.usage.clone(),
                    finished: true,
                    complete: report.usage_complete,
                })?;
                observation.finished = true;
                return Ok(report);
            }
            sequence += 1;
            let value: Value = serde_json::from_str(&event).context("模型返回了无效的 SSE JSON")?;
            if let Some(error) = value.get("error") {
                bail!("模型返回错误：{error}");
            }
            if let Some(calls) = value
                .pointer("/choices/0/delta/tool_calls")
                .filter(|v| !v.is_null())
            {
                if calls.as_array().is_some_and(|v| !v.is_empty()) {
                    last_generated = sequence;
                }
                if calls.as_array().is_some_and(|v| !v.is_empty()) {
                    emit(Delta::Phase("接收工具调用"))?;
                }
                if let Err(error) = native.push(calls) {
                    report.protocol_error = Some(format!("{error:#}"));
                }
            }
            if value
                .pointer("/choices/0/delta/refusal")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                bail!("模型拒绝输出，不能执行工具调用");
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
            if let Some(usage) = value.get("usage").filter(|u| u.is_object()) {
                let usage = crate::usage::TokenUsage::parse(usage);
                if usage.reported() {
                    report.usage.merge(&usage);
                    last_usage = Some(sequence);
                    report.completion_tokens = report.usage.output;
                    report.reasoning_tokens = report.usage.reasoning;
                    emit(Delta::Usage {
                        usage: report.usage.clone(),
                        finished: false,
                        complete: false,
                    })?;
                }
            }
            let reasoning = [
                "/choices/0/delta/reasoning_content",
                "/choices/0/delta/reasoning",
                "/choices/0/delta/provider_specific_fields/reasoning_content",
            ]
            .iter()
            .filter_map(|path| value.pointer(path).and_then(Value::as_str))
            .find(|text| !text.is_empty());
            if let Some(text) = reasoning {
                last_generated = sequence;
                decoder.explicit_reasoning();
                if detailed {
                    reasoning_body.push_str(text);
                }
                publish(
                    crate::model::Piece::Reasoning(text.to_owned()),
                    &mut report,
                    &mut normalized_content,
                    &mut normalized_reasoning,
                    detailed,
                    &mut emit,
                )?;
            }
            let content = value
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
                .or_else(|| {
                    if report.raw_content_bytes == 0 {
                        value
                            .pointer("/choices/0/message/content")
                            .and_then(Value::as_str)
                            .or_else(|| value.pointer("/choices/0/text").and_then(Value::as_str))
                    } else {
                        None
                    }
                });
            if let Some(text) = content.filter(|s| !s.is_empty()) {
                last_generated = sequence;
                report.raw_content_bytes += text.len();
                if report.raw_content_bytes > 1024 * 1024 {
                    bail!("模型原始输出超过 1 MiB");
                }
                if detailed {
                    body.push_str(text);
                    if observation.sample.len() < 8192 {
                        observation.sample.extend(text.chars().take(2048));
                    }
                }
                if prefix.len() < 512 {
                    prefix.extend(text.chars().take(128));
                }
                if report.protocol_error.is_none() {
                    match decoder.push(text) {
                        Ok(parts) => {
                            for piece in parts {
                                publish(
                                    piece,
                                    &mut report,
                                    &mut normalized_content,
                                    &mut normalized_reasoning,
                                    detailed,
                                    &mut emit,
                                )?;
                            }
                        }
                        Err(error) => report.protocol_error = Some(format!("{error:#}")),
                    }
                }
            }
            observation.progress(&report);
        }
    }
}

async fn send(
    config: &Config,
    client: &reqwest::Client,
    payload: &Value,
) -> Result<reqwest::Response> {
    let mut request = client
        .post(config.endpoint()?)
        .header("Accept", "text/event-stream")
        .json(payload);
    if let Some(key) = &config.api_key {
        request = request.bearer_auth(key);
    }
    timeout(config.idle_duration(), request.send())
        .await
        .context("等待模型响应头超时")?
        .context("连接模型服务失败")
}

fn publish(
    piece: crate::model::Piece,
    report: &mut StreamReport,
    content: &mut String,
    reasoning: &mut String,
    detailed: bool,
    emit: &mut impl FnMut(Delta) -> Result<()>,
) -> Result<()> {
    match piece {
        crate::model::Piece::Content(text) => {
            if !text.is_empty() {
                emit(Delta::Phase("正在回复"))?;
            }
            report.content_bytes += text.len();
            if detailed {
                content.push_str(&text);
            }
            emit(Delta::Content(text))
        }
        crate::model::Piece::Reasoning(text) => {
            if !text.is_empty() {
                emit(Delta::Phase("正在思考"))?;
            }
            report.reasoning_bytes += text.len();
            if detailed {
                reasoning.push_str(&text);
            }
            emit(Delta::Reasoning(text))
        }
    }
}
