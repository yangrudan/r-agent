mod http;
pub(crate) mod shell;

use crate::{config::Config, parser::ToolCall};
use crate::skills::{self, Skill};
use anyhow::{bail, Context, Result};
use http::{allowed_http_url, basic_http_url, http_get, http_get_limited, safe_ip, validate_host_pattern};
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{json, Value};
use shell::shell;
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
};

/// Display-only deltas. These never replace the authoritative final tool result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream { Stdout, Stderr }
impl OutputStream {
    pub fn label(self) -> &'static str { match self { Self::Stdout => "stdout", Self::Stderr => "stderr" } }
}
#[derive(Debug, Clone)]
pub struct OutputChunk { pub stream: OutputStream, pub text: String }

/// Bound per-turn display history independently from final stdout/stderr capture.
pub fn append_output(buffer: &mut String, tool: &str, chunk: &OutputChunk) {
    const LIMIT: usize = 128 * 1024;
    if buffer.len() >= LIMIT {
        if buffer.len() == LIMIT { buffer.push_str("\n[工具显示日志达到128 KiB上限，后续不再显示]\n"); }
        return;
    }
    let text: String = chunk.text.replace('\r', "\n").chars().filter(|c| *c == '\n' || *c == '\t' || !c.is_control()).collect();
    let entry = format!("[{tool} {}]\n{text}", chunk.stream.label());
    let available = LIMIT - buffer.len();
    if entry.len() <= available { buffer.push_str(&entry); }
    else {
        let mut end = available;
        while !entry.is_char_boundary(end) { end -= 1; }
        buffer.push_str(&entry[..end]);
        buffer.push_str("\n[工具显示日志达到128 KiB上限，后续不再显示]\n");
    }
}

pub const OUTPUT_LIMIT: usize = 32 * 1024;
const FILE_LIMIT: u64 = 256 * 1024;

#[derive(PartialEq, Eq, Hash)]
struct ReadKey {
    path: PathBuf,
    range: (usize, usize),
    stamp: (u64, u64, u64, i64, i64, i64, i64),
}

impl ReadKey {
    fn new(path: &Path, range: (usize, usize), file: &File) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let m = file.metadata()?;
        Ok(Self { path: path.into(), range, stamp: (m.dev(), m.ino(), m.len(),
            m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()) })
    }
}

#[derive(Clone)]
pub struct Sandbox {
    reads: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<ReadKey, Value>>>,
    pub root: PathBuf,
    pub http_hosts: Vec<String>,
    pub web_search: Option<reqwest::Url>,
    read_roots: Vec<PathBuf>,
    explicit_files: Vec<PathBuf>,
    explicit_dirs: Vec<PathBuf>,
    pub skills: Vec<Skill>,
    pub active_skill: Option<(String, String)>,
    pub mcp: crate::mcp::Client,
    root_dir: std::sync::Arc<File>,
    verification_checks: Vec<crate::verification::Check>,
    search_excluded: Vec<PathBuf>,
    pub review: Option<crate::review::Contract>,
}

