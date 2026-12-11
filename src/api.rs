use crate::{config::Config, sse::SseParser};
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::time::timeout;

#[derive(Debug)]
pub enum Delta {
    Model(String),
    Content(String),
    Reasoning(String),
    Started,
    Status(String),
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

pub async fn models(config: &Config) -> Result<Vec<String>> {
    if config.provider == crate::config::Provider::Maas {
        return maas_catalog(config, true).await;
    }
    fetch_models(config).await
}

async fn maas_catalog(config: &Config, force: bool) -> Result<Vec<String>> {
    let pool = config.model_pool()?;
    let mut cache = pool.catalog.lock().await;
    if let Some((at, ids)) = cache.as_ref() {
        if !force && at.elapsed().as_secs() < 60 {
            return Ok(ids.clone());
        }
    }
    match fetch_models(config).await {
        Ok(ids) => {
            *cache = Some((std::time::Instant::now(), ids.clone()));
            Ok(ids)
        }
        Err(_) if !force && cache.is_some() => Ok(cache.as_ref().unwrap().1.clone()),
        Err(error) => Err(error),
    }
}

pub(crate) async fn resolve_models(config: &Config) -> Result<Config> {
    let mut resolved = config.clone();
    if config.provider == crate::config::Provider::Maas && (config.model == "auto" || config.discover_fallbacks) {
        let mut ids = match maas_catalog(config, false).await {
            Ok(ids) => ids,
            Err(_) if config.model != "auto" => Vec::new(),
            Err(error) => return Err(error),
        };
        let pool = config.model_pool()?;
        ids.sort_by_key(|id| {
            let name = id.to_ascii_lowercase();
            (
                !pool.model_available(id),
                name.starts_with("021"),
                name.contains("thinking") || name.contains("reasoner"),
                !name.contains("flash"),
            )
        });
        if config.model == "auto" {
            resolved.model = ids.first().context("MaaS 当前没有列出可用模型")?.clone();
        }
        if config.discover_fallbacks {
            resolved.fallback_models = ids.into_iter().filter(|id| id != &resolved.model).collect();
        }
        resolved.discover_fallbacks = false;
    }
    Ok(resolved)
}

async fn fetch_models(config: &Config) -> Result<Vec<String>> {
    let response = config.model_pool()?.models(config).await?;
    if config.provider == crate::config::Provider::Mimo
        && matches!(response.status().as_u16(), 404 | 405)
    {
        let mut models = config.models_in_priority()?;
        for id in ["mimo-v2.6-pro", "mimo-v2.6-flash"] {
            if !models.iter().any(|m| m == id) {
                models.push(id.to_owned());
            }
        }
        return Ok(models);
    }
    let value: Value = timeout(config.idle_duration(), response.error_for_status()?.json())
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
    if ids.is_empty() && config.provider != crate::config::Provider::Maas {
        bail!("服务返回空模型列表");
    }
    Ok(ids)
}

pub async fn stream(
    config: &Config,
    messages: &[Value],
    mut emit: impl FnMut(Delta) -> Result<()>,
) -> Result<StreamReport> {
    let resolved = resolve_models(config).await?;
    let mut actual_model = resolved.model.clone();
    let result = {
        let request = stream_inner(&resolved, messages, |delta| {
            if let Delta::Model(model) = &delta { actual_model = model.clone(); }
            emit(delta)
        });
        tokio::time::timeout(Duration::from_secs(resolved.generation_timeout), request)
            .await.unwrap_or_else(|_| Err(anyhow::anyhow!("generation_deadline")))
    };
    if let Err(error) = &result {
        if error.downcast_ref::<crate::recovery::OutputFault>().is_some()
            || error.to_string() == "generation_deadline"
            || crate::recovery::transient_stream_error(error)
        {
            resolved.model_pool()?.generation_failed(&actual_model);
            if let Some(trace) = &resolved.trace {
                trace.log("model_health", json!({"model":actual_model,"state":"Cooldown","reason":"generation_failed","cooldown_seconds":60}));
            }
        }
    }
    result
}

async fn stream_inner(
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
        data["execution_context"]=config.trace_execution.clone();
        if trace.content_enabled() {
            data["execution_contract"]=json!({"autopilot":config.autopilot,"acceptance":config.node_checks,"outputs":config.node_outputs,"review":config.review});
            data["conversation"] = json!(messages);
        }
        trace.log("model_request", data);
        trace.check_async().await?;
    }
    let mut payload = json!({"model":config.model,"messages":messages,"stream":true,"max_tokens":config.max_tokens});
    if config.json_response {
        payload["response_format"] = json!({"type":"json_object"});
    }
    if !config.no_stream_usage {
        payload["stream_options"] = json!({"include_usage":true});
    }
    emit(Delta::Started)?;
    emit(Delta::Phase("等待模型响应头"))?;
    let response = config
        .model_pool()?
        .request(config, Some(&payload), |text| emit(Delta::Status(text)))
        .await?;
    if !response.status().is_success() {
        if let Some(trace) = &config.trace {
            trace.log("http_error",json!({"status":response.status().as_u16(),"elapsed_ms":started.elapsed().as_millis()}));
        }
        bail!(
            "模型服务返回 HTTP {}，请检查 API 地址、模型名及密钥",
            response.status()
        );
    }
    let mut actual_config = config.clone();
    if let Some(model) = response.extensions().get::<String>() {
        actual_config.model = model.clone();
    }
    let config = &actual_config;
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
            json!({"elapsed_ms":started.elapsed().as_millis(),"status":response.status().as_u16(),"endpoint":response.url().as_str()}),
        );
    }
    emit(Delta::Model(config.model.clone()))?;
    emit(Delta::Status(format!("实际模型：{}", config.model)))?;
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
                    trace.check_async().await?;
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
            content.push_str(&text);
            if content.len() > 1024 * 1024 || crate::recovery::anomalous(content) {
                return Err(crate::recovery::OutputFault.into());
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

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    fn observation() -> StreamTrace {
        let now = std::time::Instant::now();
        StreamTrace {
            trace: None,
            started: now,
            last: now,
            phase: "test",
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
        }
    }

    async fn decode_chunks(
        model: &str,
        chunks: Vec<Vec<u8>>,
    ) -> Result<(StreamReport, Vec<Delta>)> {
        let mut config = Config::parse_from(["r-agent"]);
        config.model = model.to_owned();
        let mut deltas = Vec::new();
        let report = decode_stream(
            &config,
            futures_util::stream::iter(chunks.into_iter().map(Ok)),
            |delta| {
                deltas.push(delta);
                Ok(())
            },
            observation(),
        )
        .await?;
        Ok((report, deltas))
    }

    async fn decode(model: &str, payloads: &[&str]) -> Result<(StreamReport, Vec<Delta>)> {
        let chunks = payloads
            .iter()
            .map(|p| format!("data: {p}\n\n").into_bytes())
            .collect();
        decode_chunks(model, chunks).await
    }

    #[tokio::test]
    async fn rejects_protocol_overrun_before_stream_completion() {
        for prefix in [
            r#"{"type":"final","content":"hello"}"#,
            r#"{"type":"tool_call","name":"list_dir","arguments":{"path":"."}}"#,
        ] {
            let first = json!({"choices":[{"delta":{"content":prefix}}]}).to_string();
            let extra = json!({"choices":[{"delta":{"content":" {"}}]}).to_string();
            // No finish_reason or DONE. A client waiting for EOF fails this assertion.
            let error = decode("scripted", &[&first, &extra]).await.unwrap_err();
            assert!(error.downcast_ref::<crate::recovery::OutputFault>().is_some());
        }
        let valid = r#"{"type":"final","content":"literal } { and \"quoted\""}"#;
        let event = json!({"choices":[{"delta":{"content":valid}}]}).to_string();
        decode("scripted", &[&event, "[DONE]"]).await.unwrap();
    }

    #[tokio::test]
    async fn auto_selection_skips_models_with_generation_failures() {
        let mut config = Config::parse_from(["R", "--model", "flash-a", "--fallback-models", "flash-b"]);
        let pool = config.model_pool().unwrap();
        *pool.catalog.lock().await = Some((std::time::Instant::now(),
            vec!["thinking".into(), "flash-a".into(), "flash-b".into()]));
        config.model = "auto".into();
        config.discover_fallbacks = true;
        assert_eq!(resolve_models(&config).await.unwrap().model, "flash-a");
        pool.generation_failed("flash-a");
        assert!(!pool.model_available("flash-a"));
        assert_eq!(resolve_models(&config).await.unwrap().model, "flash-b");
        config.model = "flash-a".into();
        assert_eq!(resolve_models(&config).await.unwrap().model, "flash-a");
    }

    #[tokio::test]
    async fn auto_priority_places_021_after_other_available_models() {
        let mut config = Config::parse_from(["R", "--model", "auto"]);
        config.discover_fallbacks = true;
        let pool = config.model_pool().unwrap();
        *pool.catalog.lock().await = Some((std::time::Instant::now(), vec![
            "021SFM-Flash".into(), "Kimi-K3.1-Pro".into(),
            "DeepSeek-V4.1-Flash".into(), "021SFM-Thinking".into(), "GLM-5.3".into(),
        ]));
        let resolved = resolve_models(&config).await.unwrap();
        assert_eq!(resolved.models_in_priority().unwrap(), [
            "DeepSeek-V4.1-Flash", "Kimi-K3.1-Pro", "GLM-5.3",
            "021SFM-Flash", "021SFM-Thinking",
        ]);
        config.model = "021SFM-Flash".into();
        config.discover_fallbacks = false;
        config.fallback_models = vec!["021SFM-Thinking".into(), "GLM-5.3".into()];
        assert_eq!(resolve_models(&config).await.unwrap().models_in_priority().unwrap(), [
            "021SFM-Flash", "021SFM-Thinking", "GLM-5.3",
        ]);
    }

    fn contents(deltas: &[Delta]) -> Vec<String> {
        deltas
            .iter()
            .filter_map(|d| match d {
                Delta::Content(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn content_deltas_and_finish_reason_are_reported() {
        let (report, deltas) = decode(
            "DeepSeek-V4-Flash",
            &[
                r#"{"choices":[{"index":0,"delta":{"content":"你好"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"，世界"},"finish_reason":"stop"}]}"#,
                "[DONE]",
            ],
        )
        .await
        .unwrap();
        assert_eq!(contents(&deltas), ["你好", "，世界"]);
        assert_eq!(report.content_bytes, "你好，世界".len());
        assert_eq!(report.finish_reason.as_deref(), Some("stop"));
        assert!(report.protocol_error.is_none());
        assert!(!report.truncated());
    }

    #[tokio::test]
    async fn missing_done_marks_the_stream_broken() {
        let error = decode(
            "DeepSeek-V4-Flash",
            &[r#"{"choices":[{"index":0,"delta":{"content":"断流"}}]}"#],
        )
        .await
        .expect_err("断流必须报错");
        assert!(error.to_string().contains("未收到 [DONE]"), "{error:#}");
    }

    #[tokio::test]
    async fn reasoning_paths_are_normalized() {
        let (report, deltas) = decode(
            "Kimi-K3",
            &[
                r#"{"choices":[{"index":0,"delta":{"reasoning_content":"推理一"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"reasoning":"推理二"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"答案"}}]}"#,
                "[DONE]",
            ],
        )
        .await
        .unwrap();
        let reasoning: Vec<String> = deltas
            .iter()
            .filter_map(|d| match d {
                Delta::Reasoning(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning, ["推理一", "推理二"]);
        assert_eq!(contents(&deltas), ["答案"]);
        assert_eq!(report.reasoning_bytes, "推理一推理二".len());
    }

    #[tokio::test]
    async fn native_tool_calls_reassemble_fragments() {
        let (report, _) = decode(
            "DeepSeek-V4-Flash",
            &[
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read_","arguments":"{\"path\":"}}]}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"file","arguments":"\"a\"}"}}]}}]}"#,
                "[DONE]",
            ],
        )
        .await
        .unwrap();
        let call = report.tool_call.expect("应拼出单调用");
        assert_eq!(call.name, "read_file");
        assert_eq!(call.arguments, json!({"path": "a"}));
        assert!(report.protocol_error.is_none());
    }

    #[tokio::test]
    async fn native_parallel_calls_are_rejected() {
        let (report, _) = decode(
            "DeepSeek-V4-Flash",
            &[
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read_file","arguments":"{}"}},{"index":1,"id":"b","function":{"name":"list_dir","arguments":"{}"}}]}}]}"#,
                "[DONE]",
            ],
        )
        .await
        .unwrap();
        assert!(report.tool_call.is_none());
        assert!(
            report
                .protocol_error
                .as_deref()
                .is_some_and(|e| e.contains("并行")),
            "{:?}",
            report.protocol_error
        );
    }

    #[tokio::test]
    async fn mixing_native_and_channel_calls_is_rejected() {
        let (report, _) = decode(
            "Kimi-K3",
            &[
                r#"{"choices":[{"index":0,"delta":{"content":"<|open|>tools<|sep|><|open|>call tool=\"read_file\" index=\"1\"<|sep|><|open|>argument key=\"path\" type=\"string\"<|sep|>a<|close|>argument<|sep|><|close|>call<|sep|><|close|>tools<|sep|>"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"list_dir","arguments":"{}"}}]}}]}"#,
                "[DONE]",
            ],
        )
        .await
        .unwrap();
        assert!(
            report
                .protocol_error
                .as_deref()
                .is_some_and(|e| e.contains("混合")),
            "{:?}",
            report.protocol_error
        );
    }

    #[tokio::test]
    async fn usage_complete_requires_usage_after_generation() {
        let usage = r#"{"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
        let (late, deltas) = decode(
            "DeepSeek-V4-Flash",
            &[
                r#"{"choices":[{"index":0,"delta":{"content":"hi"}}]}"#,
                usage,
                "[DONE]",
            ],
        )
        .await
        .unwrap();
        assert!(late.usage_complete);
        assert_eq!(late.completion_tokens, Some(5));
        assert!(matches!(
            deltas.last(),
            Some(Delta::Usage {
                finished: true,
                complete: true,
                ..
            })
        ));

        let (early, deltas) = decode(
            "DeepSeek-V4-Flash",
            &[
                usage,
                r#"{"choices":[{"index":0,"delta":{"content":"hi"}}]}"#,
                "[DONE]",
            ],
        )
        .await
        .unwrap();
        assert!(!early.usage_complete);
        assert!(matches!(
            deltas.last(),
            Some(Delta::Usage {
                finished: true,
                complete: false,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn refusal_error_and_content_filter_bail() {
        for (payload, expect) in [
            (
                r#"{"error":{"message":"炸了"}}"#,
                "模型返回错误",
            ),
            (
                r#"{"choices":[{"index":0,"delta":{"refusal":"我拒绝"}}]}"#,
                "模型拒绝输出",
            ),
            (
                r#"{"choices":[{"index":0,"delta":{"content":"x"},"finish_reason":"content_filter"}]}"#,
                "模型输出被过滤",
            ),
        ] {
            let error = decode("DeepSeek-V4-Flash", &[payload, "[DONE]"])
                .await
                .err()
                .unwrap_or_else(|| panic!("应报错：{payload}"));
            assert!(error.to_string().contains(expect), "{error:#}");
        }
    }

    #[tokio::test]
    async fn non_streaming_shapes_fall_back_when_no_delta_content() {
        let (report, deltas) = decode(
            "DeepSeek-V4-Flash",
            &[
                r#"{"choices":[{"message":{"content":"全文内容"}}]}"#,
                "[DONE]",
            ],
        )
        .await
        .unwrap();
        assert_eq!(contents(&deltas), ["全文内容"]);
        assert_eq!(report.content_bytes, "全文内容".len());

        let (_, deltas) = decode("DeepSeek-V4-Flash", &[r#"{"choices":[{"text":"直出文本"}]}"#, "[DONE]"])
            .await
            .unwrap();
        assert_eq!(contents(&deltas), ["直出文本"]);
    }

    /// 同一 SSE 字节流按不同网络块切分，解码结果必须一致。
    #[tokio::test]
    async fn byte_splitting_never_changes_the_decoding() {
        let payloads = [
            r#"{"choices":[{"index":0,"delta":{"reasoning_content":"想"}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"你好"},"finish_reason":"stop"}]}"#,
            r#"{"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
            "[DONE]",
        ];
        let wire: Vec<u8> = payloads
            .iter()
            .flat_map(|p| format!("data: {p}\n\n").into_bytes())
            .collect();
        let whole = decode_chunks("DeepSeek-V4-Flash", vec![wire.clone()])
            .await
            .unwrap();
        let per_byte = decode_chunks(
            "DeepSeek-V4-Flash",
            wire.iter().map(|b| vec![*b]).collect(),
        )
        .await
        .unwrap();
        assert_eq!(
            format!("{:?}", whole.1),
            format!("{:?}", per_byte.1),
            "delta 序列不一致"
        );
        assert_eq!(whole.0.content_bytes, per_byte.0.content_bytes);
        assert_eq!(whole.0.finish_reason, per_byte.0.finish_reason);
        assert_eq!(whole.0.usage_complete, per_byte.0.usage_complete);
    }
}
