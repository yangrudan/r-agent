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
#[derive(Clone)]
pub struct Trace {
    writer: Arc<Mutex<File>>,
    failure: Arc<Mutex<Option<String>>>,
    run_id: String,
    step: Arc<AtomicU64>,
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
            step: Arc::new(AtomicU64::new(0)),
            include_content,
            key,
        })
    }
    pub fn set_step(&self, step: u64) {
        self.step.store(step, Ordering::Relaxed);
    }
    pub fn content_enabled(&self) -> bool {
        self.include_content
    }
    pub fn log(&self, event: &str, data: Value) {
        let row = json!({"v":1,"ts_ms":now(),"run_id":self.run_id,"step":self.step.load(Ordering::Relaxed),"event":event,"data":self.redact(data)});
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