impl Sandbox {
    pub fn new(config: &Config) -> Result<Self> {
        let root = config.workspace.canonicalize().context("工作目录不存在")?;
        if !root.is_dir() {
            bail!("workspace 必须是目录");
        }
        let mut read_roots = config
            .read_root
            .iter()
            .map(|p| p.canonicalize())
            .collect::<std::io::Result<Vec<_>>>()?;
        let skills = skills::discover(&root)?;
        read_roots.extend(skills.iter().map(|s| s.dir.clone()));
        let root_dir = std::sync::Arc::new(File::open(&root)?);
        for host in &config.http_allow_host {
            validate_host_pattern(host)?;
        }
        // 规范化 SearXNG 基地址：仅保留 scheme/host/port，路径固定为 /search，
        // 查询串由 prepare 在服务端拼接（模型只提供 query）。
        let web_search = match config.web_search.as_deref().map(basic_http_url).transpose() {
            Ok(Some(mut url)) => {
                url.set_query(None);
                url.set_fragment(None);
                url.path_segments_mut()
                    .map_err(|_| anyhow::anyhow!("--web-search URL 无法作为基地址"))?
                    .pop_if_empty()
                    .push("search");
                Some(url)
            }
            Ok(None) => None,
            Err(error) => return Err(error).context("--web-search 无效"),
        };
        let mut search_excluded = vec![root.join("r-agent-trace.jsonl"), root.join("r-agent-perfetto.json")];
        if let Some(trace) = &config.trace_file {
            let absolute = if trace.is_absolute() { trace.clone() } else { std::env::current_dir()?.join(trace) };
            search_excluded.push(absolute.canonicalize().unwrap_or(absolute));
        }
        Ok(Self {
            reads: Default::default(),
            search_excluded,
            review: config.review.clone(),
            root,
            http_hosts: config.http_allow_host.clone(),
            web_search,
            root_dir,
            verification_checks: config.node_checks.clone(),
            read_roots,
            explicit_files: Vec::new(),
            explicit_dirs: Vec::new(),
            skills,
            active_skill: None,
            mcp: crate::mcp::Client::default(),
        })
    }
    pub fn activate_skill(&mut self, name: &str, args: &str) -> Result<()> {
        let skill = self.skills.iter().find(|s| s.name == name)
            .with_context(|| format!("未安装技能 {name}；用 R --skills 查看"))?;
        self.active_skill = Some((name.to_owned(), skills::render_instructions(&skills::instructions(skill)?, args)));
        Ok(())
    }
    pub fn grant_prompt(&mut self, input: &str) {
        for p in crate::files::mentioned_paths(input) {
            let p = if p.is_absolute() {
                p
            } else {
                self.root.join(p)
            };
            if let Ok(p) = p.canonicalize() {
                if p.is_file() && !self.explicit_files.contains(&p) {
                    self.explicit_files.push(p);
                } else if p.is_dir() && !self.explicit_dirs.contains(&p) {
                    self.explicit_dirs.push(p);
                }
            }
        }
    }
    pub(crate) fn resolve(&self, path: &str, writing: bool) -> Result<PathBuf> {
        let physical_artifact = self.review.as_ref().and_then(|review| {
            let candidate = PathBuf::from(path);
            (candidate.is_absolute() && candidate.parent() == Some(review.artifact_dir.as_path())
                && review.artifact_path(&review.report).as_ref() == Some(&candidate))
                .then_some(candidate)
        });
        if let Some(mapped) = physical_artifact.or_else(|| self.review.as_ref().and_then(|review| review.artifact_path(path))) {
            if writing {
                if fs::symlink_metadata(&mapped).is_ok_and(|m| m.file_type().is_symlink()) { bail!("禁止写入符号链接"); }
                return Ok(mapped);
            }
            return mapped.canonicalize().with_context(|| format!("找不到 {}", mapped.display()));
        }
        let path = PathBuf::from(crate::files::expand_home(path));
        let path = if path.is_absolute() {
            path
        } else {
            self.root.join(path)
        };
        let resolved = if writing {
            let parent_path = path.parent().context("路径没有父目录")?;
            let parent = parent_path.canonicalize().with_context(|| format!(
                "写入父目录不存在或不可访问：{}；先创建目录，再重试原路径",
                parent_path.display()
            ))?;
            let file = path.file_name().context("文件名无效")?;
            let target = parent.join(file);
            if fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
                bail!("禁止写入符号链接");
            }
            target
        } else {
            path.canonicalize()
                .with_context(|| format!("找不到 {}", path.display()))?
        };
        let allowed = resolved.starts_with(&self.root)
            || (!writing
                && (self.read_roots.iter().any(|r| resolved.starts_with(r))
                    || self.explicit_files.contains(&resolved)
                    || self.explicit_dirs.iter().any(|r| resolved.starts_with(r))));
        if !allowed {
            bail!(
                "路径超出允许范围：{}。只读范围可用 --read-root 增加；写入仅限 workspace",
                resolved.display()
            );
        }
        if [".git", ".r-agent"].iter().any(|name| resolved.starts_with(self.root.join(name))) {
            bail!("禁止通过工具直接访问工作区 .git 或 .r-agent 元数据");
        }
        Ok(resolved)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    #[serde(default = "one")]
    start_line: usize,
    #[serde(default)]
    end_line: Option<usize>,
}
fn one() -> usize {
    1
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DirArgs {
    #[serde(default = "dot")]
    path: String,
}
fn dot() -> String {
    ".".into()
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    #[serde(default = "dot")]
    path: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: String,
    old_text: String,
    new_text: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShellArgs {
    command: String,
    #[serde(default = "default_shell_timeout")]
    timeout_secs: u64,
}

fn default_shell_timeout() -> u64 { 300 }

fn validate_shell_timeout(seconds: u64) -> Result<()> {
    if !(1..=1800).contains(&seconds) { bail!("Shell 超时必须在 1 到 1800 秒之间"); }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpArgs {
    url: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
}

#[derive(Debug)]
pub enum Plan {
    Read(Value),
    Mcp { call: crate::mcp::Call, preview: String },
    Http {
        url: reqwest::Url,
        addresses: Vec<std::net::SocketAddr>,
        allowed_hosts: Vec<String>,
        preview: String,
    },
    Write {
        path: PathBuf,
        before: Option<Vec<u8>>,
        content: String,
        preview: String,
    },
    Shell {
        root: PathBuf,
        command: String,
        timeout_secs: u64,
        preview: String,
    },
    /// 只读、免审批：preview 为 None 即落入自动执行路径。
    WebSearch {
        query: String,
        url: reqwest::Url,
        addresses: Vec<std::net::SocketAddr>,
    },
}
impl Plan {
    pub fn preview(&self) -> Option<&str> {
        match self {
            Self::Read(_) | Self::WebSearch { .. } => None,
            Self::Write { preview, .. }
            | Self::Mcp { preview, .. }
            | Self::Shell { preview, .. }
            | Self::Http { preview, .. } => Some(preview),
        }
    }
    pub fn approval_target(&self) -> String {
        match self {
            Self::Write { path, .. } => path.display().to_string(),
            Self::Mcp { call, .. } => call.target(),
            Self::Shell { root, .. } => format!("工作目录 {}", root.display()),
            Self::Http { url, .. } => url.to_string(),
            Self::Read(_) | Self::WebSearch { .. } => String::new(),
        }
    }
    pub fn is_shell(&self) -> bool {
        matches!(self, Self::Shell { .. })
    }
}

pub fn validate(call: &ToolCall) -> Result<()> {
    match call.name.as_str() {
        "document_outline" | "document_section" | "document_export" => crate::document::validate(call)?,

        "submit_review" => {
            crate::review::submission(&call.arguments)?;
        }
        "mcp_call" => {
            let _: crate::mcp::Call = serde_json::from_value(call.arguments.clone())?;
        }
        "read_file" => {
            let _: ReadArgs = serde_json::from_value(call.arguments.clone())?;
        }
        "list_dir" => {
            let _: DirArgs = serde_json::from_value(call.arguments.clone())?;
        }
        "grep_search" => {
            let _: GrepArgs = serde_json::from_value(call.arguments.clone())?;
        }
        "write_file" => {
            let args: WriteArgs = serde_json::from_value(call.arguments.clone())?;
            reject_placeholder_write(&args.content)?;
        }
        "edit_file" => {
            let args: EditArgs = serde_json::from_value(call.arguments.clone())?;
            if args.old_text.is_empty() { bail!("edit_file.old_text 不能为空"); }
            reject_placeholder_write(&args.new_text)?;
        }
        "http_get" => {
            let args: HttpArgs = serde_json::from_value(call.arguments.clone())?;
            basic_http_url(&args.url)?;
        }
        "execute_shell" => {
            let args: ShellArgs = serde_json::from_value(call.arguments.clone())?;
            reject_blocked_shell_commands(&args.command)?;
            validate_shell_timeout(args.timeout_secs)?;
        }
        "web_search" => {
            let args: SearchArgs = serde_json::from_value(call.arguments.clone())?;
            validate_search_query(&args.query)?;
        }
        _ => bail!("未知工具 {}", call.name),
    }
    Ok(())
}

fn validate_search_query(query: &str) -> Result<()> {
    let query = query.trim();
    if query.is_empty() {
        bail!("web_search 查询不能为空");
    }
    if query.chars().count() > 500 {
        bail!("web_search 查询过长（最多 500 字符）");
    }
    Ok(())
}

fn reject_placeholder_write(content: &str) -> Result<()> {
    if ["完整文件等确认后写入", "省略，完整文件", "HTML prepared"]
        .iter().any(|marker| content.contains(marker)) {
        bail!("write_file 内容仍是占位稿；请提交完整文件内容，不能把占位稿作为完成结果");
    }
    Ok(())
}

pub fn prepare(sandbox: &Sandbox, call: &ToolCall) -> Result<Plan> {
    if let Some(review) = &sandbox.review {
        crate::review::authorize(review, sandbox, call)?;
    }
    match call.name.as_str() {
        "submit_review"=>{
            let review=sandbox.review.as_ref().context("submit_review仅在/review节点可用")?;
            let arguments=crate::review::normalize_submission_paths(review, &call.arguments)?;
            let content=crate::review::submission(&arguments)?;
            prepare(sandbox,&ToolCall{kind:"tool_call".into(),name:"write_file".into(),arguments:json!({"path":review.report,"content":content})})
        }
        "mcp_call" => {
            let args = serde_json::from_value::<crate::mcp::Call>(call.arguments.clone())?;
            sandbox.mcp.validate(&args)?;
            Ok(Plan::Mcp { call: args, preview: serde_json::to_string_pretty(&call.arguments)? })
        }
        "http_get" => {
            let args: HttpArgs = serde_json::from_value(call.arguments.clone())?;
            let url = allowed_http_url(&args.url, &sandbox.http_hosts)?;
            Ok(Plan::Http {
                url,
                addresses: Vec::new(),
                allowed_hosts: sandbox.http_hosts.clone(),
                preview: String::new(),
            })
        }
        "web_search" => {
            let args: SearchArgs = serde_json::from_value(call.arguments.clone())?;
            let query = args.query.trim().to_owned();
            validate_search_query(&query)?;
            let template = sandbox
                .web_search
                .as_ref()
                .context("web_search 未配置：启动时加 --web-search http://host:port")?;
            let mut url = template.clone();
            url.query_pairs_mut()
                .append_pair("q", &query)
                .append_pair("format", "json");
            Ok(Plan::WebSearch {
                query,
                url,
                addresses: Vec::new(),
            })
        }
        "read_file" => {
            let args: ReadArgs = serde_json::from_value(call.arguments.clone())?;
            let path = sandbox.resolve(&args.path, false)?;
            let end = args.end_line.unwrap_or(args.start_line.saturating_add(199));
            if args.start_line == 0
                || end < args.start_line
                || end - args.start_line >= 1000
                || end > 100_000
            {
                bail!("行号从 1 开始，每次最多 1000 行，最大行号 100000");
            }
            let file = regular_file(&path)?;
            if file.metadata()?.len() > 16 * 1024 * 1024 {
                bail!("文件超过本次读取器的 16 MiB 扫描预算，请先缩小文件");
            }
            let key = ReadKey::new(&path, (args.start_line, end), &file)?;
            if let Some(hit) = sandbox.reads.lock().unwrap().get(&key) {
                return Ok(Plan::Read(hit.clone()));
            }
            let reader = BufReader::new((&file).take(16 * 1024 * 1024));
            let mut content = String::new();
            let mut next_line = None;
            let mut reached = 0;
            for (i, line) in reader.lines().enumerate() {
                let line = line.context("文件不是 UTF-8 文本或读取失败")?;
                let number = i + 1;
                reached = number;
                if number < args.start_line {
                    continue;
                }
                if number > end || content.len() + line.len() + 16 > OUTPUT_LIMIT {
                    next_line = Some(number);
                    break;
                }
                if line.contains('\0') {
                    bail!("文件是二进制数据");
                }
                content.push_str(&format!("{number}: {line}\n"));
            }
            if content.is_empty() && next_line.is_some() {
                bail!("单行超过 32 KiB，请用其他方式处理该文件");
            }
            // The numbered view always appends LF. Expose the actual ending
            // only when this read reached EOF, without exposing unseen lines.
            let ending = if next_line.is_none() {
                use std::os::unix::fs::FileExt;
                let size = file.metadata()?.len();
                let mut tail = [0; 2];
                let count = size.min(2) as usize;
                file.read_exact_at(&mut tail[..count], size - count as u64)?;
                Some(match &tail[..count] {
                    b"\r\n" => "crlf",
                    bytes if bytes.ends_with(b"\n") => "lf",
                    _ => "none",
                })
            } else { None };
            let result = json!({"path":path,"content":content,"file_ending":ending,
                "content_sha256":format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(content.as_bytes())),
                "next_line":next_line,"last_scanned_line":reached});
            if key == ReadKey::new(&path, key.range, &file)? {
                let mut cache = sandbox.reads.lock().unwrap();
                if cache.len() >= 32 { cache.clear(); }
                cache.insert(key, result.clone());
            }
            Ok(Plan::Read(result))
        }
        "list_dir" => {
            let args: DirArgs = serde_json::from_value(call.arguments.clone())?;
            let path = sandbox.resolve(&args.path, false)?;
            let mut entries = Vec::new();
            let mut truncated = false;
            let mut bytes = 0;
            for entry in fs::read_dir(&path)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                bytes += name.len() + 128;
                if entries.len() == 500 || bytes > OUTPUT_LIMIT {
                    truncated = true;
                    break;
                }
                let kind = entry.file_type()?;
                entries.push(json!({"name":name,"kind":if kind.is_symlink() { "symlink" } else if kind.is_dir() { "directory" } else { "file" }}));
            }
            Ok(Plan::Read(
                json!({"path":path,"entries":entries,"truncated":truncated}),
            ))
        }
        "grep_search" => {
            let args: GrepArgs = serde_json::from_value(call.arguments.clone())?;
            if args.pattern.len() > 4096 {
                bail!("搜索表达式过长");
            }
            let regex = RegexBuilder::new(&args.pattern)
                .size_limit(1024 * 1024)
                .build()?;
            let path = sandbox.resolve(&args.path, false)?;
            let directory_search = path.is_dir();
            let mut skipped_runtime_files = 0usize;
            let mut queue = if directory_search {if let Some(review)=&sandbox.review {review.sources.keys().map(|p|sandbox.root.join(p)).filter(|p|p.starts_with(&path)).collect()}else{ vec![path]}}else{vec![path]};
            let mut matches = Vec::new();
            let mut scanned = 0;
            let mut budget = 16 * 1024 * 1024usize;
            let mut output = 0;
            let mut truncated = false;
            while let Some(path) = queue.pop() {
                scanned += 1;
                if scanned > 2000 || matches.len() >= 200 || budget == 0 {
                    truncated = true;
                    break;
                }
                let meta = fs::symlink_metadata(&path)?;
                if meta.file_type().is_symlink() {
                    continue;
                }
                let path = sandbox.resolve(path.to_str().context("路径不是 UTF-8")?, false)?;
                if directory_search && sandbox.search_excluded.contains(&path) {
                    skipped_runtime_files += 1;
                    continue;
                }
                if meta.is_dir() {
                    for entry in fs::read_dir(&path)?.take(2001) {
                        let entry = entry?;
                        if matches!(
                            entry.file_name().to_str(),
                            Some(".git" | ".r-agent" | "target" | "node_modules")
                        ) {
                            continue;
                        }
                        if queue.len() >= 2000 {
                            truncated = true;
                            break;
                        }
                        queue.push(entry.path());
                    }
                } else if meta.is_file() {
                    if meta.len() > 1024 * 1024 || meta.len() as usize > budget {
                        truncated = true;
                        continue;
                    }
                    let mut bytes = Vec::new();
                    regular_file(&path)?
                        .take(1024 * 1024 + 1)
                        .read_to_end(&mut bytes)?;
                    if bytes.len() > budget {
                        truncated = true;
                        break;
                    }
                    budget -= bytes.len();
                    let Ok(text) = std::str::from_utf8(&bytes) else {
                        continue;
                    };
                    if text.contains('\0') {
                        continue;
                    }
                    for (i, line) in text.lines().enumerate() {
                        if regex.is_match(line) {
                            output += path.to_string_lossy().len() + line.len() + 128;
                            if output > OUTPUT_LIMIT || matches.len() >= 200 {
                                truncated = true;
                                break;
                            }
                            matches.push(json!({"path":path,"line":i+1,"text":line}));
                        }
                    }
                    if output > OUTPUT_LIMIT {
                        break;
                    }
                }
            }
            Ok(Plan::Read(
                json!({"matches":matches,"truncated":truncated,"scanned_entries":scanned,"skipped_runtime_files":skipped_runtime_files}),
            ))
        }
        "write_file" => {
            let args: WriteArgs = serde_json::from_value(call.arguments.clone())?;
            reject_placeholder_write(&args.content)?;
            if args.content.len() as u64 > FILE_LIMIT {
                bail!("写入内容超过 256 KiB");
            }
            let path = sandbox.resolve(&args.path, true)?;
            let before = if path.exists() {
                let mut bytes = Vec::new();
                regular_file(&path)?
                    .take(FILE_LIMIT + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() as u64 > FILE_LIMIT {
                    bail!("原文件超过 256 KiB，不能生成完整预览");
                }
                std::str::from_utf8(&bytes).context("原文件不是 UTF-8 文本")?;
                Some(bytes)
            } else {
                None
            };
            let preview = diff(&path, before.as_deref(), &args.content);
            Ok(Plan::Write {
                path,
                before,
                content: args.content,
                preview,
            })
        }
        "edit_file" => {
            let args: EditArgs = serde_json::from_value(call.arguments.clone())?;
            if args.old_text.is_empty() { bail!("edit_file.old_text 不能为空"); }
            reject_placeholder_write(&args.new_text)?;
            let path = sandbox.resolve(&args.path, true)?;
            let mut before = Vec::new();
            regular_file(&path)?.take(FILE_LIMIT + 1).read_to_end(&mut before)?;
            if before.len() as u64 > FILE_LIMIT { bail!("原文件超过 256 KiB，不能安全编辑"); }
            let old = std::str::from_utf8(&before).context("原文件不是 UTF-8 文本")?;
            let mut matches = old.match_indices(&args.old_text);
            let (start, _) = matches.next().context("edit_file.old_text 在文件中未找到；请先读取最新内容")?;
            if matches.next().is_some() { bail!("edit_file.old_text 在文件中出现多次；请提供更长的唯一上下文"); }
            let mut content = String::with_capacity(old.len() - args.old_text.len() + args.new_text.len());
            content.push_str(&old[..start]);
            content.push_str(&args.new_text);
            content.push_str(&old[start + args.old_text.len()..]);
            if content.len() as u64 > FILE_LIMIT { bail!("编辑后的文件超过 256 KiB"); }
            let preview = diff(&path, Some(&before), &content);
            Ok(Plan::Write { path, before: Some(before), content, preview })
        }
        "execute_shell" => {
            let args: ShellArgs = serde_json::from_value(call.arguments.clone())?;
            if args.command.trim().is_empty() || args.command.len() > 16 * 1024 {
                bail!("Shell 命令为空或过长");
            }
            reject_blocked_shell_commands(&args.command)?;
            validate_shell_timeout(args.timeout_secs)?;
            let preview = format!("Shell 待审批\n工作目录：{}\n超时：{} 秒\n隔离：宿主文件系统只读，工作区可写；可使用网络和宿主 PATH。\n命令：\n{}\n无法提前预测 Shell 的文件变更 Diff。若沙箱不可用将拒绝执行。", sandbox.root.display(), args.timeout_secs, args.command);
            Ok(Plan::Shell {
                root: sandbox.root.clone(),
                command: args.command,
                timeout_secs: args.timeout_secs,
                preview,
            })
        }
        _ => bail!(
            "未知工具：{}；可用 read_file、list_dir、grep_search、web_search、write_file、edit_file、execute_shell",
            call.name
        ),
    }
}

fn reject_blocked_shell_commands(command: &str) -> Result<()> {
    let blocked = regex::Regex::new(r"(?i)(^|[\s;&|()])(?:sudo|doas|rm|rmdir|unlink)(?:\s|$|[;&|()])")?;
    if blocked.is_match(command) {
        bail!("Shell 不允许 sudo 或删除命令（rm、rmdir、unlink）");
    }
    Ok(())
}

pub(crate) fn regular_file(path: &Path) -> Result<File> {
    if !path.metadata()?.is_file() {
        bail!("不是普通文件：{}", path.display());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    if !file.metadata()?.is_file() {
        bail!("不是普通文件");
    }
    Ok(file)
}
use std::os::unix::fs::OpenOptionsExt;

fn diff(path: &Path, before: Option<&[u8]>, after: &str) -> String {
    let old = std::str::from_utf8(before.unwrap_or_default()).unwrap_or_default();
    let mut output = format!(
        "--- {}\n+++ {}\n@@ -1,{} +1,{} @@\n",
        if before.is_some() {
            path.display().to_string()
        } else {
            "/dev/null".into()
        },
        path.display(),
        old.lines().count(),
        after.lines().count()
    );
    for line in old.lines() {
        output.push('-');
        output.push_str(line);
        output.push('\n');
    }
    for line in after.lines() {
        output.push('+');
        output.push_str(line);
        output.push('\n');
    }
    if !old.is_empty() && !old.ends_with('\n') || !after.is_empty() && !after.ends_with('\n') {
        output.push_str("\\ No newline at end of file (old and/or new)\n");
    }
    output
}

pub(crate) async fn mutation_lock(root: &Path) -> Result<File> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let directory = root.join(".r-agent");
    if directory.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) { bail!("运行时目录不能是符号链接"); }
    fs::create_dir_all(&directory)?;
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(directory.join("mutation.lock"))?;
    if !file.metadata()?.is_file() { bail!("工作区锁必须是普通文件"); }
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 { return Ok(file); }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::WouldBlock { return Err(error.into()); }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

pub async fn execute(plan: Plan, sandbox: &Sandbox) -> Result<Value> {
    execute_streaming(plan, sandbox, &mut |_| {}).await
}

pub async fn execute_streaming(
    plan: Plan, sandbox: &Sandbox, output: &mut (dyn FnMut(OutputChunk) + Send),
) -> Result<Value> {
    if let Some(review) = &sandbox.review {
        match &plan {
            Plan::Read(_) => {}
            Plan::Write { path, .. } if Some(path) == review.artifact_path(&review.report).as_ref() => {}
            _ => bail!("review执行器禁止该操作；仅可读源码及写当前节点报告"),
        }
    }
    let _mutation_guard = if matches!(&plan, Plan::Write { .. } | Plan::Shell { .. } | Plan::Mcp { .. }) {
        Some(mutation_lock(&sandbox.root).await?)
    } else { None };
    match plan {
        Plan::Read(value) => Ok(value),
        Plan::Mcp { call, .. } => sandbox.mcp.call(call).await,
        Plan::Http {
            url,
            addresses,
            allowed_hosts,
            ..
        } => http_get(url, addresses, &allowed_hosts).await,
        Plan::WebSearch {
            query,
            url,
            addresses,
        } => {
            let response = http_get_limited(url, addresses, &[], 256 * 1024).await?;
            parse_web_search(&query, response)
        }
        Plan::Write {
            path,
            before,
            content,
            ..
        } => {
            let checked = sandbox.resolve(path.to_str().context("路径不是 UTF-8")?, true)?;
            if checked != path {
                bail!("审批后文件路径发生变化，请重新审批");
            }
            commit_write(sandbox, &path, before.as_deref(), &content)?;
            let mut observed = Vec::new();
            regular_file(&path)?.take(FILE_LIMIT + 1).read_to_end(&mut observed)?;
            if observed != content.as_bytes() {
                bail!("写入后读取的文件内容与提交内容不一致；结果需要对账");
            }
            Ok(json!({"path":path,"written_bytes":content.len(),"content_sha256":format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&observed)),"content_verified":true,"runtime_verified":false}))
        }
        Plan::Shell { root, command, timeout_secs, .. } => {
            let inputs = crate::verification::command_inputs(&sandbox.verification_checks, &command);
            let before = inputs.as_ref().map(|paths| crate::verification::capture(sandbox, paths)).transpose()?;
            let mut value = shell(&root, &command, timeout_secs, output).await?;
            value["command"] = json!(command);
            if let Some(paths) = inputs {
                let after = crate::verification::capture(sandbox, &paths)?;
                value["verification_inputs_unchanged"] = json!(before.as_ref() == Some(&after));
                value["verification_inputs"] = json!(after);
            }
            Ok(value)
        },
    }
}

