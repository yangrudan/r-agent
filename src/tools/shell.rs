//! Bubblewrap 沙箱内执行 Shell；无沙箱时拒绝，不回退宿主 Shell。
use super::{OutputChunk, OutputStream, OUTPUT_LIMIT};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{path::Path, process::Stdio};
use tokio::{io::AsyncReadExt, process::Command};

pub(super) async fn shell(root: &Path, command: &str, timeout_secs: u64, output: &mut (dyn FnMut(OutputChunk) + Send)) -> Result<Value> {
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
    tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), collect(&mut child, output))
        .await
        .with_context(|| format!("Shell 执行超过 {timeout_secs} 秒，进程已停止；可能已产生部分工作区变更"))?
}

#[derive(Default)]
struct Capture { bytes: Vec<u8>, pending: Vec<u8>, truncated: bool }
impl Capture {
    fn push(&mut self, bytes: &[u8], stream: OutputStream, output: &mut (dyn FnMut(OutputChunk) + Send)) {
        let remaining = OUTPUT_LIMIT - self.bytes.len();
        let accepted = &bytes[..bytes.len().min(remaining)];
        self.bytes.extend_from_slice(accepted);
        self.pending.extend_from_slice(accepted);
        self.flush(false, stream, output);
        if bytes.len() > remaining && !self.truncated {
            self.truncated = true;
            self.flush(true, stream, output);
            output(OutputChunk { stream, text: "\n[该通道输出超过32 KiB，后续持续排空但不再显示或保存]\n".into() });
        }
    }
    fn flush(&mut self, eof: bool, stream: OutputStream, output: &mut (dyn FnMut(OutputChunk) + Send)) {
        let mut text = String::new();
        while !self.pending.is_empty() {
            match std::str::from_utf8(&self.pending) {
                Ok(valid) => { text.push_str(valid); self.pending.clear(); }
                Err(error) => {
                    let valid = error.valid_up_to();
                    text.push_str(std::str::from_utf8(&self.pending[..valid]).expect("valid UTF-8 prefix"));
                    self.pending.drain(..valid);
                    if let Some(invalid) = error.error_len() {
                        text.push('\u{fffd}'); self.pending.drain(..invalid);
                    } else if eof {
                        text.push('\u{fffd}'); self.pending.clear();
                    } else { break; }
                }
            }
        }
        if !text.is_empty() { output(OutputChunk { stream, text }); }
    }
}

/// Drain both pipes to EOF even after capture limits, so producers never SIGPIPE
/// merely because the UI stopped retaining output. No line buffering is required.
pub(crate) async fn collect(child: &mut tokio::process::Child, output: &mut (dyn FnMut(OutputChunk) + Send)) -> Result<Value> {
    let mut stdout = child.stdout.take().context("缺少 stdout")?;
    let mut stderr = child.stderr.take().context("缺少 stderr")?;
    let (mut out, mut err) = (Capture::default(), Capture::default());
    let (mut out_buf, mut err_buf) = ([0u8; 4096], [0u8; 4096]);
    let (mut out_eof, mut err_eof, mut status) = (false, false, None);
    while !out_eof || !err_eof || status.is_none() {
        tokio::select! {
            count = stdout.read(&mut out_buf), if !out_eof => {
                let count = count?;
                if count == 0 { out_eof = true; out.flush(true, OutputStream::Stdout, output); }
                else { out.push(&out_buf[..count], OutputStream::Stdout, output); }
            }
            count = stderr.read(&mut err_buf), if !err_eof => {
                let count = count?;
                if count == 0 { err_eof = true; err.flush(true, OutputStream::Stderr, output); }
                else { err.push(&err_buf[..count], OutputStream::Stderr, output); }
            }
            result = child.wait(), if status.is_none() => { status = Some(result?); }
        }
    }
    Ok(json!({"exit_code":status.context("缺少退出状态")?.code(),
        "stdout":String::from_utf8_lossy(&out.bytes), "stderr":String::from_utf8_lossy(&err.bytes),
        "truncated":out.truncated || err.truncated}))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utf8_across_chunks_and_invalid_tail() {
        let mut capture = Capture::default(); let mut text = String::new();
        let mut output = |chunk: OutputChunk| text.push_str(&chunk.text);
        capture.push(&[0xe4], OutputStream::Stdout, &mut output);
        capture.push(&[0xb8, 0xad, 0xf0], OutputStream::Stdout, &mut output);
        capture.flush(true, OutputStream::Stdout, &mut output);
        assert_eq!(text, "中�");
    }
    #[tokio::test]
    async fn output_arrives_before_exit_and_drains_both_large_pipes() {
        // Test the pipe collector with a fixture subprocess, never a production fallback.
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("gate");
        let mut child = Command::new("/bin/bash").args(["-c", "printf early; printf warning >&2; while [ ! -e \"$1\" ]; do sleep 0.01; done; head -c 200000 /dev/zero | tr '\\0' x; head -c 200000 /dev/zero | tr '\\0' y >&2", "fixture"]).arg(&gate)
            .stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let mut early = false; let mut warned = false;
        let value = tokio::time::timeout(std::time::Duration::from_secs(5), collect(&mut child, &mut |chunk| {
            if chunk.stream == OutputStream::Stdout && chunk.text.contains("early") { early = true; std::fs::write(&gate, "continue").unwrap(); }
            if chunk.stream == OutputStream::Stderr && chunk.text.contains("warning") { warned = true; }
        })).await.unwrap().unwrap();
        assert!(early && warned); assert_eq!(value["exit_code"], 0);
        assert_eq!(value["stdout"].as_str().unwrap().len(), OUTPUT_LIMIT);
        assert_eq!(value["stderr"].as_str().unwrap().len(), OUTPUT_LIMIT);
        assert_eq!(value["truncated"], true);
    }
}
