use super::{
    analysis,
    store::{self, Store, ToolRun},
    ImportEntry,
};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Adapter {
    name: String,
    program: PathBuf,
    args: Vec<String>,
    #[serde(default = "timeout")]
    timeout_secs: u64,
}
fn timeout() -> u64 {
    120
}

/// The user selects this configuration explicitly at the CLI. The model cannot
/// choose programs or arguments. No shell interpolation, network or host writes.
pub async fn run(store: &mut Store, path: &Path) -> Result<()> {
    let bytes = store::read_small(path, 64 * 1024)?;
    let config: Adapter = serde_json::from_slice(&bytes)?;
    if config.name.trim().is_empty()
        || config.name.len() > 128
        || !config.program.is_absolute()
        || !(1..=600).contains(&config.timeout_secs)
        || config.args.len() > 64
    {
        bail!("分析器要求 name、绝对 program 路径、最多64个固定参数及1..600秒超时");
    }
    let program = config.program.canonicalize()?;
    if !program.is_file() {
        bail!("分析器 program 必须是文件");
    }
    let output = tempfile::tempdir()?;
    let input = tempfile::tempdir()?;
    let manifest = input.path().join("case.json");
    let materials: Vec<_> = store
        .case
        .materials
        .iter()
        .map(|m| json!({"metadata":m,"path":format!("/tmp/input/{}", m.sha256)}))
        .collect();
    store::atomic(
        &manifest,
        &serde_json::to_vec(
            &json!({"job":store.case.job,"run":store.case.run,"materials":materials}),
        )?,
    )?;
    let args: Vec<_> = config
        .args
        .iter()
        .map(|a| {
            a.replace("{input}", "/tmp/case.json")
                .replace("{output}", "/tmp/output")
        })
        .collect();
    let started = store::now();
    let index = store.case.tool_runs.len();
    store.case.tool_runs.push(ToolRun {
        name: config.name,
        started_at: started,
        status: "running".into(),
        detail: format!(
            "program={}; args={}; config_sha256={}; timeout={}s",
            program.display(),
            serde_json::to_string(&args)?,
            store::digest(&bytes),
            config.timeout_secs
        ),
    });
    store.save()?;
    eprintln!(
        "执行固定分析器：{} {}（无网络，只有 /tmp/output 可持久写入）",
        program.display(),
        serde_json::to_string(&args)?
    );
    let result = async {
        let mut command = Command::new("/usr/bin/bwrap");
        command.args(["--unshare-all", "--die-with-parent", "--new-session", "--clearenv", "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--setenv", "PATH", "/usr/local/bin:/usr/bin:/bin", "--setenv", "HOME", "/tmp", "--setenv", "PYTHONDONTWRITEBYTECODE", "1"])
            .arg("--ro-bind").arg(store.dir.join("blobs")).arg("/tmp/input")
            .arg("--ro-bind").arg(&manifest).arg("/tmp/case.json")
            .arg("--bind").arg(output.path()).arg("/tmp/output")
            .args(["--chdir", "/tmp/output", "--"]).arg(&program).args(&args)
            .env_clear().stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        let cpu = config.timeout_secs + 10;
        unsafe {
            command.pre_exec(move || {
                for (resource, limit) in [(libc::RLIMIT_CPU, cpu), (libc::RLIMIT_FSIZE, 1024*1024*1024), (libc::RLIMIT_AS, 4*1024*1024*1024)] {
                    let limits = libc::rlimit { rlim_cur: limit, rlim_max: limit };
                    if libc::setrlimit(resource, &limits) != 0 { return Err(std::io::Error::last_os_error()); }
                }
                Ok(())
            });
        }
        let mut child = command.spawn().context("需要 Bubblewrap；禁止无沙箱回退")?;
        let mut discard = |_| {};
        let captured = tokio::select! {
            result = tokio::time::timeout(std::time::Duration::from_secs(config.timeout_secs), crate::tools::shell::collect(&mut child, &mut discard)) => result.context("分析器超时，已终止；不导入部分输出")??,
            _ = tokio::signal::ctrl_c() => bail!("分析器已取消，未导入部分输出"),
        };
        store::atomic(&store.dir.join("history").join(format!("adapter-{started}.json")), &serde_json::to_vec_pretty(&json!({"config":serde_json::from_slice::<serde_json::Value>(&bytes)?,"result":captured}))?)?;
        if captured["exit_code"] != 0 { bail!("分析器失败：{}", captured["stderr"]); }
        // A wrapper must explicitly enumerate its products. Successful exit alone
        // is not a successful analysis, and symlinks cannot escape /tmp/output.
        let mut entries: Vec<ImportEntry> = serde_json::from_slice(&store::read_small(&output.path().join("manifest.json"), 8*1024*1024)?)?;
        if entries.is_empty() { bail!("分析器 manifest.json 没有产物"); }
        for entry in &mut entries {
            if entry.path.is_absolute() || entry.path.components().any(|c| !matches!(c, std::path::Component::Normal(_) | std::path::Component::CurDir)) { bail!("产物路径必须位于 /tmp/output 内"); }
            entry.path = output.path().join(&entry.path);
            if !entry.path.canonicalize()?.starts_with(output.path()) { bail!("产物逃逸 /tmp/output"); }
            if !std::fs::symlink_metadata(&entry.path)?.is_file() { bail!("产物必须是普通文件"); }
        }
        let run = store.case.run.clone();
        let count = store.import(&run, &format!("adapter-{started}"), entries)?;
        Ok(count)
    }.await;
    match result {
        Ok(count) => {
            store.case.tool_runs[index].status = "succeeded".into();
            store.case.tool_runs[index]
                .detail
                .push_str(&format!("; imported={count}"));
            analysis::analyze(store)?;
            Ok(())
        }
        Err(error) => {
            store.case.tool_runs[index].status = "failed".into();
            store.case.tool_runs[index]
                .detail
                .push_str(&format!("; error={error:#}"));
            store.save()?;
            Err(error)
        }
    }
}