/// SearXNG JSON 响应解析：前 5 条结果 + 前 2 条 answers，逐字段裁剪。
/// 截断先于解析判定；错误不回显原始正文/HTML。
fn parse_web_search(query: &str, response: Value) -> Result<Value> {
    let status = response
        .get("status")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    if status != 200 {
        bail!("SearXNG 返回 HTTP {status}");
    }
    if response.get("truncated").and_then(Value::as_bool) == Some(true) {
        bail!("搜索结果超过 256 KiB 被截断，请缩小查询范围");
    }
    let body = response
        .get("body")
        .and_then(Value::as_str)
        .context("SearXNG 响应缺少正文")?;
    let parsed: Value =
        serde_json::from_str(body).map_err(|_| anyhow::anyhow!("SearXNG 响应不是 JSON"))?;
    let clip = |text: &str, max: usize| text.chars().take(max).collect::<String>();
    let mut results = Vec::new();
    for entry in parsed
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(5)
    {
        results.push(json!({
            "title": entry.get("title").and_then(Value::as_str).map(|s| clip(s, 300)).unwrap_or_default(),
            "url": entry.get("url").and_then(Value::as_str).map(|s| clip(s, 2048)).unwrap_or_default(),
            "content": entry.get("content").and_then(Value::as_str).map(|s| clip(s, 1000)).unwrap_or_default(),
            "engine": entry.get("engine").and_then(Value::as_str).map(|s| clip(s, 100)).unwrap_or_default(),
        }));
    }
    let answers: Vec<String> = parsed
        .get("answers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(2)
        .filter_map(|a| a.as_str().map(|s| clip(s, 1000)))
        .collect();
    Ok(json!({
        "query": query,
        "number_of_results": parsed.get("number_of_results").and_then(Value::as_u64).unwrap_or_default(),
        "results": results,
        "answers": answers,
        "status": 200,
    }))
}

// Walk directories by descriptor with O_NOFOLLOW; rename in the same pinned directory.
// A concurrent symlink replacement cannot redirect writes outside the workspace.
fn commit_write(
    sandbox: &Sandbox,
    path: &Path,
    before: Option<&[u8]>,
    content: &str,
) -> Result<()> {
    use std::{
        ffi::CString,
        os::fd::{AsRawFd, FromRawFd},
    };
    let (base, mut directory) = if let Some(review) = &sandbox.review {
        if path.starts_with(&review.artifact_dir) {
            (review.artifact_dir.as_path(), File::open(&review.artifact_dir)?)
        } else {
            (sandbox.root.as_path(), sandbox.root_dir.try_clone()?)
        }
    } else {
        (sandbox.root.as_path(), sandbox.root_dir.try_clone()?)
    };
    let relative = path.strip_prefix(base)?;
    let mut components: Vec<_> = relative.components().collect();
    let filename = components.pop().context("文件名无效")?;
    for component in components {
        let std::path::Component::Normal(component) = component else {
            bail!("不允许的路径组件");
        };
        let name = CString::new(std::os::unix::ffi::OsStrExt::as_bytes(component))?;
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        directory = unsafe { File::from_raw_fd(fd) };
    }
    let name = CString::new(std::os::unix::ffi::OsStrExt::as_bytes(filename.as_os_str()))?;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    let (now, permissions) = if fd >= 0 {
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.is_file() {
            bail!("目标不是普通文件");
        }
        let mut bytes = Vec::new();
        file.take(FILE_LIMIT + 1).read_to_end(&mut bytes)?;
        (Some(bytes), Some(meta.permissions()))
    } else {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error.into());
        }
        (None, None)
    };
    if now.as_deref() != before {
        bail!("审批后原文件已变化，拒绝覆盖；请重新生成 Diff 并审批");
    }
    let temp = CString::new(format!(
        ".r-agent-{}-{}.tmp",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ))?;
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            temp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    let result = (|| -> Result<()> {
        file.write_all(content.as_bytes())?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        let result = if before.is_none() {
            // linkat is an atomic no-replace publish and is supported by filesystems
            // which reject renameat2(RENAME_NOREPLACE), notably some network mounts.
            let linked = unsafe {
                libc::linkat(
                    directory.as_raw_fd(),
                    temp.as_ptr(),
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    0,
                )
            };
            if linked == 0 {
                unsafe { libc::unlinkat(directory.as_raw_fd(), temp.as_ptr(), 0) }
            } else {
                linked
            }
        } else {
            unsafe {
                libc::renameat(
                    directory.as_raw_fd(),
                    temp.as_ptr(),
                    directory.as_raw_fd(),
                    name.as_ptr(),
                )
            }
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        directory.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        unsafe {
            libc::unlinkat(directory.as_raw_fd(), temp.as_ptr(), 0);
        }
    }
    result
}

#[cfg(test)]
fn loopback_url(raw: &str) -> Result<reqwest::Url> {
    allowed_http_url(raw, &[])
}


/// DNS is bounded and completed before approval. Execution pins these exact addresses.
pub async fn preflight(mut plan: Plan, trace: Option<crate::trace::Trace>) -> Result<Plan> {
    let is_http = matches!(&plan, Plan::Http { .. });
    let (url, addresses) = match &mut plan {
        Plan::Http {
            url, addresses, ..
        } => (url, addresses),
        Plan::WebSearch {
            url, addresses, ..
        } => (url, addresses),
        _ => return Ok(plan),
    };
    let host = url
        .host_str()
        .context("HTTP 缺少主机名")?
        .trim_matches(['[', ']'])
        .to_owned();
    let port = url.port_or_known_default().context("HTTP 缺少端口")?;
    let scheme = url.scheme().to_owned();
    let started = std::time::Instant::now();
    let resolved = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    .context("DNS 解析超过 3 秒")?
    .with_context(|| format!("DNS 解析 {host} 失败"))?;
    for address in resolved.take(16) {
        if !safe_ip(address.ip()) {
            bail!(
                "DNS 目标 {} 是未指定、组播或链路本地地址，拒绝访问",
                address.ip()
            );
        }
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    if addresses.is_empty() {
        bail!("DNS 未返回可用地址");
    }
    let ips = addresses
        .iter()
        .map(|a| a.ip().to_string())
        .collect::<Vec<_>>();
    if is_http {
        let display = url.to_string();
        let Plan::Http { preview, .. } = &mut plan else {
            unreachable!()
        };
        *preview=format!("HTTP GET 待审批\nGET {display}\n主机：{host}    端口：{port}    协议：{scheme}\nDNS/IP：{}\n网络：r-agent 宿主；执行时锁定上述地址。\n不自动升级 HTTPS，不跟随重定向，不使用代理，不附带 API 密钥或 Cookie。\n超时 10 秒，正文上限 32 KiB。Shell 沙箱网络保持隔离。",ips.join(", "));
    }
    if let Some(trace) = trace.as_ref() {
        let mut data = json!({"host":host,"port":port,"addresses":ips,"elapsed_ms":started.elapsed().as_millis()});
        if !is_http {
            data["tool"] = json!("web_search");
        }
        trace.log("http_dns", data);
    }
    Ok(plan)
}

/// 启动期尽力探测：GET {candidate}/search?q=r-agent-probe&format=json，
/// 200 且为含 results 数组的 JSON 视为可用；任何失败静默返回 None。
pub async fn detect_web_search(candidate: &str) -> Option<String> {
    let mut url = basic_http_url(candidate).ok()?;
    url.set_query(None);
    url.path_segments_mut().ok()?.pop_if_empty().push("search");
    url.query_pairs_mut()
        .append_pair("q", "r-agent-probe")
        .append_pair("format", "json");
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(2))
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .ok()?;
    let response = client.get(url).send().await.ok()?;
    if response.status() != reqwest::StatusCode::OK {
        return None;
    }
    let body = response.text().await.ok()?;
    let parsed: Value = serde_json::from_str(&body).ok()?;
    parsed.get("results").and_then(Value::as_array)?;
    Some(candidate.to_owned())
}


/// Remove a file created by a recorded write, only while its bytes still match.
pub fn compensate_created_file(sandbox: &Sandbox, path: &Path, expected: &[u8]) -> Result<()> {
    use std::{ffi::CString, os::fd::{AsRawFd, FromRawFd}};
    let relative = path.strip_prefix(&sandbox.root)?;
    let mut components: Vec<_> = relative.components().collect();
    let filename = components.pop().context("文件名无效")?;
    let mut directory = sandbox.root_dir.try_clone()?;
    for component in components {
        let std::path::Component::Normal(component) = component else { bail!("不允许的路径组件"); };
        let name = CString::new(std::os::unix::ffi::OsStrExt::as_bytes(component))?;
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 { return Err(std::io::Error::last_os_error().into()); }
        directory = unsafe { File::from_raw_fd(fd) };
    }
    let name = CString::new(std::os::unix::ffi::OsStrExt::as_bytes(filename.as_os_str()))?;
    let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
    if fd < 0 { return Err(std::io::Error::last_os_error().into()); }
    let mut file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.is_file() { bail!("目标不是普通文件"); }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes != expected { bail!("文件内容已变化，拒绝补偿删除"); }
    // The directory is pinned; compare inode again immediately before unlink.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(directory.as_raw_fd(), name.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW) } != 0 { return Err(std::io::Error::last_os_error().into()); }
    let opened = file.metadata()?;
    use std::os::unix::fs::MetadataExt;
    if stat.st_ino != opened.ino() || stat.st_dev != opened.dev() { bail!("文件已被替换"); }
    if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } != 0 { return Err(std::io::Error::last_os_error().into()); }
    directory.sync_all()?;
    Ok(())
}

