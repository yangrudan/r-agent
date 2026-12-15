//! Workspace-local conversations. A checkpoint is written after each history update.
use crate::message::Message;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct DisplayTurn {
    #[serde(default)]
    pub status: Option<crate::task::Status>,
    pub prompt: String,
    pub model: String,
    pub content: String,
    pub reasoning: String,
    pub note: String,
    #[serde(default)]
    pub tool_output: String,
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

pub fn format_duration_ms(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds >= 3600 {
        format!("{}h {}m {}s", seconds / 3600, seconds / 60 % 60, seconds % 60)
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub version: u32,
    pub id: String,
    pub workspace: PathBuf,
    pub created_ms: u128,
    pub updated_ms: u128,
    pub history: Vec<Message>,
    #[serde(default)]
    pub task: TaskCheckpoint,
    #[serde(default)]
    pub turns: Vec<DisplayTurn>,
}

fn now_ms() -> Result<u128> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())
}
fn root(workspace: &Path) -> Result<PathBuf> {
    Ok(fs::canonicalize(workspace)
        .with_context(|| format!("工作区不存在：{}", workspace.display()))?
        .join(".r-agent/sessions"))
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Session {
    pub fn new(workspace: &Path) -> Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let workspace = fs::canonicalize(workspace)?;
        let created_ms = now_ms()?;
        let mut session = Self {
            version: 1,
            id: String::new(),
            workspace,
            created_ms,
            updated_ms: created_ms,
            history: Vec::new(),
            task: TaskCheckpoint::default(),
            turns: Vec::new(),
        };
        // Allocate distinct IDs even if several drafts exist before any is saved.
        for _ in 0..100 {
            let suffix = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            session.id = format!("{created_ms}-{}-{suffix}", std::process::id());
            if !session.path()?.exists() {
                return Ok(session);
            }
        }
        bail!("无法分配唯一会话 ID")
    }

    fn path(&self) -> Result<PathBuf> {
        Ok(root(&self.workspace)?.join(format!("{}.json", self.id)))
    }

    fn is_empty(&self) -> bool {
        self.history.is_empty() && self.turns.is_empty()
    }

    fn refresh_task(&mut self) {
        self.task = TaskCheckpoint::capture(&self.history);
        self.task.status = self.turns.last().and_then(|turn| turn.status);
    }

    pub fn save(&mut self) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        self.refresh_task();
        self.updated_ms = now_ms()?;
        let path = self.path()?;
        let dir = path.parent().unwrap();
        let metadata_dir = self.workspace.join(".r-agent");
        for candidate in [&metadata_dir, dir] {
            if candidate.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
                bail!("会话目录不能是符号链接：{}", candidate.display());
            }
        }
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let temp = dir.join(format!(".{}.{}.{}.tmp", self.id, std::process::id(), stamp));
        let result = (|| -> Result<()> {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&temp)?;
            serde_json::to_writer(&mut file, self)?;
            file.flush()?;
            file.sync_all()?;
            fs::rename(&temp, &path)?;
            fs::File::open(dir)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    pub fn load(workspace: &Path, id: &str) -> Result<Self> {
        if !valid_id(id) {
            bail!("无效的会话 ID")
        }
        let canonical = fs::canonicalize(workspace)?;
        let path = root(&canonical)?.join(format!("{id}.json"));
        if fs::metadata(&path)?.len() > 64 * 1024 * 1024 {
            bail!("会话文件过大")
        }
        let mut session: Self = serde_json::from_slice(
            &fs::read(&path).with_context(|| format!("读取会话失败：{}", path.display()))?,
        )?;
        if session.version != 1 || session.id != id || session.workspace != canonical {
            bail!("会话文件与当前工作区不匹配")
        }
        session.refresh_task();
        Ok(session)
    }

    pub fn list(workspace: &Path) -> Result<Vec<Self>> {
        let dir = root(workspace)?;
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut sessions = Vec::new();
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let Some(id) = entry
                .path()
                .file_stem()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
            else {
                continue;
            };
            if let Ok(session) = Self::load(workspace, &id) {
                if !session.is_empty() {
                    sessions.push(session);
                }
            }
        }
        sessions.sort_by(|a, b| {
            b.updated_ms
                .cmp(&a.updated_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(sessions)
    }

    pub fn latest(workspace: &Path) -> Result<Self> {
        Self::list(workspace)?
            .into_iter()
            .next()
            .context("当前工作区还没有可恢复的会话")
    }

    pub fn title(&self) -> String {
        self.turns
            .first()
            .map(|t| t.prompt.as_str())
            .or_else(|| {
                self.history.iter().find_map(|m| {
                    if let Message::User(s) = m {
                        Some(s.as_str())
                    } else {
                        None
                    }
                })
            })
            .unwrap_or("空会话")
            .chars()
            .take(70)
            .collect()
    }

    pub fn updated_label(&self) -> String {
        let seconds = (self.updated_ms / 1000) as libc::time_t;
        let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
        let mut output = [0u8; 17];
        unsafe {
            if libc::localtime_r(&seconds, local.as_mut_ptr()).is_null() { return self.updated_ms.to_string(); }
            if libc::strftime(output.as_mut_ptr().cast(), output.len(), c"%Y-%m-%d %H:%M".as_ptr(), &local.assume_init()) == 0 {
                return self.updated_ms.to_string();
            }
        }
        String::from_utf8_lossy(&output[..16]).into_owned()
    }
}

pub fn choose(workspace: &Path) -> Result<Session> {
    let sessions = Session::list(workspace)?;
    if sessions.is_empty() {
        bail!("当前工作区还没有可恢复的会话")
    }
    if !std::io::stdin().is_terminal() {
        bail!("--resume 未指定 ID 时需要交互终端；可用 --sessions 查看 ID")
    }
    eprintln!("选择会话（输入序号）：");
    for (i, s) in sessions.iter().take(20).enumerate() {
        eprintln!("{:>2}. {}  {}  {}", i + 1, s.updated_label(), s.id, s.title());
    }
    eprint!("> ");
    std::io::stderr().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let index: usize = input.trim().parse().context("请输入会话序号")?;
    sessions
        .get(index.saturating_sub(1))
        .filter(|_| index > 0 && index <= 20)
        .cloned()
        .context("会话序号不存在")
}

use std::io::IsTerminal;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::ToolOutcome;
    #[test]
    fn turn_duration_is_persisted_and_old_sessions_remain_readable() {
        let old: DisplayTurn = serde_json::from_str(r#"{"prompt":"old","model":"R","content":"","reasoning":"","note":""}"#).unwrap();
        assert_eq!(old.duration_ms, None);
        let turn = DisplayTurn { duration_ms: Some(65_432), ..old };
        let restored: DisplayTurn = serde_json::from_slice(&serde_json::to_vec(&turn).unwrap()).unwrap();
        assert_eq!(restored.duration_ms, Some(65_432));
        assert_eq!(format_duration_ms(65_432), "1m 5s");
    }
    #[test]
    fn persists_history_and_selects_latest() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = Session::new(dir.path()).unwrap();
        first.history = vec![
            Message::User("任务".into()),
            Message::tool_result("read_file", ToolOutcome::Failure("失败".into())),
        ];
        first.save().unwrap();
        let mut second = Session::new(dir.path()).unwrap();
        second.save().unwrap();
        assert!(!second.path().unwrap().exists());
        second.updated_ms = first.updated_ms + 1;
        fs::write(second.path().unwrap(), serde_json::to_vec(&second).unwrap()).unwrap();
        assert_eq!(Session::latest(dir.path()).unwrap().id, first.id);
        assert_eq!(Session::list(dir.path()).unwrap().len(), 1);
        assert_eq!(
            Session::load(dir.path(), &first.id).unwrap().history,
            first.history
        );
        assert!(Session::load(dir.path(), "../outside").is_err());
    }
}

// Indices into the same atomic history snapshot avoid duplicating tool payloads.
// Rebuild on load so older sessions and stale indices are equally safe.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct TaskCheckpoint {
    #[serde(default)]
    status: Option<crate::task::Status>,
    goal: Option<usize>,
    evidence: Vec<usize>,
    failures: usize,
    answered: bool,
}

