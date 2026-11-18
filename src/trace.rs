//! Opt-in JSONL diagnostics. No HTTP authorization headers or environment dumps.
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

static NEXT_RUN: AtomicU64 = AtomicU64::new(1);
#[derive(Clone, Default)]
struct Scope {
    step: u64,
    request_id: Option<String>,
    tool_call_id: Option<String>,
}

#[derive(Clone)]
pub struct Trace {
    writer: Arc<Mutex<File>>,
    failure: Arc<Mutex<Option<String>>>,
    run_id: String,
    scope: Arc<Mutex<Scope>>,
    requests: Arc<AtomicU64>,
    started: std::time::Instant,
    include_content: bool,
    key: Option<String>,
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
        Ok(Self {
            writer: Arc::new(Mutex::new(file)),
            failure: Arc::new(Mutex::new(None)),
            run_id: format!(
                "{}-{}-{}",
                std::process::id(),
                now(),
                NEXT_RUN.fetch_add(1, Ordering::Relaxed)
            ),
            scope: Arc::new(Mutex::new(Scope::default())),
            requests: Arc::new(AtomicU64::new(0)),
            started: std::time::Instant::now(),
            include_content,
            key,
        })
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
        let row = json!({"v":2,"ts_ms":now(),"elapsed_ms":self.started.elapsed().as_millis(),"run_id":self.run_id,"step":scope.step,"step_id":format!("{}:s{}",self.run_id,scope.step),"request_id":scope.request_id,"tool_call_id":scope.tool_call_id,"event":event,"data":self.redact(data)});
        let result = (|| -> std::io::Result<()> {
            let mut writer = self.writer.lock().unwrap();
            let mut bytes = serde_json::to_vec(&row)?;
            bytes.push(b'\n');
            use std::os::fd::AsRawFd;
            let fd = writer.as_raw_fd();
            if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let result = writer.write_all(&bytes).and_then(|_| writer.flush());
            unsafe {
                libc::flock(fd, libc::LOCK_UN);
            }
            result?;
            writer.flush()
        })();
        if let Err(error) = result {
            *self.failure.lock().unwrap() = Some(error.to_string());
        }
    }
    pub fn check(&self) -> Result<()> {
        if let Some(error) = self.failure.lock().unwrap().as_ref() {
            anyhow::bail!("trace 写入失败：{error}");
        }
        Ok(())
    }
    /// Redact over the entire wire, including credentials split across network chunks.
    pub fn wire_hex(&self, wire: &[u8]) -> String {
        let mut bytes = wire.to_vec();
        if let Some(key) = self.key.as_ref().filter(|k| !k.is_empty()) {
            let pattern = regex::bytes::Regex::new(&regex::escape(key)).unwrap();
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
