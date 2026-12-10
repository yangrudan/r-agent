use super::{analysis, ImportEntry, Kind};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const MAX_MATERIALS: usize = 100_000;
const MAX_FILE: u64 = 16 * 1024 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Material {
    pub id: String,
    pub sha256: String,
    pub bytes: u64,
    pub source: String,
    pub batch: String,
    pub kind: Kind,
    pub rank: Option<u32>,
    pub host: Option<String>,
    pub captured_at: Option<String>,
    pub group: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Evidence {
    pub id: String,
    pub material: String,
    pub line: usize,
    pub category: String,
    pub text: String,
    #[serde(default)]
    pub timestamp_text: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Scan {
    pub material: String,
    pub bytes: u64,
    pub lines: usize,
    pub complete: bool,
    pub error: Option<String>,
    pub stack_signature: Option<String>,
    #[serde(default)]
    pub flamegraph_functions: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hypothesis {
    pub cause: String,
    pub supports: Vec<String>,
    pub counters: Vec<String>,
    pub missing: Vec<String>,
    pub next_check: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolRun {
    pub name: String,
    pub started_at: u128,
    pub status: String,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Case {
    pub schema_version: u32,
    pub id: String,
    pub job: String,
    pub run: String,
    pub symptom: String,
    pub window: Option<String>,
    pub expected_ranks: Option<u32>,
    pub revision: u64,
    pub status: String,
    pub materials: Vec<Material>,
    pub evidence: Vec<Evidence>,
    pub scans: Vec<Scan>,
    #[serde(default)]
    pub flamegraphs: Vec<crate::diagnose::analysis::FlameFunction>,
    pub hypotheses: Vec<Hypothesis>,
    #[serde(default)]
    pub superseded_hypotheses: Vec<Hypothesis>,
    pub next_checks: Vec<String>,
    pub tool_runs: Vec<ToolRun>,
    pub last_error: Option<String>,
}

pub fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}
pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn name(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 100
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    {
        bail!("无效的案件或材料标识");
    }
    Ok(())
}
fn directory(path: &Path) -> Result<()> {
    if path.exists() || fs::symlink_metadata(path).is_ok() {
        let meta = fs::symlink_metadata(path)?;
        if !meta.is_dir() || meta.file_type().is_symlink() {
            bail!("存储目录不能是链接：{}", path.display());
        }
    } else {
        fs::create_dir(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
pub fn root(workspace: &Path) -> Result<PathBuf> {
    let workspace = workspace.canonicalize()?;
    let private = workspace.join(".r-agent");
    directory(&private)?;
    let root = private.join("diagnoses");
    directory(&root)?;
    Ok(root)
}
pub fn open_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        bail!("只支持普通文件：{}", path.display());
    }
    Ok(file)
}
pub fn read_small(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    open_file(path)?.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        bail!("文件超过读取上限：{}", path.display());
    }
    Ok(data)
}
pub fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("文件缺少父目录")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}
pub fn create(
    root: &Path,
    job: String,
    run: String,
    symptom: String,
    window: Option<String>,
    expected_ranks: Option<u32>,
) -> Result<Case> {
    if [&job, &run, &symptom]
        .iter()
        .any(|s| s.trim().is_empty() || s.len() > 8192)
    {
        bail!("job/run/symptom 必须非空且不超过 8192 字节");
    }
    let id = format!("hang-{}-{}", now(), std::process::id());
    let dir = root.join(&id);
    fs::create_dir(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    directory(&dir.join("blobs"))?;
    directory(&dir.join("history"))?;
    let case = Case {
        schema_version: 1,
        id,
        job,
        run,
        symptom,
        window,
        expected_ranks,
        revision: 0,
        status: "awaiting_materials".into(),
        materials: vec![],
        evidence: vec![],
        scans: vec![],
        flamegraphs: vec![],
        hypotheses: vec![],
        superseded_hypotheses: vec![],
        next_checks: vec![],
        tool_runs: vec![],
        last_error: None,
    };
    atomic(&dir.join("case.json"), &serde_json::to_vec_pretty(&case)?)?;
    atomic(&dir.join("report.md"), analysis::markdown(&case).as_bytes())?;
    Ok(case)
}
pub fn list(root: &Path) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            ids.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    ids.sort();
    Ok(ids)
}

pub struct Store {
    pub dir: PathBuf,
    pub case: Case,
    _lock: File,
}
impl Drop for Store {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.dir.join("lock"));
    }
}
impl Store {
    pub fn open(root: &Path, id: &str) -> Result<Self> {
        name(id)?;
        let dir = root.join(id);
        if !dir.exists() {
            bail!("案件不存在：{id}");
        }
        directory(&dir)?;
        directory(&dir.join("blobs"))?;
        directory(&dir.join("history"))?;
        let mut lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join("lock"))
            .context("案件正在使用，或上次异常退出遗留 lock；确认无进程使用后再移除该案件 lock")?;
        writeln!(lock, "{}", std::process::id())?;
        let load = (|| -> Result<Case> {
            let case: Case =
                serde_json::from_slice(&read_small(&dir.join("case.json"), 128 * 1024 * 1024)?)?;
            if case.schema_version != 1 || case.id != id {
                bail!("案件版本或 ID 不匹配");
            }
            for m in &case.materials {
                name(&m.id)?;
                validate_hash(&m.sha256)?;
            }
            Ok(case)
        })();
        match load {
            Ok(case) => Ok(Self {
                dir,
                case,
                _lock: lock,
            }),
            Err(error) => {
                let _ = fs::remove_file(dir.join("lock"));
                Err(error)
            }
        }
    }
    pub fn report_path(&self) -> PathBuf {
        self.dir.join("report.md")
    }
    pub fn save(&mut self) -> Result<()> {
        self.case.revision += 1;
        let bytes = serde_json::to_vec_pretty(&self.case)?;
        atomic(
            &self
                .dir
                .join("history")
                .join(format!("{:08}.json", self.case.revision)),
            &bytes,
        )?;
        atomic(&self.dir.join("case.json"), &bytes)?;
        atomic(
            &self.report_path(),
            analysis::markdown(&self.case).as_bytes(),
        )?;
        Ok(())
    }
    pub fn blob(&self, material: &Material) -> Result<PathBuf> {
        validate_hash(&material.sha256)?;
        Ok(self.dir.join("blobs").join(&material.sha256))
    }
    pub fn material(&self, id: &str) -> Result<&Material> {
        self.case
            .materials
            .iter()
            .find(|m| m.id == id)
            .context("未知材料 ID")
    }
    pub fn import(&mut self, run: &str, batch: &str, entries: Vec<ImportEntry>) -> Result<usize> {
        if run != self.case.run {
            bail!("运行批次不匹配，禁止合并不同训练运行");
        }
        if batch.trim().is_empty() || batch.len() > 256 {
            bail!("batch 必须非空且不超过 256 字节");
        }
        let mut files = Vec::new();
        for entry in entries {
            expand(entry, &mut files, 0)?;
        }
        let mut additions = Vec::new();
        let mut known: std::collections::HashSet<_> =
            self.case.materials.iter().map(|m| m.id.clone()).collect();
        for entry in files {
            if let (Some(rank), Some(expected)) = (entry.rank, self.case.expected_ranks) {
                if rank >= expected {
                    bail!("rank {rank} 超出 expected_ranks {expected}");
                }
            }
            let path = entry.path.canonicalize()?;
            if path.starts_with(self.dir.parent().context("案件父目录缺失")?) {
                bail!("不能把案件存储作为导入源");
            }
            let source = path.to_string_lossy().into_owned();
            let mut input = open_file(&path)?;
            if input.metadata()?.len() > MAX_FILE {
                bail!("单份材料不能超过 16 GiB");
            }
            let mut temp = tempfile::NamedTempFile::new_in(self.dir.join("blobs"))?;
            let (mut hash, mut bytes, mut buf) = (Sha256::new(), 0u64, [0u8; 64 * 1024]);
            loop {
                let n = input.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                bytes += n as u64;
                if bytes > MAX_FILE {
                    bail!("单份材料不能超过 16 GiB");
                }
                hash.update(&buf[..n]);
                temp.write_all(&buf[..n])?;
            }
            let sha256 = format!("{:x}", hash.finalize());
            let identity = serde_json::to_vec(&(
                source.as_str(),
                &sha256,
                batch,
                entry.kind,
                entry.rank,
                &entry.host,
                &entry.captured_at,
                &entry.group,
            ))?;
            let id = format!("m-{}", &digest(&identity)[..24]);
            let is_new = known.insert(id.clone());
            if known.len() > MAX_MATERIALS {
                bail!("案件最多 {MAX_MATERIALS} 份材料");
            }
            let blob = self.dir.join("blobs").join(&sha256);
            temp.as_file().sync_all()?;
            // Atomic replacement also repairs an existing damaged blob without following links.
            temp.persist(&blob).map_err(|e| e.error)?;
            if !is_new {
                continue;
            }
            additions.push(Material {
                id,
                sha256,
                bytes,
                source,
                batch: batch.into(),
                kind: entry.kind,
                rank: entry.rank,
                host: entry.host,
                captured_at: entry.captured_at,
                group: entry.group,
            });
        }
        let count = additions.len();
        if count > 0 {
            self.case.materials.extend(additions);
            self.case.evidence.clear();
            self.case.scans.clear();
            if !self.case.hypotheses.is_empty() {
                self.case.superseded_hypotheses = std::mem::take(&mut self.case.hypotheses);
            }
            self.case.next_checks.clear();
            self.case.last_error = None;
            self.case.status = "needs_analysis".into();
            self.save()?;
        }
        Ok(count)
    }
}
fn validate_hash(hash: &str) -> Result<()> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("非法材料摘要");
    }
    Ok(())
}
fn expand(entry: ImportEntry, files: &mut Vec<ImportEntry>, depth: usize) -> Result<()> {
    if depth > 32 || files.len() >= MAX_MATERIALS {
        bail!("材料目录过深或文件过多");
    }
    let meta = fs::symlink_metadata(&entry.path)?;
    if meta.file_type().is_symlink() {
        bail!("导入不跟随符号链接：{}", entry.path.display());
    }
    if meta.is_file() {
        files.push(entry);
    } else if meta.is_dir() {
        let mut children = fs::read_dir(&entry.path)?.collect::<std::io::Result<Vec<_>>>()?;
        children.sort_by_key(|c| c.file_name());
        for child in children {
            let mut next = entry.clone();
            next.path = child.path();
            expand(next, files, depth + 1)?;
        }
    } else {
        bail!("不支持设备、管道等特殊材料");
    }
    Ok(())
}
