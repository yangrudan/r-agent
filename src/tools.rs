use crate::{config::Config, parser::ToolCall};
use anyhow::{bail, Context, Result};
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{io::AsyncReadExt, process::Command};

pub const OUTPUT_LIMIT: usize = 32 * 1024;
const FILE_LIMIT: u64 = 256 * 1024;

#[derive(Clone)]
pub struct Sandbox {
    pub root: PathBuf,
    read_roots: Vec<PathBuf>,
    explicit_files: Vec<PathBuf>,
    root_dir: std::sync::Arc<File>,
}

impl Sandbox {
    pub fn new(config: &Config) -> Result<Self> {
        let root = config.workspace.canonicalize().context("工作目录不存在")?;
        if !root.is_dir() {
            bail!("workspace 必须是目录");
        }
        let read_roots = config
            .read_root
            .iter()
            .map(|p| p.canonicalize())
            .collect::<std::io::Result<Vec<_>>>()?;
        let root_dir = std::sync::Arc::new(File::open(&root)?);
        Ok(Self {
            root,
            root_dir,
            read_roots,
            explicit_files: Vec::new(),
        })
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
                }
            }
        }
    }
    fn resolve(&self, path: &str, writing: bool) -> Result<PathBuf> {
        let path = PathBuf::from(crate::files::expand_home(path));
        let path = if path.is_absolute() {
            path
        } else {
            self.root.join(path)
        };
        let resolved = if writing {
            let parent = path.parent().context("路径没有父目录")?.canonicalize()?;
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
                    || self.explicit_files.contains(&resolved)));
        if !allowed {
            bail!(
                "路径超出允许范围：{}。只读范围可用 --read-root 增加；写入仅限 workspace",
                resolved.display()
            );
        }
        if resolved.starts_with(self.root.join(".git")) {
            bail!("禁止通过工具直接访问工作区 .git 元数据");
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
struct ShellArgs {
    command: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HttpArgs {
    url: String,
}

#[derive(Debug)]
pub enum Plan {
    Read(Value),
    Http {
        url: reqwest::Url,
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
        preview: String,
    },
}
impl Plan {
    pub fn preview(&self) -> Option<&str> {
        match self {
            Self::Read(_) => None,
            Self::Write { preview, .. }
            | Self::Shell { preview, .. }
            | Self::Http { preview, .. } => Some(preview),
        }
    }
    pub fn approval_target(&self) -> String {
        match self {
            Self::Write { path, .. } => path.display().to_string(),
            Self::Shell { root, .. } => format!("工作目录 {}", root.display()),
            Self::Http { url, .. } => url.to_string(),
            Self::Read(_) => String::new(),
        }
    }
    pub fn is_shell(&self) -> bool {
        matches!(self, Self::Shell { .. })
    }
}

pub fn validate(call: &ToolCall) -> Result<()> {
    match call.name.as_str() {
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
            let _: WriteArgs = serde_json::from_value(call.arguments.clone())?;
        }
        "http_get" => {
            let args: HttpArgs = serde_json::from_value(call.arguments.clone())?;
            loopback_url(&args.url)?;
        }
        "execute_shell" => {
            let _: ShellArgs = serde_json::from_value(call.arguments.clone())?;
        }
        _ => bail!("未知工具 {}", call.name),
    }
    Ok(())
}

pub fn prepare(sandbox: &Sandbox, call: &ToolCall) -> Result<Plan> {
    match call.name.as_str() {
        "http_get" => {
            let args: HttpArgs = serde_json::from_value(call.arguments.clone())?;
            let url = loopback_url(&args.url)?;
            let preview = format!("本机 HTTP 待审批\nGET {url}\n使用 r-agent 所在主机的回环网络；不跟随重定向、不使用代理、不发送凭据。\n超时 10 秒，正文上限 32 KiB。Shell 沙箱网络保持隔离。");
            Ok(Plan::Http { url, preview })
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
            let reader = BufReader::new(file.take(16 * 1024 * 1024));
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
            Ok(Plan::Read(
                json!({"path":path,"content":content,"next_line":next_line,"last_scanned_line":reached}),
            ))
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
            let mut queue = vec![path];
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
                if meta.is_dir() {
                    for entry in fs::read_dir(&path)?.take(2001) {
                        let entry = entry?;
                        if matches!(
                            entry.file_name().to_str(),
                            Some(".git" | "target" | "node_modules")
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
                json!({"matches":matches,"truncated":truncated,"scanned_entries":scanned}),
            ))
        }
        "write_file" => {
            let args: WriteArgs = serde_json::from_value(call.arguments.clone())?;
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
        "execute_shell" => {
            let args: ShellArgs = serde_json::from_value(call.arguments.clone())?;
            if args.command.trim().is_empty() || args.command.len() > 16 * 1024 {
                bail!("Shell 命令为空或过长");
            }
            let preview = format!("Shell 待审批\n工作目录：{}\n隔离：仅工作区可写，无网络，不继承宿主环境变量。\n命令：\n{}\n无法提前预测 Shell 的文件变更 Diff。若沙箱不可用将拒绝执行。", sandbox.root.display(), args.command);
            Ok(Plan::Shell {
                root: sandbox.root.clone(),
                command: args.command,
                preview,
            })
        }
        _ => bail!(
            "未知工具：{}；可用 read_file、list_dir、grep_search、write_file、execute_shell",
            call.name
        ),
    }
}

fn regular_file(path: &Path) -> Result<File> {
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

pub async fn execute(plan: Plan, sandbox: &Sandbox) -> Result<Value> {
    match plan {
        Plan::Read(value) => Ok(value),
        Plan::Http { url, .. } => http_get(url).await,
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
            Ok(json!({"path":path,"written_bytes":content.len()}))
        }
        Plan::Shell { root, command, .. } => shell(&root, &command).await,
    }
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
    let relative = path.strip_prefix(&sandbox.root)?;
    let mut components: Vec<_> = relative.components().collect();
    let filename = components.pop().context("文件名无效")?;
    let mut directory = sandbox.root_dir.try_clone()?;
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
            unsafe {
                libc::renameat2(
                    directory.as_raw_fd(),
                    temp.as_ptr(),
                    directory.as_raw_fd(),
                    name.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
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

fn loopback_url(raw: &str) -> Result<reqwest::Url> {
    if raw.len() > 8192 {
        bail!("URL 过长");
    }
    let mut url = reqwest::Url::parse(raw)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("只允许无用户凭据的 HTTP(S) URL");
    }
    let host = url.host_str().unwrap_or("").trim_matches(['[', ']']);
    let allowed = if host == "localhost" {
        url.set_host(Some("127.0.0.1"))?;
        true
    } else {
        host.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    };
    if !allowed {
        bail!("http_get 仅允许 localhost、127.0.0.0/8 或 ::1；禁止任意域名和非回环地址");
    }
    url.set_fragment(None);
    Ok(url)
}

async fn http_get(url: reqwest::Url) -> Result<Value> {
    use futures_util::StreamExt;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(3))
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let response = client.get(url.clone()).send().await.context(
        "访问本机 URL 失败；请确认服务位于 r-agent 所在主机，而非另一台浏览器主机或容器",
    )?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let remaining = OUTPUT_LIMIT.saturating_sub(bytes.len());
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if chunk.len() >= remaining {
            truncated = true;
            break;
        }
    }
    Ok(
        json!({"url":url.as_str(),"status":status,"content_type":content_type,"body":String::from_utf8_lossy(&bytes),"truncated":truncated}),
    )
}

async fn shell(root: &Path, command: &str) -> Result<Value> {
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.args([
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/tmp",
        "--ro-bind",
        "/usr",
        "/usr",
        "--symlink",
        "usr/bin",
        "/bin",
        "--ro-bind-try",
        "/lib",
        "/lib",
        "--ro-bind-try",
        "/lib64",
        "/lib64",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ])
    .arg("--bind")
    .arg(root)
    .arg(root)
    .arg("--chdir")
    .arg(root)
    .args(["--", "/bin/sh", "-c"])
    .arg(command)
    .env_clear()
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    // bwrap is the containment boundary; no fallback to unsandboxed host shell.
    unsafe {
        cmd.pre_exec(|| {
            for (resource, limit) in [
                (libc::RLIMIT_CPU, 30),
                (libc::RLIMIT_FSIZE, 16 * 1024 * 1024),
                (libc::RLIMIT_AS, 1024 * 1024 * 1024),
            ] {
                let limits = libc::rlimit {
                    rlim_cur: limit,
                    rlim_max: limit,
                };
                if libc::setrlimit(resource, &limits) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .context("沙箱启动失败，需要 Linux bubblewrap；禁止无沙箱回退")?;
    let stdout = child.stdout.take().context("缺少 stdout")?;
    let stderr = child.stderr.take().context("缺少 stderr")?;
    let collect = async move {
        let read = |stream: Box<dyn tokio::io::AsyncRead + Unpin + Send>| async move {
            let mut bytes = Vec::new();
            stream
                .take(OUTPUT_LIMIT as u64 + 1)
                .read_to_end(&mut bytes)
                .await?;
            Ok::<_, std::io::Error>(bytes)
        };
        let (stdout, stderr, status) =
            tokio::try_join!(read(Box::new(stdout)), read(Box::new(stderr)), child.wait())?;
        Ok::<_, anyhow::Error>(
            json!({"exit_code":status.code(),"stdout":String::from_utf8_lossy(&stdout[..stdout.len().min(OUTPUT_LIMIT)]),"stderr":String::from_utf8_lossy(&stderr[..stderr.len().min(OUTPUT_LIMIT)]),"truncated":stdout.len()>OUTPUT_LIMIT || stderr.len()>OUTPUT_LIMIT}),
        )
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), collect)
        .await
        .context("Shell 执行超过 30 秒，进程已停止；可能已产生部分工作区变更")?
}

#[cfg(test)]
mod tests {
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
        execute(plan, &policy).await.unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "new\n"
        );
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
