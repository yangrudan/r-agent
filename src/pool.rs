//! Process/session shared HTTP connections and priority-ordered circuit breakers.
use crate::config::Config;
use anyhow::{bail, Context, Result};
use reqwest::{Response, Url};
use serde_json::{json, Value};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

const THRESHOLD: u8 = 3;
const COOLDOWN: Duration = Duration::from_secs(60);

/// Preserve the earliest useful retry time across the agent / DAG boundary.
#[derive(Debug)]
pub struct Unavailable {
    pub retry_at: Instant,
    pub not_sent: bool,
    message: String,
}
impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.message.fmt(f) }
}
impl std::error::Error for Unavailable {}

fn retry_delay(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    value.parse::<u64>().ok().map(Duration::from_secs).or_else(|| {
        httpdate::parse_http_date(value).ok().map(|at| {
            at.duration_since(std::time::SystemTime::now()).unwrap_or_default()
        })
    })
}

#[derive(Debug)]
enum Health {
    Healthy,
    Cooldown(Instant),
}

#[derive(Debug)]
struct ModelState {
    model: String,
    health: Health,
    failures: u8,
    epoch: u64,
}
impl ModelState {
    fn available(&mut self, now: Instant) -> bool {
        match self.health {
            Health::Healthy => true,
            Health::Cooldown(until) if now >= until => {
                self.health = Health::Healthy;
                self.failures = 0;
                self.epoch += 1;
                true
            }
            _ => false,
        }
    }
    fn record(&mut self, epoch: u64, failure: bool, now: Instant) -> bool {
        // An old in-flight success must not reopen an already tripped breaker.
        if epoch != self.epoch {
            return false;
        }
        if failure {
            self.failures += 1;
            if self.failures >= THRESHOLD {
                self.health = Health::Cooldown(now + COOLDOWN);
                self.epoch += 1;
                return true;
            }
        } else {
            self.failures = 0;
        }
        false
    }
}

