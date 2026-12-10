//! Offline training incident runtime. The model never receives a general shell.
mod adapter;
mod analysis;
mod reasoning;
mod store;

use anyhow::{bail, Result};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Subcommand)]
pub enum Command {
    /// 离线训练 Hang 诊断：导入、分析、续诊和证据报告
    Diagnose(DiagnoseArgs),
}

#[derive(Clone, Args)]
pub struct DiagnoseArgs {
    #[command(subcommand)]
    pub action: Action,
}

#[derive(Clone, Subcommand)]
pub enum Action {
    /// 创建案件，绑定唯一训练运行；时间窗口保留原文，不猜测时区
    New {
        #[arg(long)]
        job: String,
        #[arg(long)]
        run: String,
        #[arg(long)]
        symptom: String,
        #[arg(long)]
        window: Option<String>,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        expected_ranks: Option<u32>,
    },
    /// 导入本地文件或目录；一个批次共享显式元数据，不从文件名猜 rank
    Import {
        case: String,
        paths: Vec<PathBuf>,
        #[arg(long)]
        run: String,
        #[arg(long)]
        batch: String,
        #[arg(long, value_enum, default_value = "log")]
        kind: Kind,
        #[arg(long)]
        rank: Option<u32>,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        captured_at: Option<String>,
        #[arg(long)]
        group: Option<String>,
        /// JSON 数组，每项含 path、kind，可含 rank/host/captured_at/group
        #[arg(long, conflicts_with = "paths")]
        manifest: Option<PathBuf>,
    },
    /// 本地流式扫描与堆栈归组，不调用模型
    Analyze {
        case: String,
    },
    /// 在已有材料上运行有界模型诊断；支持补充材料后续诊
    Run {
        case: String,
    },
    /// 查看结构化案件或 Markdown 报告
    Show {
        case: String,
        #[arg(long)]
        json: bool,
    },
    /// 按材料 ID 和行号读取原始证据
    Evidence {
        case: String,
        material: String,
        #[arg(long, default_value = "1")]
        start: usize,
        #[arg(long, default_value = "40")]
        lines: usize,
    },
    /// 执行用户显式选择的固定参数分析器（Bubblewrap 内，无网络）
    Adapter {
        case: String,
        #[arg(long)]
        config: PathBuf,
    },
    List,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, ValueEnum, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Log,
    Stack,
    Report,
    Image,
    Topology,
    Flamegraph,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportEntry {
    pub path: PathBuf,
    pub kind: Kind,
    #[serde(default)]
    pub rank: Option<u32>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub captured_at: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

pub async fn command(config: &crate::config::Config, args: DiagnoseArgs) -> Result<()> {
    let root = store::root(&config.workspace)?;
    match args.action {
        Action::New {
            job,
            run,
            symptom,
            window,
            expected_ranks,
        } => {
            let case = store::create(&root, job, run, symptom, window, expected_ranks)?;
            println!("{}", case.id);
        }
        Action::List => {
            for id in store::list(&root)? {
                println!("{id}");
            }
        }
        action => {
            let id = match &action {
                Action::Import { case, .. }
                | Action::Analyze { case }
                | Action::Run { case }
                | Action::Show { case, .. }
                | Action::Evidence { case, .. }
                | Action::Adapter { case, .. } => case,
                _ => unreachable!(),
            };
            let mut store = store::Store::open(&root, id)?;
            match action {
                Action::Import {
                    paths,
                    run,
                    batch,
                    kind,
                    rank,
                    host,
                    captured_at,
                    group,
                    manifest,
                    ..
                } => {
                    let entries = if let Some(path) = manifest {
                        let mut entries: Vec<ImportEntry> =
                            serde_json::from_slice(&store::read_small(&path, 8 * 1024 * 1024)?)?;
                        let parent = path.parent().unwrap_or(std::path::Path::new("."));
                        for entry in &mut entries {
                            if entry.path.is_relative() {
                                entry.path = parent.join(&entry.path);
                            }
                        }
                        entries
                    } else {
                        paths
                            .into_iter()
                            .map(|path| ImportEntry {
                                path,
                                kind,
                                rank,
                                host: host.clone(),
                                captured_at: captured_at.clone(),
                                group: group.clone(),
                            })
                            .collect()
                    };
                    if entries.is_empty() {
                        bail!("请指定材料路径或 --manifest");
                    }
                    let count = store.import(&run, &batch, entries)?;
                    println!("已导入 {count} 份新材料；案件 {}", store.case.id);
                }
                Action::Analyze { .. } => {
                    analysis::analyze(&mut store)?;
                    println!("{}", store.report_path().display());
                }
                Action::Run { .. } => {
                    if store.case.scans.is_empty() || store.case.status == "needs_analysis" {
                        analysis::analyze(&mut store)?;
                    }
                    let result = tokio::select! {
                        result = tokio::time::timeout(std::time::Duration::from_secs(config.task_timeout), reasoning::run(config, &mut store)) => {
                            result.unwrap_or_else(|_| Err(anyhow::anyhow!("诊断达到任务时限")))
                        }
                        _ = tokio::signal::ctrl_c() => Err(anyhow::anyhow!("诊断已取消；已完成分析仍保留")),
                    };
                    if let Err(error) = result {
                        store.case.status = "incomplete".into();
                        store.case.last_error = Some(format!("{error:#}"));
                        store.save()?;
                        return Err(error);
                    }
                    println!("{}", store.report_path().display());
                }
                Action::Show { json, .. } => {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&store.case)?);
                    } else {
                        print!("{}", analysis::markdown(&store.case));
                    }
                }
                Action::Evidence {
                    material,
                    start,
                    lines,
                    ..
                } => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&analysis::read_evidence(
                            &store, &material, start, lines
                        )?)?
                    );
                }
                Action::Adapter { config: path, .. } => {
                    adapter::run(&mut store, &path).await?;
                    println!("{}", store.report_path().display());
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