pub(crate) fn requires_manual_approval(tool: &str, preview: &str) -> bool {
    if tool != "execute_shell" { return false; }
    static DELETION: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    DELETION.get_or_init(|| regex::Regex::new(r"(?i)(?:^|[^a-z0-9_])(?:rm|rmdir|unlink|shred)(?:$|[^a-z0-9_])|(?:^|\s)-delete(?:\s|$)|os\.(?:remove|unlink|rmdir)|shutil\.rmtree|(?:remove_file|remove_dir|rmSync|unlinkSync)\s*\(|git\s+clean\b").unwrap()).is_match(preview)
}


#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn workspace_lock_blocks_contenders_and_releases_on_drop() {
        let root = tempfile::tempdir().unwrap();
        let guard = mutation_lock(root.path()).await.unwrap();
        assert!(tokio::time::timeout(std::time::Duration::from_millis(60), mutation_lock(root.path())).await.is_err());
        drop(guard);
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1), mutation_lock(root.path())).await.unwrap().is_ok());
    }
    #[test]
    fn directory_search_excludes_own_logs_but_keeps_data_and_explicit_diagnostics() {
        let root=tempfile::tempdir().unwrap();let custom=root.path().join("active.jsonl");
        fs::write(&custom,"needle private custom trace").unwrap();
        let mut config=Config::parse_from(["R"]);config.workspace=root.path().into();config.trace_file=Some(custom);
        let sandbox=Sandbox::new(&config).unwrap();
        for name in ["r-agent-trace.jsonl","r-agent-perfetto.json"] { fs::write(root.path().join(name),"needle runtime").unwrap(); }
        fs::write(root.path().join("records.jsonl"),"needle project dataset").unwrap();
        fs::write(root.path().join("source.rs"),"needle source").unwrap();
        let Plan::Read(data)=prepare(&sandbox,&call("grep_search",json!({"path":".","pattern":"needle"}))).unwrap() else { panic!("read result") };
        assert_eq!(data["matches"].as_array().unwrap().len(),2);assert_eq!(data["skipped_runtime_files"],3);
        let Plan::Read(diagnostic)=prepare(&sandbox,&call("grep_search",json!({"path":"r-agent-trace.jsonl","pattern":"needle"}))).unwrap() else { panic!("read result") };
        assert_eq!(diagnostic["matches"].as_array().unwrap().len(),1);assert_eq!(diagnostic["skipped_runtime_files"],0);
    }
    #[test]
    fn configured_relative_trace_is_resolved_from_process_cwd() {
        let root=tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
        fs::write(root.path().join("active.jsonl"),"needle private").unwrap();
        fs::write(root.path().join("source.rs"),"needle public").unwrap();
        let mut config=Config::parse_from(["R"]);config.workspace=root.path().into();
        config.trace_file=Some(root.path().strip_prefix(std::env::current_dir().unwrap()).unwrap().join("active.jsonl"));
        let sandbox=Sandbox::new(&config).unwrap();
        let Plan::Read(data)=prepare(&sandbox,&call("grep_search",json!({"pattern":"needle"}))).unwrap() else { panic!("read result") };
        assert_eq!(data["matches"].as_array().unwrap().len(),1);assert_eq!(data["skipped_runtime_files"],1);
    }
    #[test]
    fn http_host_rejection_does_not_disable_sandboxed_shell_planning() {
        let root=tempfile::tempdir().unwrap();let sandbox=sandbox(root.path());
        let error=prepare(&sandbox,&call("http_get",json!({"url":"https://github.com/example/example-repo"}))).unwrap_err().to_string();
        assert!(error.contains("仅适用于 http_get"));
        let plan=prepare(&sandbox,&call("execute_shell",json!({"command":"git ls-remote https://github.com/example/example-repo"}))).unwrap();
        assert!(matches!(plan,Plan::Shell {..}));assert!(plan.preview().is_some(),"Shell 仍必须通过审批链路");
    }
    #[test]
    fn root_search_skips_protected_runtime_metadata() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(".r-agent")).unwrap();
        fs::write(root.path().join(".r-agent/operations.jsonl"), "needle private").unwrap();
        fs::write(root.path().join("public.txt"), "needle public").unwrap();
        let sandbox = sandbox(root.path());
        let plan = prepare(&sandbox, &call("grep_search", json!({"path":".","pattern":"needle"}))).unwrap();
        let Plan::Read(value) = plan else { panic!("expected read result") };
        let matches = value["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert!(matches[0]["path"].as_str().unwrap().ends_with("public.txt"));
        assert!(prepare(&sandbox, &call("grep_search", json!({"path":".r-agent","pattern":"needle"}))).is_err());
    }
    #[test]
    fn control_metadata_cannot_be_written_by_file_tools() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".r-agent")).unwrap();
        let sandbox = sandbox(root.path());
        assert!(sandbox.resolve(".r-agent/operations.jsonl", true).is_err());
    }
    #[test]
    fn shell_policy_rejects_direct_privilege_and_delete_commands() {
        for command in ["sudo -n true", "rm -rf /tmp/x", "echo ok; rmdir old", "doas id", "unlink file"] {
            assert!(super::reject_blocked_shell_commands(command).is_err(), "{command}");
        }
        for command in ["conda run -n base python demo.py", "python demo.py", "printf ready"] {
            assert!(super::reject_blocked_shell_commands(command).is_ok(), "{command}");
        }
    }
    #[test]
    fn shell_timeout_defaults_to_five_minutes_and_is_bounded() {
        let root = tempfile::tempdir().unwrap();
        let sandbox = sandbox(root.path());
        let plan = prepare(&sandbox, &call("execute_shell", json!({"command":"printf ready"}))).unwrap();
        assert!(matches!(plan, Plan::Shell { timeout_secs: 300, .. }));
        let plan = prepare(&sandbox, &call("execute_shell", json!({"command":"printf ready", "timeout_secs": 900}))).unwrap();
        assert!(matches!(plan, Plan::Shell { timeout_secs: 900, .. }));
        for seconds in [0, 1801] {
            assert!(validate(&call("execute_shell", json!({"command":"printf ready", "timeout_secs":seconds}))).is_err());
        }
    }
    #[test]
    fn placeholder_html_is_not_accepted_as_a_completed_write() {
        let call = call("write_file", json!({"path":"index.html","content":"<script>// 省略，完整文件等确认后写入\nconsole.log('HTML prepared')</script>"}));
        assert!(validate(&call).is_err());
    }
    use super::*;
    use clap::Parser;
    use std::os::unix::fs::symlink;

    fn sandbox(root: &Path) -> Sandbox {
        let config = Config::parse_from(["r-agent", "--workspace", root.to_str().unwrap()]);
        Sandbox::new(&config).unwrap()
    }
    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            kind: "tool_call".into(),
            name: name.into(),
            arguments,
        }
    }
    #[test]
    fn numbered_lines_preserve_original_ending_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(dir.path());
        for (path, bytes, expected) in [("a","ok","none"),("b","ok\n","lf"),("c","ok\r\n","crlf"),("d","","none")] {
            fs::write(dir.path().join(path), bytes).unwrap();
            let Plan::Read(data) = prepare(&sb, &call("read_file", json!({"path":path}))).unwrap() else { panic!() };
            assert_eq!(data["file_ending"], expected);
        }
    }

    #[test]
    fn cache_revalidates_identity_and_range() {
        let dir = tempfile::tempdir().unwrap();
        let sb = sandbox(dir.path());
        let read = |line| {
            let request = call("read_file", json!({"path":"f","start_line":line,"end_line":line}));
            let Plan::Read(data) = prepare(&sb.clone(), &request).unwrap() else { panic!() };
            data["content"].clone()
        };
        fs::write(dir.path().join("f"), "a\nb").unwrap();
        assert_eq!(read(1), read(1));
        assert_eq!(sb.reads.lock().unwrap().len(), 1);
        assert_eq!(read(2), "2: b\n");
        fs::write(dir.path().join("tmp"), "c\nd").unwrap();
        fs::rename(dir.path().join("tmp"), dir.path().join("f")).unwrap();
        assert_eq!(read(1), "1: c\n");
    }

    #[test]
    fn company_domains_are_explicitly_allowed_without_guessing_public_or_private() {
        let hosts = vec!["*.zhejianglab.org".into()];
        assert!(allowed_http_url("http://nhwoodpecker.zhejianglab.org/", &hosts).is_ok());
        for url in [
            "http://zhejianglab.org.evil.test/",
            "http://evilzhejianglab.org/",
            "http://10.15.19.135/",
        ] {
            assert!(allowed_http_url(url, &hosts).is_err(), "{url}");
        }
        assert!(allowed_http_url("http://10.15.19.135/", &["10.15.19.135".into()]).is_ok());
        assert!(safe_ip("10.15.19.135".parse().unwrap()));
        assert!(!safe_ip("169.254.169.254".parse().unwrap()));
        assert!(!safe_ip("0.0.0.0".parse().unwrap()));
        assert!(!safe_ip("::".parse().unwrap()));
    }

    #[tokio::test]
    async fn http_execution_pins_dns_but_preserves_host_header_and_reports_scripts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let count = stream.read(&mut request).await.unwrap();
            let text = String::from_utf8_lossy(&request[..count]);
            assert!(text
                .to_ascii_lowercase()
                .contains("host: internal-test.invalid:"));
            let body = "<html><script src=\"/app.js\"></script></html>";
            let response=format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let url = reqwest::Url::parse(&format!("http://internal-test.invalid:{}/", address.port()))
            .unwrap();
        let result = http_get(url, vec![address], &["internal-test.invalid".into()])
            .await
            .unwrap();
        assert_eq!(result["status"], 200);
        assert_eq!(result["remote_addr"], address.to_string());
        assert_eq!(result["script_urls"][0]["allowed"], true);
        assert!(result["script_urls"][0]["url"]
            .as_str()
            .unwrap()
            .ends_with("/app.js"));
        server.await.unwrap();
    }

    fn search_sandbox(root: &Path, base: &str) -> Sandbox {
        let config = Config::parse_from([
            "r-agent",
            "--workspace",
            root.to_str().unwrap(),
            "--web-search",
            base,
        ]);
        Sandbox::new(&config).unwrap()
    }

    #[test]
    fn web_search_prepare_pins_endpoint_and_blocks_query_injection() {
        let root = tempfile::tempdir().unwrap();
        let sandbox = search_sandbox(root.path(), "http://127.0.0.1:8888");
        let plan = prepare(
            &sandbox,
            &call("web_search", json!({"query": "x&format=html#frag"})),
        )
        .unwrap();
        assert!(plan.preview().is_none());
        let Plan::WebSearch { url, addresses, .. } = plan else {
            panic!("web_search 应产生 WebSearch 计划");
        };
        assert_eq!(
            url.as_str(),
            "http://127.0.0.1:8888/search?q=x%26format%3Dhtml%23frag&format=json"
        );
        assert!(addresses.is_empty());
    }

    #[test]
    fn web_search_requires_configuration_and_valid_args() {
        let root = tempfile::tempdir().unwrap();
        let sandbox = sandbox(root.path());
        let error = prepare(&sandbox, &call("web_search", json!({"query": "hi"})))
            .unwrap_err()
            .to_string();
        assert!(error.contains("未配置"), "{error}");
        for arguments in [
            json!({}),
            json!({"query": ""}),
            json!({"query": "   "}),
            json!({"query": "x".repeat(501)}),
            json!({"query": "x", "extra": 1}),
        ] {
            assert!(validate(&call("web_search", arguments)).is_err());
        }
        assert!(validate(&call("web_search", json!({"query": "正常查询"}))).is_ok());
    }

    #[test]
    fn web_search_base_url_rejects_credentials_and_bad_urls() {
        let root = tempfile::tempdir().unwrap();
        for base in [
            "http://user:pass@127.0.0.1:8888",
            "ftp://127.0.0.1:8888",
            "not a url",
        ] {
            let config = Config::parse_from([
                "r-agent",
                "--workspace",
                root.path().to_str().unwrap(),
                "--web-search",
                base,
            ]);
            assert!(Sandbox::new(&config).is_err(), "{base} 应被拒绝");
        }
    }

    #[tokio::test]
    async fn web_search_execute_parses_and_caps_results() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let count = stream.read(&mut request).await.unwrap();
            let text = String::from_utf8_lossy(&request[..count]);
            let line = text.lines().next().unwrap_or_default().to_owned();
            assert!(line.starts_with("GET /search?q="), "{line}");
            assert!(line.contains("format=json"), "{line}");
            let body = json!({
                "number_of_results": 7,
                "unrelated": "x".repeat(40 * 1024),
                "results": (0..7).map(|i| json!({
                    "title": format!("t{i}"),
                    "url": format!("http://example.invalid/{i}"),
                    "content": format!("c{i}"),
                    "engine": "mock",
                })).collect::<Vec<_>>(),
                "answers": ["a1", "a2", "a3"],
            })
            .to_string();
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let root = tempfile::tempdir().unwrap();
        let sandbox = search_sandbox(
            root.path(),
            &format!("http://127.0.0.1:{}", address.port()),
        );
        let plan = prepare(
            &sandbox,
            &call("web_search", json!({"query": "r-agent test"})),
        )
        .unwrap();
        assert!(plan.preview().is_none());
        let plan = preflight(plan, None).await.unwrap();
        let value = execute(plan, &sandbox).await.unwrap();
        assert_eq!(value["query"], "r-agent test");
        assert_eq!(value["number_of_results"], 7);
        assert_eq!(value["results"].as_array().unwrap().len(), 5);
        assert_eq!(value["answers"].as_array().unwrap().len(), 2);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn web_search_execute_reports_failures_without_echoing_bodies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let truncated_body = format!("{{\"filler\":\"{}\"}}", "a".repeat(257 * 1024));
        for (raw, expected) in [
            (
                "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n".to_owned(),
                "HTTP 403",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<html>MARK</html>".to_owned(),
                "不是 JSON",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{no".to_owned(),
                "不是 JSON",
            ),
            (
                format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{truncated_body}"),
                "截断",
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let _ = stream.read(&mut request).await;
                stream.write_all(raw.as_bytes()).await.unwrap();
                stream.shutdown().await.ok();
            });
            let root = tempfile::tempdir().unwrap();
            let sandbox = search_sandbox(
                root.path(),
                &format!("http://127.0.0.1:{}", address.port()),
            );
            let plan = prepare(&sandbox, &call("web_search", json!({"query": "q"}))).unwrap();
            let plan = preflight(plan, None).await.unwrap();
            let error = execute(plan, &sandbox).await.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("MARK"), "{error}");
        }
    }

    #[tokio::test]
    async fn web_search_probe_accepts_only_healthy_json_instances() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let count = stream.read(&mut request).await.unwrap();
            let text = String::from_utf8_lossy(&request[..count]);
            let line = text.lines().next().unwrap_or_default().to_owned();
            assert!(
                line.starts_with("GET /search?q=r-agent-probe&format=json"),
                "{line}"
            );
            let body = r#"{"results":[]}"#;
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let candidate = format!("http://127.0.0.1:{}", address.port());
        assert_eq!(
            detect_web_search(&candidate).await.as_deref(),
            Some(candidate.as_str())
        );
        server.await.unwrap();

        for raw in [
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<html>",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{no",
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"results\":\"not-array\"}",
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let _ = stream.read(&mut request).await;
                stream.write_all(raw.as_bytes()).await.unwrap();
            });
            let candidate = format!("http://127.0.0.1:{}", address.port());
            assert!(detect_web_search(&candidate).await.is_none());
        }
        assert!(detect_web_search("http://127.0.0.1:1").await.is_none());
        assert!(detect_web_search("http://user:pass@127.0.0.1:8080").await.is_none());
        assert!(detect_web_search("not a url").await.is_none());
    }

    #[test]
    fn host_http_is_pinned_to_loopback_and_rejects_credentials() {
        assert_eq!(
            loopback_url("http://localhost:4188/").unwrap().host_str(),
            Some("127.0.0.1")
        );
        assert!(loopback_url("http://[::1]:4188/").is_ok());
        for url in [
            "http://example.com/",
            "http://localhost.example.com/",
            "http://10.0.0.1/",
            "file:///etc/passwd",
            "http://user:pass@localhost/",
        ] {
            assert!(loopback_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn read_ranges_search_and_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "first\nneedle\nthird\n").unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        symlink(outside.path(), root.path().join("escape")).unwrap();
        let policy = sandbox(root.path());
        let Plan::Read(read) = prepare(
            &policy,
            &call(
                "read_file",
                json!({"path":"a.txt","start_line":2,"end_line":2}),
            ),
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(read["content"], "2: needle\n");
        assert_eq!(read["next_line"], 3);
        let Plan::Read(search) =
            prepare(&policy, &call("grep_search", json!({"pattern":"needle"}))).unwrap()
        else {
            panic!()
        };
        assert_eq!(search["matches"].as_array().unwrap().len(), 1);
        assert!(prepare(
            &policy,
            &call("read_file", json!({"path":"escape/secret.txt"}))
        )
        .is_err());
        assert!(prepare(
            &policy,
            &call(
                "write_file",
                json!({"path":"escape/secret.txt","content":"bad"})
            )
        )
        .is_err());
        assert!(validate(&call("read_file", json!({"path":"a.txt","extra":"bad"}))).is_err());
    }

    #[test]
    fn explicit_external_directory_is_read_only_and_scoped() {
        let root = tempfile::tempdir().unwrap();
        let parent = tempfile::tempdir().unwrap();
        let external = parent.path().join("project");
        let sibling = parent.path().join("other");
        fs::create_dir(&external).unwrap();
        fs::create_dir(&sibling).unwrap();
        fs::write(external.join("source.rs"), "fn main() {}\n").unwrap();
        fs::write(sibling.join("secret.txt"), "secret").unwrap();
        let mut policy = sandbox(root.path());
        assert!(prepare(&policy, &call("list_dir", json!({"path":external}))).is_err());
        policy.grant_prompt(&format!("{}读取这里的文件", external.display()));
        assert!(prepare(&policy, &call("list_dir", json!({"path":external}))).is_ok());
        assert!(prepare(&policy, &call("read_file", json!({"path":external.join("source.rs")}))).is_ok());
        assert!(prepare(&policy, &call("grep_search", json!({"path":external,"pattern":"main"}))).is_ok());
        assert!(prepare(&policy, &call("read_file", json!({"path":sibling.join("secret.txt")}))).is_err());
        assert!(prepare(&policy, &call("write_file", json!({"path":external.join("source.rs"),"content":"changed"}))).is_err());
    }
    #[tokio::test]
    async fn write_is_preview_only_then_commits_or_rejects_stale_snapshot() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "old\n").unwrap();
        let policy = sandbox(root.path());
        let call = call("write_file", json!({"path":"a.txt","content":"new\n"}));
        let plan = prepare(&policy, &call).unwrap();
        assert!(plan.preview().unwrap().contains("-old\n+new"));
        assert_eq!(
            fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "old\n"
        );
        fs::write(root.path().join("a.txt"), "changed externally").unwrap();
        assert!(execute(plan, &policy).await.is_err());
        let plan = prepare(&policy, &call).unwrap();
        let result = execute(plan, &policy).await.unwrap();
        assert_eq!(result["content_verified"], true);
        assert_eq!(result["runtime_verified"], false);
        assert_eq!(
            fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "new\n"
        );
    }
    #[tokio::test]
    async fn edit_file_requires_one_exact_match_and_keeps_snapshot_protection() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("page.html");
        fs::write(&path, "<h1>Title</h1>\n<section>first</section>\n").unwrap();
        let policy = sandbox(root.path());
        let edit = call("edit_file", json!({"path":"page.html","old_text":"<section>first</section>","new_text":"<section>complete</section>"}));
        let plan = prepare(&policy, &edit).unwrap();
        assert!(plan.preview().unwrap().contains("+<section>complete</section>"));
        fs::write(&path, "external change").unwrap();
        assert!(execute(plan, &policy).await.is_err());
        fs::write(&path, "<h1>Title</h1>\n<section>first</section>\n").unwrap();
        let result = execute(prepare(&policy, &edit).unwrap(), &policy).await.unwrap();
        assert_eq!(result["content_verified"], true);
        assert_eq!(fs::read_to_string(&path).unwrap(), "<h1>Title</h1>\n<section>complete</section>\n");
        assert!(prepare(&policy, &edit).is_err());
        fs::write(&path, "same same").unwrap();
        assert!(prepare(&policy, &call("edit_file", json!({"path":"page.html","old_text":"same","new_text":"new"}))).is_err());
        assert!(validate(&call("edit_file", json!({"path":"page.html","old_text":"","new_text":"new"}))).is_err());
    }
    #[tokio::test]
    async fn symlink_replacement_after_approval_cannot_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        fs::write(outside.path().join("target"), "untouched").unwrap();
        let policy = sandbox(root.path());
        let plan = prepare(
            &policy,
            &call("write_file", json!({"path":"dir/target","content":"bad"})),
        )
        .unwrap();
        fs::remove_dir(root.path().join("dir")).unwrap();
        symlink(outside.path(), root.path().join("dir")).unwrap();
        assert!(execute(plan, &policy).await.is_err());
        assert_eq!(
            fs::read_to_string(outside.path().join("target")).unwrap(),
            "untouched"
        );
    }
}