pub struct ModelPool {
    client: reqwest::Client,
    endpoint: Url,
    pub(crate) catalog: tokio::sync::Mutex<Option<(Instant, Vec<String>)>>,
    nodes: Mutex<Vec<ModelState>>,
}
impl ModelPool {
    pub fn new(config: &Config) -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(config.connect_timeout))
                .pool_idle_timeout(Duration::from_secs(60))
                .pool_max_idle_per_host(8)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            endpoint: config.endpoint()?,
            catalog: Default::default(),
            nodes: Mutex::new(
                config
                    .models_in_priority()?
                    .into_iter()
                    .filter(|model| model != "auto")
                    .map(|model| ModelState {
                        model,
                        health: Health::Healthy,
                        failures: 0,
                        epoch: 0,
                    })
                    .collect(),
            ),
        })
    }

    pub async fn models(&self, config: &Config) -> Result<Response> {
        let mut request = self.client.get(config.models_endpoint()?);
        request = config.authenticate(request);
        Ok(tokio::time::timeout(config.idle_duration(), request.send())
            .await
            .context("读取模型列表超时")??)
    }
    pub fn model_available(&self, model: &str) -> bool {
        self.nodes.lock().unwrap().iter().find(|node| node.model == model)
            .is_none_or(|node| !matches!(node.health, Health::Cooldown(until) if until > Instant::now()))
    }

    pub fn generation_failed(&self, model: &str) {
        let mut nodes = self.nodes.lock().unwrap();
        if let Some(node) = nodes.iter_mut().find(|node| node.model == model) {
            node.health = Health::Cooldown(Instant::now() + COOLDOWN);
            node.epoch += 1;
        }
    }

    pub fn summary(&self) -> Vec<String> {
        let now = Instant::now();
        self.nodes
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let state = match n.health {
                    Health::Cooldown(until) if until > now => format!(
                        "Cooldown · 剩余 {}s",
                        (until - now).as_secs().saturating_add(1)
                    ),
                    _ => "Healthy".into(),
                };
                format!(
                    "模型 {} · {} · {} · 连续失败 {}/3",
                    i + 1,
                    n.model,
                    state,
                    if matches!(n.health, Health::Cooldown(until) if until <= now) {
                        0
                    } else {
                        n.failures
                    }
                )
            })
            .collect()
    }

    /// A cooling pool should keep work queued, without spending a node attempt.
    pub fn ready_at(&self, config: &Config) -> Option<Instant> {
        let priority = config.models_in_priority().ok()?;
        let nodes = self.nodes.lock().unwrap();
        let now = Instant::now();
        let mut earliest = None;
        for model in priority {
            let node = nodes.iter().find(|node| node.model == model)?;
            let Health::Cooldown(until) = node.health else { return None; };
            if until <= now { return None; }
            earliest = Some(earliest.map_or(until, |at: Instant| at.min(until)));
        }
        earliest
    }

    /// Fail over only before accepting a successful response body. Each node is
    /// visited at most once, apart from one bounded include_usage compatibility retry.
    pub async fn request(
        &self,
        config: &Config,
        payload: Option<&Value>,
        mut notify: impl FnMut(String) -> Result<()>,
    ) -> Result<Response> {
        let priority = config.models_in_priority()?;
        let order = {
            let mut nodes = self.nodes.lock().unwrap();
            priority
                .iter()
                .map(|model| {
                    if let Some(i) = nodes.iter().position(|n| &n.model == model) {
                        i
                    } else {
                        nodes.push(ModelState {
                            model: model.clone(),
                            health: Health::Healthy,
                            failures: 0,
                            epoch: 0,
                        });
                        nodes.len() - 1
                    }
                })
                .collect::<Vec<_>>()
        };
        let mut attempts = 0;
        let mut tried = 0;
        let mut last_error = String::new();
        let mut failover_from: Option<(String, String)> = None;
        for index in order {
            let (model, epoch, recovered, cooling) = {
                let mut nodes = self.nodes.lock().unwrap();
                let node = &mut nodes[index];
                let was_cooldown = matches!(node.health, Health::Cooldown(_));
                if !node.available(Instant::now()) {
                    (node.model.clone(), node.epoch, false, true)
                } else {
                    (node.model.clone(), node.epoch, was_cooldown, false)
                }
            };
            if cooling {
                if let Some(trace) = &config.trace {
                    trace.log("model_skipped", json!({"model":model,"state":"Cooldown"}));
                }
                continue;
            }
            if let Some((from, reason)) = failover_from.take() {
                notify(format!("模型切换：{from} → {model}（{reason}）"))?;
                if let Some(trace) = &config.trace {
                    trace.log("model_switched", json!({"from":from,"to":model,"reason":reason}));
                }
            }
            tried += 1;
            let url = if payload.is_none() {
                let mut url = self.endpoint.clone();
                let path = url.path().trim_end_matches("/chat/completions");
                url.set_path(&format!("{path}/models"));
                url
            } else {
                self.endpoint.clone()
            };
            if let Some(trace) = &config.trace {
                if recovered {
                    trace.log(
                        "model_health",
                        json!({"model":model,"state":"Healthy","reason":"cooldown_expired"}),
                    );
                }
                trace.log(
                    "model_selected",
                    json!({"model":model,"endpoint":url.as_str()}),
                );
            }
            notify(format!("{} 模型 {model} · {url}", config.provider.label()))?;
            let mut body = payload.cloned().map(|mut body| {
                body["model"] = json!(model);
                crate::model::adapt_request(&model, &mut body);
                if config.provider == crate::config::Provider::Mimo {
                    if let Some(limit) = body.as_object_mut().unwrap().remove("max_tokens") {
                        body["max_completion_tokens"] = limit;
                    }
                }
                body
            });
            let mut usage_retried = false;
            loop {
                attempts += 1;
                if let Some(trace) = &config.trace {
                    trace.log(
                        "http_attempt",
                        json!({"attempt":attempts,"model":model,"endpoint":url.as_str()}),
                    );
                }
                let mut request = match &body {
                    Some(body) => self
                        .client
                        .post(url.clone())
                        .header("Accept", "text/event-stream")
                        .json(body),
                    None => self.client.get(url.clone()),
                };
                request = config.authenticate(request);
                let sent = tokio::time::timeout(config.idle_duration(), request.send()).await;
                let (failure, retry, reason, response) = match sent {
                    Err(_) => (true, true, "等待模型响应头超时".to_string(), None),
                    Ok(Err(error)) => {
                        let failure = error.is_timeout();
                        let retry = failure || error.is_connect();
                        (failure, retry, format!("连接模型服务失败：{error}"), None)
                    }
                    Ok(Ok(mut response)) => {
                        let status = response.status();
                        if !usage_retried
                            && matches!(status.as_u16(), 400 | 422)
                            && body
                                .as_ref()
                                .is_some_and(|b| b.get("stream_options").is_some())
                        {
                            self.record(config, index, epoch, false, "non_5xx");
                            let mut bytes = Vec::new();
                            while let Some(chunk) =
                                tokio::time::timeout(config.idle_duration(), response.chunk())
                                    .await
                                    .context("读取模型错误响应超时")??
                            {
                                let remaining = 8192usize.saturating_sub(bytes.len());
                                bytes.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
                                if bytes.len() >= 8192 {
                                    break;
                                }
                            }
                            let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
                            if (text.contains("stream_options") || text.contains("include_usage"))
                                && [
                                    "unsupported",
                                    "unknown",
                                    "not permitted",
                                    "extra_forbidden",
                                    "extra inputs",
                                    "unrecognized",
                                ]
                                .iter()
                                .any(|word| text.contains(word))
                            {
                                body.as_mut()
                                    .unwrap()
                                    .as_object_mut()
                                    .unwrap()
                                    .remove("stream_options");
                                usage_retried = true;
                                if let Some(trace) = &config.trace {
                                    trace.log(
                                        "usage_options_fallback",
                                        json!({"status":status.as_u16(),"model":model}),
                                    );
                                }
                                continue;
                            }
                            bail!("模型服务返回 HTTP {status}，请检查 API 地址、模型名及请求参数");
                        }
                        let denied = config.provider == crate::config::Provider::Maas && matches!(status.as_u16(), 401 | 403 | 404);
                        if status.is_server_error() || status.as_u16() == 429 || denied {
                            let delay = retry_delay(response.headers()).or_else(|| (denied || status.as_u16() == 429).then_some(COOLDOWN));
                            if let Some(delay) = delay {
                                let Some(until) = Instant::now().checked_add(delay) else {
                                    return Err(crate::recovery::Stop(format!("HTTP {status} 的 Retry-After 超出可调度范围，停止自动重试")).into());
                                };
                                let mut nodes = self.nodes.lock().unwrap();
                                let node = &mut nodes[index];
                                let until = match node.health { Health::Cooldown(old) => old.max(until), _ => until };
                                node.health = Health::Cooldown(until);
                                node.epoch += 1;
                            }
                            if let Some(trace) = &config.trace {
                                trace.log(
                                    "http_error",
                                    json!({"status":status.as_u16(),"model":model,"retry_after_ms":delay.map(|d|d.as_millis())}),
                                );
                            }
                            (true, true, format!("HTTP {status}"), Some(response))
                        } else {
                            self.record(config, index, epoch, false, "non_retryable_http");
                            let mut response = response;
                            response.extensions_mut().insert(model.clone());
                            return Ok(response);
                        }
                    }
                };
                let cooldown = self.record(config, index, epoch, failure, &reason);
                last_error = format!("模型 {model}：{reason}");
                notify(format!(
                    "{last_error}{}",
                    if cooldown { " · Cooldown 60s" } else { "" }
                ))?;
                if !retry {
                    bail!("{last_error}");
                }
                // Drop a retryable HTTP response; no SSE/body from it has been emitted.
                drop(response);
                if let Some(trace) = &config.trace {
                    trace.log(
                        "model_failover",
                        json!({"model":model,"reason":reason,"cooldown":cooldown}),
                    );
                }
                failover_from = Some((model.clone(), reason));
                break;
            }
        }
        let retry_at = self
                .nodes
                .lock()
                .unwrap()
                .iter()
                .filter(|n| priority.contains(&n.model))
                .map(|n| match n.health {
                    Health::Cooldown(until) => until,
                    _ => Instant::now() + Duration::from_secs(1),
                })
                .min()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
        let wait = retry_at.saturating_duration_since(Instant::now()).as_secs() + 1;
        let message = if tried == 0 {
            format!("所有模型均在 Cooldown，最早约 {wait}s 后恢复；本次请求未发送")
        } else {
            format!("所有可用模型均失败（尝试 {tried} 个模型）：{last_error}；最早约 {wait}s 后重试")
        };
        Err(Unavailable { retry_at, message, not_sent: tried == 0 }.into())
    }

    fn record(
        &self,
        config: &Config,
        index: usize,
        epoch: u64,
        failure: bool,
        reason: &str,
    ) -> bool {
        let (opened, failures, cooldown_seconds, applied, model) = {
            let mut nodes = self.nodes.lock().unwrap();
            let node = &mut nodes[index];
            let applied = epoch == node.epoch;
            let opened = node.record(epoch, failure, Instant::now());
            (
                opened,
                node.failures,
                match node.health {
                    Health::Cooldown(until) => until.saturating_duration_since(Instant::now()).as_secs().saturating_add(1),
                    Health::Healthy => 0,
                },
                applied,
                node.model.clone(),
            )
        };
        if let Some(trace) = &config.trace {
            trace.log("model_health",json!({"model":model,"counted_failure":failure,"consecutive_failures":failures,"applied":applied,"state":if cooldown_seconds>0 {"Cooldown"}else{"Healthy"},"cooldown_seconds":cooldown_seconds,"reason":reason}));
        }
        opened
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "17".parse().unwrap());
        assert_eq!(retry_delay(&headers), Some(Duration::from_secs(17)));
        let future = std::time::SystemTime::now() + Duration::from_secs(120);
        headers.insert(reqwest::header::RETRY_AFTER, httpdate::fmt_http_date(future).parse().unwrap());
        assert!((118..=120).contains(&retry_delay(&headers).unwrap().as_secs()));
        headers.insert(reqwest::header::RETRY_AFTER, "invalid".parse().unwrap());
        assert!(retry_delay(&headers).is_none());
    }

    #[test]
    fn cooldown_gate_only_considers_selected_models() {
        let mut config = Config::parse_from(["R", "--model", "primary", "--fallback-models", "backup"]);
        let pool = ModelPool::new(&config).unwrap();
        let until = Instant::now() + Duration::from_secs(60);
        pool.nodes.lock().unwrap()[0].health = Health::Cooldown(until);
        assert!(pool.ready_at(&config).is_none(), "healthy backup can still serve");
        config.fallback_models.clear();
        assert_eq!(pool.ready_at(&config), Some(until));
        let failure: anyhow::Error = Unavailable { not_sent: false, retry_at: until, message: "HTTP 429".into() }.into();
        assert_eq!(failure.context("generation failed").downcast_ref::<Unavailable>().unwrap().retry_at, until);
    }

    #[tokio::test]
    async fn http_429_tries_the_next_model() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut models = Vec::new();
            let (mut catalog, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            let read = catalog.read(&mut buf).await.unwrap();
            assert!(buf[..read].starts_with(b"GET /v1/models "));
            let data = r#"{"data":[{"id":"new-primary"},{"id":"new-backup"}]}"#;
            catalog.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len()).as_bytes()).await.unwrap();
            for status in [429, 200] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let (headers_end, content_length) = loop {
                    let mut buf = [0; 4096];
                    let count = socket.read(&mut buf).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buf[..count]);
                    if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..end]);
                        let length = headers.lines().find_map(|line| {
                            line.split_once(':').filter(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                        }).unwrap();
                        break (end + 4, length);
                    }
                };
                while request.len() < headers_end + content_length {
                    let mut buf = [0; 4096];
                    let count = socket.read(&mut buf).await.unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buf[..count]);
                }
                let body: Value = serde_json::from_slice(&request[headers_end..headers_end + content_length]).unwrap();
                models.push(body["model"].as_str().unwrap().to_owned());
                let response = format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            models
        });
        let mut config = Config::parse_from(["r-agent", "--base-url", &format!("http://{address}/v1"), "--model", "auto"]);
        config.discover_fallbacks = true;
        let config = crate::api::resolve_models(&config).await.unwrap();
        let pool = config.model_pool().unwrap();
        let mut statuses = Vec::new();
        let response = pool.request(&config, Some(&json!({"messages": []})), |status| { statuses.push(status); Ok(()) }).await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(server.await.unwrap(), ["new-primary", "new-backup"]);
        assert!(statuses.iter().any(|status| status.contains("模型切换：new-primary → new-backup（HTTP 429")));
    }

    fn node(epoch: u64) -> ModelState {
        ModelState {
            model: "DeepSeek-V4-Flash".into(),
            health: Health::Healthy,
            failures: 0,
            epoch,
        }
    }

    #[test]
    fn breaker_opens_after_three_consecutive_failures_then_recovers_after_cooldown() {
        let now = Instant::now();
        let mut state = node(0);
        assert!(state.available(now));
        assert!(!state.record(0, true, now));
        assert!(!state.record(0, true, now));
        assert!(state.record(0, true, now), "第 3 次连续失败应开启熔断");
        assert!(!state.available(now), "冷却期内不可用");
        let later = now + COOLDOWN + Duration::from_secs(1);
        assert!(state.available(later), "冷却结束自动恢复");
        assert_eq!(state.epoch, 2);
        // 恢复后成功清零，连续 3 次失败再次熔断。
        assert!(!state.record(2, true, later));
        assert!(!state.record(2, false, later));
        assert!(!state.record(2, true, later));
        assert!(!state.record(2, true, later));
        assert!(state.record(2, true, later));
    }

    #[test]
    fn stale_epoch_results_are_ignored() {
        let now = Instant::now();
        let mut state = node(5);
        assert!(!state.record(5, true, now));
        assert!(!state.record(5, true, now));
        assert_eq!(state.failures, 2);
        // 故障转移前起飞的旧请求：成功不重置计数，失败也不累计。
        assert!(!state.record(4, false, now));
        assert!(!state.record(4, true, now));
        assert_eq!(state.failures, 2);
        assert!(matches!(state.health, Health::Healthy));
        // 当前 epoch 的成功才重置。
        assert!(!state.record(5, false, now));
        assert_eq!(state.failures, 0);
    }
}