impl TaskCheckpoint {
    fn capture(history: &[Message]) -> Self {
        let mut task = Self::default();
        for (i, message) in history.iter().enumerate() {
            match message {
                Message::User(_) => {
                    if !crate::agent::requires_explicit_final(&history[..=i])
                        && !crate::agent::clarification_reply(&history[..=i]) {
                        task = Self { goal: Some(i), ..Default::default() };
                    }
                    task.answered = false;
                }
                Message::ToolResult { outcome, .. } => {
                    task.answered = false;
                    match outcome {
                        crate::message::ToolOutcome::Success(_) => task.evidence.push(i),
                        crate::message::ToolOutcome::Failure(_) => task.failures += 1,
                    }
                }
                Message::Assistant(_) => task.answered = true,
                Message::System(_) => {}
            }
        }
        task
    }

    pub fn summary(&self) -> String {
        if self.goal.is_none() { return String::new(); }
        let state = match self.status {
            Some(crate::task::Status::Running) => "上次执行未结束",
            Some(status) => status.label(),
            None if self.answered => "已回复",
            None => "待回复",
        };
        format!(" · {state} · 工具成功 {} 次，失败 {} 次", self.evidence.len(), self.failures)
    }
}

#[test]
fn checkpoint_keeps_evidence_across_resume_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = Session::new(dir.path()).unwrap();
    session.history = vec![
        Message::User("写文档".into()),
        Message::tool_result("edit_file", crate::message::ToolOutcome::Success(serde_json::json!({}))),
        Message::User("继续".into()),
    ];
    session.save().unwrap();
    let loaded = Session::load(dir.path(), &session.id).unwrap();
    assert_eq!(loaded.task.goal, Some(0));
    assert_eq!(loaded.task.evidence, [1]);
    assert!(!loaded.task.answered);
    session.history.push(Message::User("新任务".into()));
    session.save().unwrap();
    assert!(session.task.evidence.is_empty());
}
