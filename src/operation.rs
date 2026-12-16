use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::{self, OpenOptions}, io::{BufRead, BufReader, Read, Seek, SeekFrom, Write}, os::unix::fs::OpenOptionsExt, path::{Path, PathBuf}};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub tool: String,
    pub target: String,
    pub state: String,
    pub detail: Option<String>,
    #[serde(default)] pub before: Option<String>,
    #[serde(default)] pub after: Option<String>,
    #[serde(default)] pub existed: bool,
    #[serde(default)] pub parent: Option<String>,
}

pub struct Journal { path: PathBuf }
impl Journal {
    pub fn open(root: &Path) -> Result<Self> {
        let dir = root.join(".r-agent");
        if dir.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) { bail!("运行时目录不能是符号链接"); }
        fs::create_dir_all(&dir)?;
        Ok(Self { path: dir.join("operations.jsonl") })
    }
    pub fn append(&self, entry: &Entry) -> Result<()> {
        let mut file = OpenOptions::new().create(true).truncate(false).read(true).write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&self.path)?;
        let lock = unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) };
        if lock != 0 { return Err(std::io::Error::last_os_error().into()); }
        // A crash may leave a torn final JSON row. It was never acknowledged; discard it.
        let length = file.metadata()?.len();
        if length > 0 {
            let mut tail = [0u8; 1];
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut tail)?;
            if tail[0] != b'\n' {
                let mut bytes = Vec::new();
                file.seek(SeekFrom::Start(0))?;
                file.read_to_end(&mut bytes)?;
                let keep = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                file.set_len(keep as u64)?;
            }
        }
        file.seek(SeekFrom::End(0))?;
        serde_json::to_writer(&mut file, entry)?;
        file.write_all(b"\n")?;
        file.sync_all().context("同步操作日志失败")
    }
    pub fn entries(&self) -> Result<BTreeMap<String, Entry>> {
        let file = match OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(error) => return Err(error.into()),
        };
        let lock = unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_SH) };
        if lock != 0 { return Err(std::io::Error::last_os_error().into()); }
        let mut current = BTreeMap::new();
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut number = 0;
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 { break; }
            number += 1;
            match serde_json::from_slice::<Entry>(&line) {
                Ok(entry) => { current.insert(entry.id.clone(), entry); }
                Err(_) if !line.ends_with(b"\n") => { eprintln!("操作日志末尾残行未完成：第 {number} 行"); break; }
                Err(error) => return Err(error).with_context(|| format!("操作日志第 {number} 行损坏，拒绝忽略")),
            }
        }
        Ok(current)
    }
    pub fn unresolved(&self) -> Result<Vec<Entry>> {
        Ok(self.entries()?.into_values().filter(|e| matches!(e.tool.as_str(), "write_file" | "edit_file" | "submit_review" | "document_export" | "execute_shell" | "mcp_call") && matches!(e.state.as_str(), "in_flight" | "unknown" | "compensating")).collect())
    }
    pub fn update(&self, id: &str, state: &str, detail: Option<String>) -> Result<Entry> {
        let mut entry = self.entries()?.remove(id).context("操作 ID 不存在")?;
        entry.state = state.into(); entry.detail = detail;
        self.append(&entry)?; Ok(entry)
    }
    pub fn reconcile_write(&self, id: &str, root: &Path) -> Result<Entry> {
        let entry = self.entries()?.remove(id).context("操作 ID 不存在")?;
        if !matches!(entry.tool.as_str(), "write_file" | "edit_file" | "submit_review") || !matches!(entry.state.as_str(), "in_flight" | "unknown" | "compensating") { bail!("操作状态不允许自动对账"); }
        let path = Path::new(&entry.target);
        let parent = path.parent().context("路径无父目录")?.canonicalize()?;
        if !parent.starts_with(root.canonicalize()?) || path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) { bail!("路径已变化，需人工对账"); }
        let current = match fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("无法读取文件，不能判定操作未应用"),
        };
        let expected = entry.after.as_ref().map(|s| s.as_bytes());
        let prior = entry.before.as_ref().map(|s| s.as_bytes());
        let state = if current.as_deref() == expected { "succeeded" }
            else if current.as_deref() == prior && entry.existed || current.is_none() && !entry.existed { "not_applied" }
            else { "unknown" };
        self.update(id, state, Some("按目标文件内容对账".into()))
    }
}

