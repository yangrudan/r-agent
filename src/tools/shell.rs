//! Bubblewrap 沙箱内执行 Shell；无沙箱时拒绝，不回退宿主 Shell。
use super::OUTPUT_LIMIT;
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{path::Path, process::Stdio};
use tokio::{io::AsyncReadExt, process::Command};

pub(super) async fn shell(root: &Path, command: &str, timeout_secs: u64) -> Result<Value> {
    let mut cmd = Command::new("/usr/bin/bwrap");
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    cmd.args([
        "--unshare-all",
        "--share-net",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
        "--setenv",
        "PATH",
        &path,
        "--setenv",
        "HOME",
        &home,
        "--setenv",
        "XDG_CACHE_HOME",
        "/tmp/.cache",
        "--setenv",
        "PYTHONDONTWRITEBYTECODE",
        "1",
        "--ro-bind",
        "/",
        "/",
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
    // Stop on a failed command or pipeline instead of reporting the status of
    // an unrelated final `cat`, `head`, or `echo` as the whole script's status.
    .args(["--", "/bin/bash", "-e", "-o", "pipefail", "-c"])
    .arg(command)
    .env_clear()
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    // Protect control metadata after the writable workspace mount.
    let mut protected = Vec::new();
    for name in [".git", ".r-agent"] {
        let target = root.join(name);
        if target.exists() { protected.push(target); }
    }
    // Insert mounts before the command separator by rebuilding arguments.
    let arguments: Vec<_> = cmd.as_std().get_args().map(|v| v.to_os_string()).collect();
    let separator = arguments.iter().position(|v| v == "--").context("missing sandbox separator")?;
    let mut replacement = Command::new("/usr/bin/bwrap");
    replacement.args(&arguments[..separator]);
    for target in &protected { replacement.arg("--ro-bind").arg(target).arg(target); }
    replacement.args(&arguments[separator..]).env_clear().stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    cmd = replacement;
    // bwrap is the containment boundary; no fallback to unsandboxed host shell.
    unsafe {
        cmd.pre_exec(move || {
            for (resource, limit) in [
                (libc::RLIMIT_CPU, timeout_secs + 10),
                (libc::RLIMIT_FSIZE, 1024 * 1024 * 1024),
                (libc::RLIMIT_AS, 8 * 1024 * 1024 * 1024),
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
    tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), collect)
        .await
        .with_context(|| format!("Shell 执行超过 {timeout_secs} 秒，进程已停止；可能已产生部分工作区变更"))?
}
