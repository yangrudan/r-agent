//! JSONL diagnostics enabled by default for R runs. No HTTP authorization headers or environment dumps.
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::unix::{fs::{MetadataExt, OpenOptionsExt, PermissionsExt}, io::AsRawFd},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{channel, sync_channel, Sender, SyncSender},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

/// Start a new trace for one interactive/CLI launch. Later agent turns append to it.
pub fn reset_default_trace(workspace: &Path) -> Result<PathBuf> {
    let path = workspace.canonicalize()?.join("r-agent-trace.jsonl");
    if let Ok(metadata) = path.symlink_metadata() {
        if !metadata.is_file() || metadata.nlink() != 1 {
            anyhow::bail!("默认 trace 必须是独立的普通文件：{}", path.display());
        }
    }
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .with_context(|| format!("无法打开默认 trace：{}", path.display()))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        anyhow::bail!("默认 trace 必须是独立的普通文件：{}", path.display());
    }
    let fd = file.as_raw_fd();
    if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error()).context("锁定默认 trace 失败");
    }
    file.set_len(0)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.sync_all()?;
    Ok(path)
}

/// Export metadata and timing only. Detailed trace bodies and SSE bytes stay out of
/// the file that a user may open in a browser.
pub fn export_perfetto(input: &Path, output: &Path) -> Result<()> {
    let source = input.canonicalize().with_context(|| format!("无法读取 trace：{}", input.display()))?;
    let target = if output.exists() {
        output.canonicalize()?
    } else {
        output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).canonicalize()?
            .join(output.file_name().context("Perfetto 输出路径缺少文件名")?)
    };
    if source == target {
        anyhow::bail!("Perfetto 输出路径不能与 JSONL 输入相同");
    }
    if let Ok(metadata) = output.symlink_metadata() {
        if !metadata.is_file() || metadata.nlink() != 1 {
            anyhow::bail!("Perfetto 输出必须是独立的普通文件：{}", output.display());
        }
        let source_metadata = source.metadata()?;
        if metadata.dev() == source_metadata.dev() && metadata.ino() == source_metadata.ino() {
            anyhow::bail!("Perfetto 输出不能覆盖输入 trace");
        }
    }
    let source_file = File::open(&source)?;
    if unsafe { libc::flock(source_file.as_raw_fd(), libc::LOCK_SH) } != 0 {
        return Err(std::io::Error::last_os_error()).context("锁定 trace 读取失败");
    }
    let rows: Vec<Value> = BufReader::new(source_file)
        .lines()
        .enumerate()
        .map(|(index, line)| {
            serde_json::from_str::<Value>(&line?).with_context(|| format!("trace 第 {} 行不是 JSON", index + 1))
        })
        .collect::<Result<_>>()?;
    let origin = rows.iter().filter_map(|r| r["ts_ms"].as_u64()).min().unwrap_or(0);
    let mut runs = std::collections::HashMap::<String, usize>::new();
    let mut events = Vec::new();
    let mut lanes = std::collections::HashMap::<(usize,String),usize>::new();
    for row in &rows {
        let Some(run_id) = row["run_id"].as_str() else { continue };
        let run_id=row["workflow_id"].as_str().unwrap_or(run_id);
        let pid = if let Some(pid) = runs.get(run_id) { *pid } else {
            let pid = runs.len() + 1;
            runs.insert(run_id.to_owned(), pid);
            events.push(json!({"ph":"M","name":"process_name","pid":pid,"tid":0,"args":{"name":format!("r-agent run {pid}")}}));
            pid
        };
        let name = row["event"].as_str().unwrap_or("unknown");
        if name == "phase_start" || name == "sse_capture" { continue; }
        let Some(ts_ms) = row["ts_ms"].as_u64() else { continue };
        let ts = ts_ms.saturating_sub(origin) * 1000;
        let step = row["step"].as_u64().unwrap_or(0);
        let data = &row["data"];
        let tid = match name {
            "phase_end" => 1,
            "model_request" | "model_response" | "model_selected" | "response_headers" => 2,
            "parser_error" | "parser_decision" => 3,
            "approval_requested" | "approval_decision" | "approval_closed" | "tool_result" | "tool_output" => 4,
            name if name.starts_with("verification_") || name.starts_with("outputs_verification_") => 6,
            _ => 5,
        };
        let tid=if let Some(node)=row["node_id"].as_str() {
            let key=(pid,node.to_owned());let next=lanes.len()+1;
            let lane=*lanes.entry(key).or_insert(next);
            let tid=lane*10+tid;
            events.push(json!({"ph":"M","name":"thread_name","pid":pid,"tid":tid,"args":{"name":format!("{node} / lane {}",tid%10)}}));
            tid
        } else {tid};
        let args = json!({
            "workflow_id":row["workflow_id"],"node_id":row["node_id"],"attempt_id":row["attempt_id"],
            "span_id":row["span_id"],"parent_span_id":row["parent_span_id"],
            "step":step,
            "request_id":row["request_id"],
            "tool_call_id":row["tool_call_id"],
            "model":data["model"],
            "tool":data["tool"],
            "name":data["name"],
            "error":data["error"],
            "finish_reason":data["finish_reason"],
            "content_bytes":data["content_bytes"],
            "exit_code":data["exit_code"],
            "ok":data["ok"],
        });
        if name == "phase_end" {
            let duration = data["duration_ms"].as_u64().unwrap_or(0) * 1000;
            events.push(json!({"ph":"X","name":data["phase"],"cat":"phase","pid":pid,"tid":tid,"ts":ts.saturating_sub(duration),"dur":duration.max(1),"args":args}));
        } else {
            events.push(json!({"ph":"X","name":name,"cat":"event","pid":pid,"tid":tid,"ts":ts,"dur":1,"args":args}));
        }
    }
    let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW).open(output)?;
    serde_json::to_writer(&mut file, &json!({"traceEvents":events,"displayTimeUnit":"ms"}))?;
    file.write_all(b"\n")?;
    Ok(())
}