fn unchanged(sandbox: &crate::tools::Sandbox, entry: &Entry) -> bool {
    let path = Path::new(&entry.target);
    let Some(relative) = path.strip_prefix(&sandbox.root).ok().and_then(Path::to_str) else {
        return false;
    };
    sandbox.resolve(relative, true).is_ok_and(|resolved| resolved == path)
        && crate::verification::file_bytes(sandbox, relative).is_ok_and(|bytes|
            entry.after.as_ref().is_some_and(|after| after.as_bytes() == bytes))
}

pub async fn command(config: &crate::config::Config) -> Result<()> {
    let root = config.workspace.canonicalize()?;
    let journal = Journal::open(&root)?;
    if config.changes {
        let entries = journal.entries()?;
        let sandbox = crate::tools::Sandbox::new(config)?;
        for entry in entries.values().filter(|e| e.parent.is_none() && e.state == "succeeded"
            && matches!(e.tool.as_str(), "write_file" | "edit_file")) {
            let state = if entries.get(&format!("compensate:{}", entry.id))
                .is_some_and(|undo| undo.state == "succeeded") {
                "已撤销"
            } else if unchanged(&sandbox, entry) {
                "内容匹配"
            } else {
                "已变化或不可读"
            };
            println!("{}\t{}\t{}\t{:?}", entry.id, state,
                if entry.existed { "修改" } else { "创建" }, entry.target);
        }
        return Ok(());
    }
    if let Some(id) = &config.reconcile_operation {
        let entry = journal.reconcile_write(id, &root)?;
        println!("{} {} {}", entry.id, entry.tool, entry.state);
        return Ok(());
    }
    if !config.resolve_operation.is_empty() {
        let id = &config.resolve_operation[0];
        let state = &config.resolve_operation[1];
        if !matches!(state.as_str(), "succeeded" | "not_applied") { bail!("仅允许 succeeded 或 not_applied"); }
        let prior = journal.entries()?.remove(id).context("操作 ID 不存在")?;
        if !matches!(prior.state.as_str(), "unknown" | "in_flight") { bail!("仅允许处理未确认的操作"); }
        let entry = journal.update(id, state, Some("人工确认外部结果".into()))?;
        println!("{} {} {}", entry.id, entry.tool, entry.state);
        return Ok(());
    }
    if let Some(id) = &config.compensate_operation {
        let entry = journal.entries()?.remove(id).context("操作 ID 不存在")?;
        if !matches!(entry.tool.as_str(), "write_file" | "edit_file" | "submit_review") || entry.state != "succeeded" || entry.parent.is_some() { bail!("只支持补偿已确认成功的文件写入或编辑操作"); }
        let before = entry.before.as_ref();
        let after = entry.after.as_ref().context("缺少原操作内容")?;
        let path = Path::new(&entry.target);
        if !path.starts_with(&root) { bail!("路径超出工作区"); }
        let sandbox = crate::tools::Sandbox::new(config)?;
        if !unchanged(&sandbox, &entry) { bail!("文件已变化，拒绝补偿覆盖"); }
        let compensation_id = format!("compensate:{id}");
        let existing = journal.entries()?.remove(&compensation_id);
        if existing.as_ref().is_some_and(|e| e.state == "succeeded") { println!("{compensation_id} succeeded"); return Ok(()); }
        if existing.as_ref().is_some_and(|e| e.state == "unknown" || e.state == "in_flight") { bail!("补偿结果未知，先用 --reconcile-operation {compensation_id} 对账"); }
        let compensation = Entry { id: compensation_id.clone(), tool: "write_file".into(), target: entry.target.clone(), state: "in_flight".into(), detail: None, before: Some(after.clone()), after: before.cloned(), existed: true, parent: Some(id.clone()) };
        journal.append(&compensation)?;
        let result = if let Some(before) = before {
            let plan = crate::tools::Plan::Write { path: path.to_path_buf(), before: Some(after.as_bytes().to_vec()), content: before.clone(), preview: String::new() };
            crate::tools::execute(plan, &sandbox).await.map(|_| ())
        } else {
            let _lock = crate::tools::mutation_lock(&root).await?;
            crate::tools::compensate_created_file(&sandbox, path, after.as_bytes())
        };
        journal.append(&Entry { state: if result.is_ok() { "succeeded" } else { "unknown" }.into(), detail: result.as_ref().err().map(ToString::to_string), ..compensation })?;
        result?;
        println!("{compensation_id} succeeded");
        return Ok(());
    }
    for entry in journal.entries()?.into_values() { println!("{}\t{}\t{}\t{}", entry.id, entry.state, entry.tool, entry.target); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn complete_corrupt_row_is_not_silently_skipped() {
        let root = tempfile::tempdir().unwrap();
        let journal = Journal::open(root.path()).unwrap();
        fs::write(&journal.path, b"{broken}\n").unwrap();
        assert!(journal.entries().is_err());
        fs::write(&journal.path, b"{broken").unwrap();
        assert!(journal.entries().unwrap().is_empty());
    }
    #[test]
    fn recovers_atomic_write_and_torn_log() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let path = dir.path().join("example.txt");
        fs::write(&path, "before").unwrap();
        let entry = Entry { id: "run:step:1".into(), tool: "write_file".into(), target: path.display().to_string(), state: "in_flight".into(), detail: None, before: Some("before".into()), after: Some("after".into()), existed: true, parent: None };
        journal.append(&entry).unwrap();
        assert_eq!(journal.reconcile_write(&entry.id, dir.path()).unwrap().state, "not_applied");
        journal.append(&Entry { state: "in_flight".into(), ..entry.clone() }).unwrap();
        fs::write(&path, "after").unwrap();
        assert_eq!(journal.reconcile_write(&entry.id, dir.path()).unwrap().state, "succeeded");
        let mut file = OpenOptions::new().append(true).open(&journal.path).unwrap();
        file.write_all(b"{broken").unwrap();
        journal.append(&Entry { id: "next".into(), ..entry }).unwrap();
        assert!(journal.entries().unwrap().contains_key("next"));
    }
    #[test]
    fn edit_file_can_be_reconciled_after_interruption() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let path = dir.path().join("page.html");
        fs::write(&path, "updated").unwrap();
        let entry = Entry { id: "edit:1".into(), tool: "edit_file".into(), target: path.display().to_string(), state: "unknown".into(), detail: None, before: Some("original".into()), after: Some("updated".into()), existed: true, parent: None };
        journal.append(&entry).unwrap();
        assert_eq!(journal.unresolved().unwrap().len(), 1);
        assert_eq!(journal.reconcile_write(&entry.id, dir.path()).unwrap().state, "succeeded");
        assert!(journal.unresolved().unwrap().is_empty());
    }
}

#[tokio::test]
async fn undo_protects_user_changes_and_restores_matching_content() {
    use clap::Parser;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("doc");
    let config = crate::config::Config::parse_from(["R", "--workspace", dir.path().to_str().unwrap(), "--undo", "1"]);
    let journal = Journal::open(dir.path()).unwrap();
    journal.append(&Entry { id: "1".into(), tool: "edit_file".into(),
        target: path.display().to_string(), state: "succeeded".into(), detail: None,
        before: Some("before".into()), after: Some("after".into()), existed: true, parent: None }).unwrap();
    fs::write(&path, "user").unwrap();
    assert!(command(&config).await.is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "user");
    fs::write(&path, "after").unwrap();
    command(&config).await.unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "before");
    assert_eq!(journal.entries().unwrap()["compensate:1"].state, "succeeded");
}