static NEXT_RUN: AtomicU64 = AtomicU64::new(1);
#[derive(Clone, Default)]
struct Scope {
    step: u64,
    request_id: Option<String>,
    tool_call_id: Option<String>,
}

enum Job {
    Write(Vec<u8>),
    Flush(SyncSender<()>),
}

/// 专用写线程：flock 与磁盘 I/O 不占用调用线程（含 tokio worker）。
struct Sink {
    tx: Mutex<Option<Sender<Job>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}
impl Drop for Sink {
    fn drop(&mut self) {
        // 取走 Sender 即关闭通道；写线程排空队列后退出，join 保证无丢失写入。
        self.tx.lock().unwrap().take();
        if let Some(handle) = self.thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
pub struct Trace {
    sink: Arc<Sink>,
    failure: Arc<Mutex<Option<String>>>,
    run_id: String,
    scope: Arc<Mutex<Scope>>,
    requests: Arc<AtomicU64>,
    started: std::time::Instant,
    workflow_id: Option<String>,
    node_id: Option<String>,
    attempt_id: Option<String>,
    root_parent: Option<String>,
    span_override: Option<(String, String)>,
    include_content: bool,
    key: Option<String>,
    key_pattern: Option<regex::bytes::Regex>,
}
impl Trace {
    pub fn open(path: &Path, include_content: bool, key: Option<String>) -> Result<Self> {
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .context("无法打开 trace 文件")?;
        if !file.metadata()?.is_file() {
            anyhow::bail!("trace 必须是普通文件");
        }
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        let failure = Arc::new(Mutex::new(None));
        let (tx, rx) = channel::<Job>();
        let writer_failure = Arc::clone(&failure);
        let thread = std::thread::Builder::new()
            .name("trace-writer".into())
            .spawn(move || {
                use std::os::fd::AsRawFd;
                let mut file = file;
                let fd = file.as_raw_fd();
                while let Ok(job) = rx.recv() {
                    let result = match job {
                        Job::Write(bytes) => (|| -> std::io::Result<()> {
                            if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
                                return Err(std::io::Error::last_os_error());
                            }
                            let result = file.write_all(&bytes).and_then(|_| file.flush());
                            unsafe {
                                libc::flock(fd, libc::LOCK_UN);
                            }
                            result
                        })(),
                        Job::Flush(ack) => {
                            let _ = ack.send(());
                            continue;
                        }
                    };
                    if let Err(error) = result {
                        *writer_failure.lock().unwrap() = Some(error.to_string());
                    }
                }
            })
            .context("启动 trace 写线程失败")?;
        Ok(Self {
            sink: Arc::new(Sink {
                tx: Mutex::new(Some(tx)),
                thread: Mutex::new(Some(thread)),
            }),
            failure,
            run_id: format!(
                "{}-{}-{}",
                std::process::id(),
                now(),
                NEXT_RUN.fetch_add(1, Ordering::Relaxed)
            ),
            scope: Arc::new(Mutex::new(Scope::default())),
            requests: Arc::new(AtomicU64::new(0)),
            started: std::time::Instant::now(),
            workflow_id: None, node_id: None, attempt_id: None, root_parent: None, span_override: None,
            include_content,
            key_pattern: key
                .as_deref()
                .filter(|k| !k.is_empty())
                .map(|k| regex::bytes::Regex::new(&regex::escape(k)).expect("转义后的字面量必然合法")),
            key,
        })
    }
    pub fn workflow(mut self) -> Self {
        self.workflow_id = Some(self.run_id.clone());
        self
    }
    /// Each worker owns its correlation scope; only the writer is shared.
    pub fn node_attempt(&self, node: &str, attempt: u8, key: Option<String>) -> Self {
        let mut child = self.clone();
        child.run_id = format!("{}:node:{node}:attempt:{attempt}", self.run_id);
        child.node_id = Some(node.into());
        child.attempt_id = Some(child.run_id.clone());
        child.root_parent = Some(self.run_id.clone());
        child.scope = Arc::new(Mutex::new(Scope::default()));
        child.requests = Arc::new(AtomicU64::new(0));
        child.started = std::time::Instant::now();
        child.key_pattern = key.as_deref().filter(|k| !k.is_empty()).map(|k| regex::bytes::Regex::new(&regex::escape(k)).expect("escaped key"));
        child.key = key;
        child
    }
    pub fn child_span(&self, name: &str) -> Self {
        let mut child=self.snapshot();
        let scope=self.scope.lock().unwrap();
        let parent=self.span_override.as_ref().map(|(id,_)|id.clone()).or_else(||scope.tool_call_id.clone()).or_else(||scope.request_id.clone()).unwrap_or_else(||self.run_id.clone());
        child.span_override=Some((format!("{}:{name}",self.run_id),parent));
        child
    }
    pub fn node_event(&self, node: &str, attempt: u8, event: &str, data: Value) {
        self.node_attempt(node, attempt, self.key.clone()).log(event, data);
    }
    pub fn value_event(&self, event: &str, mut metadata: Value, value: Value) {
        use sha2::{Digest, Sha256};
        metadata["value_digest"]=json!(format!("{:x}",Sha256::digest(value.to_string().as_bytes())));
        if self.content_enabled() { metadata["values"]=value; }
        self.log(event,metadata);
    }
    pub fn set_step(&self, step: u64) {
        *self.scope.lock().unwrap() = Scope {
            step,
            ..Scope::default()
        };
    }
    pub fn begin_request(&self) {
        let n = self.requests.fetch_add(1, Ordering::Relaxed) + 1;
        let mut scope = self.scope.lock().unwrap();
        scope.request_id = Some(format!("{}:s{}:r{n}", self.run_id, scope.step));
        scope.tool_call_id = None;
    }
    pub fn begin_tool(&self) {
        let mut scope = self.scope.lock().unwrap();
        scope.tool_call_id = Some(format!("{}:s{}:t1", self.run_id, scope.step));
    }
    /// Freeze correlation fields for spans that end after the next request starts.
    pub fn snapshot(&self) -> Self {
        let mut copy = self.clone();
        copy.scope = Arc::new(Mutex::new(self.scope.lock().unwrap().clone()));
        copy
    }
    pub fn content_enabled(&self) -> bool {
        self.include_content
    }
    pub fn log(&self, event: &str, data: Value) {
        let scope = self.scope.lock().unwrap().clone();
        let step_id = format!("{}:s{}", self.run_id, scope.step);
        let (span_id, parent_span_id) = if let Some(tool) = &scope.tool_call_id {
            (tool.clone(), scope.request_id.clone().or_else(|| Some(step_id.clone())))
        } else if let Some(request) = &scope.request_id {
            (request.clone(), Some(step_id.clone()))
        } else if scope.step > 0 { (step_id.clone(), Some(self.run_id.clone())) }
        else { (self.run_id.clone(), self.root_parent.clone()) };
        let (span_id,parent_span_id)=self.span_override.as_ref().map(|(id,parent)|(id.clone(),Some(parent.clone()))).unwrap_or((span_id,parent_span_id));
        let row = json!({"v":3,"ts_ms":now(),"elapsed_ms":self.started.elapsed().as_millis(),
            "workflow_id":self.workflow_id,"node_id":self.node_id,"attempt_id":self.attempt_id,
            "span_id":span_id,"parent_span_id":parent_span_id,
            "run_id":self.run_id,"step":scope.step,"step_id":step_id,"request_id":scope.request_id,
            "tool_call_id":scope.tool_call_id,"event":event,"data":self.redact(data)});
        let mut bytes = match serde_json::to_vec(&row) {
            Ok(bytes) => bytes,
            Err(error) => {
                *self.failure.lock().unwrap() = Some(error.to_string());
                return;
            }
        };
        bytes.push(b'\n');
        if self
            .sink
            .tx
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|tx| tx.send(Job::Write(bytes)).is_err())
        {
            *self.failure.lock().unwrap() = Some("trace 写线程已退出".into());
        }
    }
    /// 等待已提交的行全部落盘（写线程串行处理，收到 ack 即完成）。
    pub fn flush(&self) {
        let (ack, done) = sync_channel(1);
        if self
            .sink
            .tx
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|tx| tx.send(Job::Flush(ack)).is_ok())
        {
            let _ = done.recv();
        }
    }
    pub fn check(&self) -> Result<()> {
        self.flush();
        if let Some(error) = self.failure.lock().unwrap().as_ref() {
            anyhow::bail!("trace 写入失败：{error}");
        }
        Ok(())
    }
    /// Redact over the entire wire, including credentials split across network chunks.
    pub fn wire_hex(&self, wire: &[u8]) -> String {
        let mut bytes = wire.to_vec();
        if let Some(pattern) = &self.key_pattern {
            bytes = pattern.replace_all(&bytes, &b"[REDACTED]"[..]).into_owned();
        }
        static TOKENS: std::sync::LazyLock<regex::bytes::Regex> = std::sync::LazyLock::new(|| {
            regex::bytes::Regex::new(r"(?i)bearer\s+[A-Za-z0-9_.-]+|sk-[A-Za-z0-9_-]+").unwrap()
        });
        crate::replay::encode(&TOKENS.replace_all(&bytes, &b"[REDACTED]"[..]))
    }
    fn redact(&self, value: Value) -> Value {
        match value {
            Value::String(mut text) => {
                if let Some(key) = self.key.as_ref().filter(|k| !k.is_empty()) {
                    text = text.replace(key, "[REDACTED]");
                }
                static TOKENS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                    regex::Regex::new(r"(?i)bearer\s+[A-Za-z0-9_.-]+|sk-[A-Za-z0-9_-]+").unwrap()
                });
                json!(TOKENS.replace_all(&text, "[REDACTED]").into_owned())
            }
            Value::Array(items) => {
                Value::Array(items.into_iter().map(|v| self.redact(v)).collect())
            }
            Value::Object(items) => Value::Object(
                items
                    .into_iter()
                    .map(|(k, v)| {
                        let v = if matches!(
                            k.to_ascii_lowercase().as_str(),
                            "authorization" | "api_key" | "password" | "access_token" | "secret"
                        ) {
                            json!("[REDACTED]")
                        } else {
                            self.redact(v)
                        };
                        (k, v)
                    })
                    .collect(),
            ),
            other => other,
        }
    }
}
/// Terminal lifecycle event is emitted even when a future is cancelled or panics.
pub struct Lifecycle { trace: Option<Trace>, kind: &'static str, started: std::time::Instant, finished: bool }
impl Lifecycle {
    pub fn start(trace: Option<Trace>, kind: &'static str, data: Value) -> Self {
        if let Some(t)=&trace {t.log(&format!("{kind}_started"),data);}
        Self {trace,kind,started:std::time::Instant::now(),finished:false}
    }
    pub fn finish(&mut self, mut data: Value) {
        if self.finished{return;}
        self.finished=true;
        data["duration_ms"]=json!(self.started.elapsed().as_millis());
        if let Some(t)=&self.trace {t.log(&format!("{}_finished",self.kind),data);}
    }
}
impl Drop for Lifecycle {fn drop(&mut self){self.finish(json!({"status":"interrupted","reason":"scope_dropped"}));}}

fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn trace_lifecycle_closes_cancelled_scopes() {
        let dir=tempfile::tempdir().unwrap();let path=dir.path().join("trace.jsonl");let trace=Trace::open(&path,false,None).unwrap().workflow();
        {let _scope=Lifecycle::start(Some(trace.clone()),"planning",json!({}));}
        trace.check().unwrap();let rows:Vec<Value>=std::fs::read_to_string(path).unwrap().lines().map(|s|serde_json::from_str(s).unwrap()).collect();
        assert_eq!(rows[1]["event"],"planning_finished");assert_eq!(rows[1]["data"]["status"],"interrupted");
        println!("TRACE_LIFECYCLE: dropped planning closes as interrupted");
    }
    #[test]
    fn trace_hierarchy_isolates_parallel_nodes_and_attempts() {
        let dir=tempfile::tempdir().unwrap(); let path=dir.path().join("trace.jsonl");
        let root=Trace::open(&path,false,None).unwrap().workflow();
        let left=root.node_attempt("left",1,None); let right=root.node_attempt("right",2,None);
        left.set_step(3); left.begin_request(); let frozen=left.snapshot();
        right.set_step(7); right.begin_request(); right.begin_tool();
        frozen.log("model_response",json!({})); right.log("tool_result",json!({}));root.check().unwrap();
        let rows:Vec<Value>=std::fs::read_to_string(path).unwrap().lines().map(|s|serde_json::from_str(s).unwrap()).collect();
        assert_eq!(rows[0]["workflow_id"],rows[1]["workflow_id"]);
        assert_eq!(rows[0]["node_id"],"left");assert_eq!(rows[1]["node_id"],"right");
        assert_eq!(rows[0]["step"],3);assert_eq!(rows[1]["step"],7);
        assert_ne!(rows[0]["attempt_id"],rows[1]["attempt_id"]);
        assert_eq!(rows[1]["parent_span_id"],rows[1]["request_id"]);
    }
    #[test]
    fn default_trace_is_cleared_once_and_refuses_links() {
        use std::os::unix::{fs::{symlink, PermissionsExt}, fs::MetadataExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r-agent-trace.jsonl");
        std::fs::write(&path, "old run\n").unwrap();
        assert_eq!(reset_default_trace(dir.path()).unwrap(), path);
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::write(&path, "new run\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new run\n");
        std::fs::remove_file(&path).unwrap();
        let other = dir.path().join("other.jsonl");
        std::fs::write(&other, "keep").unwrap();
        symlink(&other, &path).unwrap();
        assert!(reset_default_trace(dir.path()).is_err());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep");
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&other, &path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().nlink(), 2);
        assert!(reset_default_trace(dir.path()).is_err());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep");
    }
    #[test]
    fn perfetto_export_keeps_phase_timing_without_conversation_body() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("trace.jsonl");
        let output = dir.path().join("perfetto.json");
        std::fs::write(&input, concat!(
            "{\"run_id\":\"r1\",\"ts_ms\":1000,\"step\":1,\"event\":\"model_request\",\"data\":{\"conversation\":\"PRIVATE_BODY\",\"model\":\"demo\"}}\n",
            "{\"run_id\":\"r1\",\"ts_ms\":1012,\"step\":1,\"event\":\"phase_end\",\"data\":{\"phase\":\"正在回复\",\"duration_ms\":10}}\n"
        )).unwrap();
        export_perfetto(&input, &output).unwrap();
        let text = std::fs::read_to_string(output).unwrap();
        assert!(!text.contains("PRIVATE_BODY"));
        let value: Value = serde_json::from_str(&text).unwrap();
        assert!(value["traceEvents"].as_array().unwrap().iter().any(|event| {
            event["name"] == "正在回复" && event["ph"] == "X" && event["dur"] == 10_000
        }));
        let alias = dir.path().join("sub");
        std::fs::create_dir(&alias).unwrap();
        assert!(export_perfetto(&input, &alias.join("../trace.jsonl")).is_err());
        let hardlink = dir.path().join("hardlink.jsonl");
        std::fs::hard_link(&input, &hardlink).unwrap();
        assert!(export_perfetto(&input, &hardlink).is_err());
        assert!(std::fs::read_to_string(&input).unwrap().contains("PRIVATE_BODY"));
    }
    #[test]
    fn scopes_and_phase_spans_keep_original_ids_and_wire_is_redacted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.jsonl");
        let trace = Trace::open(&path, true, Some("custom-key".into())).unwrap();
        trace.set_step(1);
        trace.begin_request();
        let mut clock = PhaseClock::default();
        assert!(clock.transition("等待模型响应头", Some(&trace)));
        assert!(!clock.transition("等待模型响应头", Some(&trace)));
        trace.begin_tool();
        trace.log("tool", json!({}));
        trace.set_step(2);
        trace.begin_request();
        clock.transition("正在思考", Some(&trace));
        clock.end("cancelled");
        trace.check().unwrap();
        let rows: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0]["request_id"], rows[2]["request_id"]);
        assert_eq!(rows[2]["step"], 1);
        assert_eq!(rows[3]["step"], 2);
        assert_ne!(rows[0]["request_id"], rows[3]["request_id"]);
        assert!(rows[1]["tool_call_id"].is_string());
        assert!(rows[3]["tool_call_id"].is_null());
        assert_eq!(rows[4]["data"]["reason"], "cancelled");
        let safe = trace.wire_hex(b"data: custom-key Bearer abc sk-secret\n\n");
        assert!(!safe.contains(&crate::replay::encode(b"custom-key")));
        assert!(!safe.contains(&crate::replay::encode(b"sk-secret")));
        assert!(safe.contains(&crate::replay::encode(b"[REDACTED]")));
    }
    #[test]
    fn private_jsonl_redacts_credentials_and_preserves_embedded_newlines() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.jsonl");
        let trace = Trace::open(&path, true, Some("custom-key-value".into())).unwrap();
        trace.set_step(3);
        trace.log("test",json!({"authorization":"Bearer abc","body":"line1\ncustom-key-value sk-12345","max_tokens":8192}));
        trace.check().unwrap();
        let output = std::fs::read_to_string(&path).unwrap();
        assert_eq!(output.lines().count(), 1);
        assert!(!output.contains("custom-key-value") && !output.contains("sk-12345"));
        let row: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(row["step"], 3);
        assert_eq!(row["data"]["max_tokens"], 8192);
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

/// Monotonic phase spans; cancellation still closes the last span on drop.
#[derive(Default)]
pub struct PhaseClock {
    current: Option<(&'static str, std::time::Instant, Option<Trace>)>,
}
impl PhaseClock {
    pub fn transition(&mut self, label: &'static str, trace: Option<&Trace>) -> bool {
        if self
            .current
            .as_ref()
            .is_some_and(|(old, _, _)| *old == label)
        {
            return false;
        }
        self.end("transition");
        let scope = trace.map(Trace::snapshot);
        if let Some(trace) = &scope {
            trace.log("phase_start", json!({"phase":label}));
        }
        self.current = Some((label, std::time::Instant::now(), scope));
        true
    }
    pub fn end(&mut self, reason: &str) {
        if let Some((label, started, Some(trace))) = self.current.take() {
            trace.log(
                "phase_end",
                json!({"phase":label,"duration_ms":started.elapsed().as_millis(),"reason":reason}),
            );
        }
    }
}
impl Drop for PhaseClock {
    fn drop(&mut self) {
        self.end("run_finished_or_interrupted");
    }
}
