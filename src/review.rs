//! Fixed review DAG, dimension-specific report contracts and executor-side isolation.
use crate::{
    config::Config,
    message::{Message, ToolOutcome},
    node_state::{DataType, Input, Output},
    parser::ToolCall,
    tools::{self, Sandbox},
    verification::{self, Check, Fingerprints},
    workflow::{Node, NodeKind, Plan},
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dimension {
    Performance,
    Functional,
    Architecture,
    Synthesis,
}
impl Dimension {
    pub fn name(self) -> &'static str {
        match self {
            Self::Performance => "performance",
            Self::Functional => "functional",
            Self::Architecture => "architecture",
            Self::Synthesis => "synthesis",
        }
    }
    fn task(self) -> &'static str {
        match self {
        Self::Performance=>"分析CPU/内存/IO/并发/延迟路径。每条发现details必须含resource(cpu/memory/io/concurrency/latency)、mechanism、validation_plan。不能把静态推断说成已测量的性能结果。",
        Self::Functional=>"分析输入校验、边界条件、错误处理与行为正确性。每条发现details必须含scenario、expected_behavior、observed_behavior，说明可触发场景。",
        Self::Architecture=>"分析模块边界、依赖方向、耦合与扩展风险。每条发现details必须含boundary、coupling、consequence。",
        Self::Synthesis=>"从dag_inputs.bindings取得三份已验收报告。去重、交叉核实、按影响排序。每个上游dimension:id必须且只能被一个最终发现的source_ids引用，或在dismissed中用source_id和reason明确驳回。需要重新读取支撑最终发现的源码，不能漏掉或发明上游发现。每条最终发现details必须含rationale。输出紧凑：合并重叠问题，优先3-6项最终发现；字段用短句，报告尽量控制在6KiB以内。source_ids仍须完整覆盖每条上游发现，不能为缩短而漏掉。先submit_review提交，再给简短Markdown结论，不重复报告全文。",
    }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Contract {
    pub dimension: Dimension,
    /// Canonical directory used as the sandbox root for this review run.
    pub workspace: PathBuf,
    /// Canonical temporary directory containing this run's JSON reports.
    pub artifact_dir: PathBuf,
    pub root: String,
    pub report: String,
    pub sources: Fingerprints,
    pub truncated: bool,
    pub read_reports: Vec<String>,
}
fn source(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|s| s.to_str()),
        Some(
            "rs" | "py"
                | "js"
                | "jsx"
                | "ts"
                | "tsx"
                | "go"
                | "c"
                | "h"
                | "cpp"
                | "hpp"
                | "cc"
                | "java"
                | "kt"
                | "swift"
                | "cs"
                | "rb"
                | "sh"
                | "r"
                | "R"
                | "lua"
                | "vue"
                | "svelte"
        )
    )
}
fn inspectable(path: &Path) -> bool {
    source(path)
        || matches!(
            path.file_name().and_then(|s| s.to_str()),
            Some(
                "Cargo.toml"
                    | "package.json"
                    | "pyproject.toml"
                    | "go.mod"
                    | "CMakeLists.txt"
                    | "README.md"
            )
        )
}
fn within(path: &str, root: &str) -> bool {
    root == "." || Path::new(path).starts_with(root)
}
impl Contract {
    pub fn validate(&self) -> Result<()> {
        if !self.workspace.is_absolute()
            || !self.workspace.is_dir()
            || self.workspace.canonicalize()? != self.workspace
        {
            bail!("审查工作区必须是已规范化的绝对目录");
        }
        if !self.artifact_dir.is_absolute()
            || !self.artifact_dir.is_dir()
            || self.artifact_dir.canonicalize()? != self.artifact_dir
            || !self.artifact_dir.starts_with(std::env::temp_dir())
        {
            bail!("审查报告目录必须是/tmp下已规范化的绝对目录");
        }
        verification::relative_path(&self.root)?;
        verification::relative_path(&self.report)?;
        let parts: Vec<_> = Path::new(&self.report).components().collect();
        if parts.len() != 3
            || parts[0].as_os_str() != "review-reports"
            || Path::new(&self.report).file_name().and_then(|s| s.to_str())
                != Some(&format!("{}.json", self.dimension.name()))
        {
            bail!("审查报告必须位于review-reports/独立目录/维度.json");
        }
        if self.sources.is_empty()
            || self.sources.len() > 128
            || !self.sources.keys().any(|s| source(Path::new(s)))
        {
            bail!("审查需要1-128个已冻结文件并包含源码");
        }
        for path in self.sources.keys() {
            verification::relative_path(path)?;
            if !within(path, &self.root)
                || !inspectable(Path::new(path))
                || path.starts_with("review-reports/")
            {
                bail!("无效审查源路径：{path}");
            }
        }
        for path in &self.read_reports {
            verification::relative_path(path)?;
            if Path::new(path).parent() != Path::new(&self.report).parent() {
                bail!("审查输入报告不属于同次审查");
            }
        }
        Ok(())
    }
    pub fn artifact_path(&self, logical: &str) -> Option<PathBuf> {
        if logical == self.report || self.read_reports.iter().any(|path| path == logical) {
            Some(self.artifact_dir.join(Path::new(logical).file_name()?))
        } else { None }
    }
    pub fn instructions(&self) -> String {
        let instructions=format!("当前是独立审查节点{}。源码只读；只允许read_file/list_dir/grep_search及写入本节点报告{}。禁止Shell、MCP、联网和修改源码或其他节点报告。{}\n冻结源文件：{}\n固定范围：scope_file_count={}，scope_truncated={}。\n报告只含字段dimension(固定{}),analysis_mode(固定static),runtime_verified(固定false),reviewed_files(实际读取的相对路径数组),scope_file_count(冻结文件总数),scope_truncated(冻结范围是否截断),coverage_complete(只有完整读取全部冻结文件所有行且未截断时才能true),findings(最多12项),dismissed(普通节点必须空),limitations(非空字符串数组，说明静态与覆盖边界),summary(非空字符串)。finding字段：id(ASCII字母数字下划线),title,severity(critical/high/medium/low),confidence(code_evidence/needs_runtime_validation),impact,recommendation,evidence(1-4项path/start_line/end_line),details(维度所需字段),source_ids(普通节点可省略或填[]，汇总必须引用真实上游ID)。每个专门节点优先报告最重要的1-3项，避免冗长重复。所有文字要具体。只允许列出的字段，不添加note等自定义根字段；source_ids仅属于finding内部，不能放在根对象。汇总source_ids使用维度:id；dismissed每项只含source_id和reason。至少实际读取一份源码；所有reviewed_files及证据行段都须真实read_file覆盖。报告最多24KiB；不要用文档或grep代替源码证据。先完成报告，再以Markdown向用户解释关键发现。",self.dimension.name(),self.report,self.dimension.task(),serde_json::to_string(&self.sources.keys().collect::<Vec<_>>()).expect("source paths"),self.sources.len(),self.truncated,self.dimension.name());
        let example = json!({"dimension":self.dimension,"analysis_mode":"static","runtime_verified":false,"scope_file_count":self.sources.len(),"scope_truncated":self.truncated,"coverage_complete":false,"reviewed_files":[],"findings":[],"dismissed":[],"limitations":["静态审查；未执行测试或基准；未读范围不代表无问题"],"summary":"填写基于实际证据的审查总结"});
        let origin = if self.dimension == Dimension::Synthesis {
            "本节点为汇总：每条finding.source_ids必须引用dag_inputs里的上游dimension:id。"
        } else {
            "本节点独立且没有上游：每条finding.source_ids必须是空数组[]，dismissed必须是空数组[]；禁止引用本节点自己的ID或其他任何来源。"
        };
        format!("{instructions}\n{origin}\n优先使用专用工具submit_review：{{\"type\":\"tool_call\",\"name\":\"submit_review\",\"arguments\":{{\"report\":报告JSON对象}}}}。工具调用必须使用这个单一JSON对象协议，禁止DSML/XML标签。report是对象而非JSON字符串，客户端选择报告路径并写入。完整报告根对象示例：{example}。reviewed_files和evidence.path必须逐字复制冻结清单中的相对路径，不得省略Python包目录。执行器可能已经提供若干read_file真实预读结果，先使用这些证据，需要更多代码时再调用read_file；不要声称未提供的文件已读。")
    }
}

/// Use Git's NUL-delimited paths; never execute repository hooks or external diff drivers.
fn changed_paths(workspace: &Path) -> BTreeSet<std::path::PathBuf> {
    let mut paths = BTreeSet::new();
    for args in [vec!["diff", "--no-ext-diff", "--name-only", "-z"], vec!["diff", "--cached", "--no-ext-diff", "--name-only", "-z"], vec!["ls-files", "--others", "--exclude-standard", "-z"]] {
        if let Ok(output) = std::process::Command::new("git").args(args).current_dir(workspace).output() {
            if output.status.success() {
                for path in output.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
                    if let Ok(path) = std::str::from_utf8(path) {
                        let full = workspace.join(path);
                        if inspectable(&full) { paths.insert(full); }
                    }
                }
            }
        }
    }
    paths
}
fn priority(path: &Path, changed: &BTreeSet<std::path::PathBuf>) -> u8 {
    if changed.iter().any(|p| p == path || p.starts_with(path)) { 0 }
    else if changed.iter().any(|p| p.parent().is_some_and(|parent| path.starts_with(parent))) { 1 }
    else { 2 }
}

pub fn create(config: &Config, target: &str) -> Result<Plan> {
    let current_workspace = config.workspace.canonicalize()?;
    let selected = Path::new(target);
    let selected = if selected.is_absolute() {
        selected.to_path_buf()
    } else {
        current_workspace.join(selected)
    }
    .canonicalize()
    .context("审查路径不存在")?;
    let workspace = if selected.is_dir() {
        selected.clone()
    } else {
        selected.parent().context("审查文件没有父目录")?.to_path_buf()
    };
    let root = selected
        .strip_prefix(&workspace)?
        .to_str()
        .context("路径不是UTF-8")?;
    let root = if root.is_empty() { "." } else { root }.to_owned();
    verification::relative_path(&root)?;
    let changed = changed_paths(&workspace);
    let mut pending = vec![selected];
    let mut paths = Vec::new();
    let mut bytes = 0u64;
    let mut visited = 0;
    let mut truncated = false;
    while let Some(path) = pending.pop() {
        visited += 1;
        if visited > 4096 {
            truncated = true;
            break;
        }
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            let mut children = fs::read_dir(&path)?.collect::<std::io::Result<Vec<_>>>()?;
            children.sort_by_key(|e| (priority(&e.path(), &changed), e.file_name()));
            for child in children.into_iter().rev() {
                let name = child.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.')
                    || matches!(
                        name.as_ref(),
                        "target"
                            | "node_modules"
                            | "vendor"
                            | "dist"
                            | "build"
                            | "__pycache__"
                            | "review-reports"
                            | "venv"
                    )
                {
                    continue;
                }
                pending.push(child.path());
            }
        } else if metadata.is_file() && inspectable(&path) && metadata.len() > 0 {
            if paths.len() >= 128 || bytes + metadata.len() > 8 * 1024 * 1024 {
                truncated = true;
                continue;
            }
            if metadata.len() > 1024 * 1024 {
                truncated = true;
                continue;
            }
            bytes += metadata.len();
            paths.push(
                path.strip_prefix(&workspace)?
                    .to_str()
                    .context("路径不是UTF-8")?
                    .to_owned(),
            );
        }
    }
    if !paths.iter().any(|p| source(Path::new(p))) {
        bail!("目标中没有可审查的源码文件");
    }
    let mut review_config = config.clone();
    review_config.workspace = workspace.clone();
    let sandbox = Sandbox::new(&review_config)?;
    let fingerprints = verification::capture(&sandbox, &paths)?;
    let base = std::env::temp_dir().join("r-agent-review");
    if base
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        bail!("review-reports不能是符号链接");
    }
    fs::create_dir_all(&base)?;
    if base.canonicalize()? != base {
        bail!("审查输出目录不能经过符号链接");
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let run = format!(
        "{}-{}-{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    fs::create_dir(base.join(&run))?;
    let artifact_dir = base.join(&run).canonicalize()?;
    let dimensions = [
        Dimension::Performance,
        Dimension::Functional,
        Dimension::Architecture,
        Dimension::Synthesis,
    ];
    let reports: BTreeMap<_, _> = dimensions
        .iter()
        .map(|d| (d.name(), format!("review-reports/{run}/{}.json", d.name())))
        .collect();
    let nodes = dimensions
        .into_iter()
        .map(|dimension| {
            let synthesis = dimension == Dimension::Synthesis;
            let contract = Contract {
                dimension,
                workspace: workspace.clone(),
                artifact_dir: artifact_dir.clone(),
                root: root.clone(),
                report: reports[dimension.name()].clone(),
                sources: fingerprints.clone(),
                truncated,
                read_reports: if synthesis {
                    reports
                        .iter()
                        .filter(|(d, _)| **d != "synthesis")
                        .map(|(_, p)| p.clone())
                        .collect()
                } else {
                    vec![]
                },
            };
            Node {
                id: format!("review_{}", dimension.name()),
                task: format!(
                    "独立{}审查，目标{}；按固定合同写入{}。{}",
                    dimension.name(),
                    root,
                    contract.report,
                    dimension.task()
                ),
                kind: NodeKind::Review,
                depends_on: if synthesis {
                    vec![
                        "review_performance".into(),
                        "review_functional".into(),
                        "review_architecture".into(),
                    ]
                } else {
                    vec![]
                },
                acceptance: vec![
                    Check::Json {
                        path: contract.report.clone(),
                        pointer: "/dimension".into(),
                        equals: json!(dimension.name()),
                    },
                    Check::Json {
                        path: contract.report.clone(),
                        pointer: "/analysis_mode".into(),
                        equals: json!("static"),
                    },
                    Check::Json {
                        path: contract.report.clone(),
                        pointer: "/runtime_verified".into(),
                        equals: json!(false),
                    },
                ],
                outputs: BTreeMap::from([(
                    "report".into(),
                    Output {
                        path: contract.report.clone(),
                        pointer: "".into(),
                        value_type: DataType::Object,
                    },
                )]),
                inputs: if synthesis {
                    ["performance", "functional", "architecture"]
                        .into_iter()
                        .map(|name| {
                            (
                                name.into(),
                                Input {
                                    node: format!("review_{name}"),
                                    output: "report".into(),
                                    value_type: DataType::Object,
                                },
                            )
                        })
                        .collect()
                } else {
                    BTreeMap::new()
                },
                review: Some(contract),
            }
        })
        .collect();
    let mut plan=Plan{goal:format!("静态多维审查{root}；源码只读，性能/功能/架构分别执行，汇总核实；运行验证未执行。冻结{}个文件，范围{}。",fingerprints.len(),if truncated{"受预算截断"}else{"已枚举"}),nodes};
    plan.apply_policy(&config.required_node_checks)?;
    plan.validate_executable()?;
    Ok(plan)
}

pub fn validate_plan(plan: &Plan) -> Result<()> {
    if !plan
        .nodes
        .iter()
        .any(|n| n.review.is_some() || matches!(n.kind, NodeKind::Review))
    {
        return Ok(());
    }
    if plan.nodes.len() != 4 {
        bail!("审查DAG必须有三个维度节点和一个汇总节点");
    }
    let mut dimensions = BTreeSet::new();
    let first = plan.nodes[0].review.as_ref().context("审查节点缺少合同")?;
    for node in &plan.nodes {
        let c = node.review.as_ref().context("审查节点缺少合同")?;
        c.validate()?;
        if !matches!(node.kind, NodeKind::Review)
            || !dimensions.insert(c.dimension.name())
            || node.id != format!("review_{}", c.dimension.name())
            || c.sources != first.sources
            || c.root != first.root
            || c.truncated != first.truncated
            || Path::new(&c.report).parent() != Path::new(&first.report).parent()
        {
            bail!("审查节点身份、范围或输出不一致");
        }
        let output = node
            .outputs
            .get("report")
            .context("审查节点缺少结构化report输出")?;
        if output.path != c.report
            || !output.pointer.is_empty()
            || output.value_type != DataType::Object
            || node.outputs.len() != 1
        {
            bail!("审查report输出合同无效");
        }
        if c.dimension == Dimension::Synthesis {
            let expected: BTreeSet<_> = [
                "review_performance",
                "review_functional",
                "review_architecture",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            if node.depends_on.iter().cloned().collect::<BTreeSet<_>>() != expected
                || node.inputs.len() != 3
            {
                bail!("汇总必须依赖三个审查节点");
            }
            for name in ["performance", "functional", "architecture"] {
                let input = node.inputs.get(name).context("汇总缺少输入绑定")?;
                if input.node != format!("review_{name}")
                    || input.output != "report"
                    || input.value_type != DataType::Object
                {
                    bail!("汇总输入绑定无效");
                }
            }
            let reports: BTreeSet<_> = plan
                .nodes
                .iter()
                .filter_map(|n| n.review.as_ref())
                .filter(|r| r.dimension != Dimension::Synthesis)
                .map(|r| r.report.clone())
                .collect();
            if c.read_reports.iter().cloned().collect::<BTreeSet<_>>() != reports {
                bail!("汇总报告读取范围无效");
            }
        } else if !node.depends_on.is_empty()
            || !node.inputs.is_empty()
            || !c.read_reports.is_empty()
        {
            bail!("三个审查维度必须独立执行");
        }
    }
    Ok(())
}

pub fn authorize(c: &Contract, sandbox: &Sandbox, call: &ToolCall) -> Result<()> {
    c.validate()?;
    if call.name == "submit_review" {
        let content = submission(&call.arguments)?;
        let report: Report = serde_json::from_str(&content)?;
        if report.dimension != c.dimension || report.analysis_mode != "static" || report.runtime_verified {
            bail!("提交前检查：dimension必须为{}，analysis_mode=static，runtime_verified=false", c.dimension.name());
        }
        if c.dimension != Dimension::Synthesis && (!report.dismissed.is_empty() || report.findings.iter().any(|f| !f.source_ids.is_empty())) {
            bail!("独立审查没有上游：每条finding.source_ids必须为[]，根dismissed必须为[]；不要填本节点自己的ID。请修改后重新submit_review");
        }
        return Ok(());
    }
    if !matches!(
        call.name.as_str(),
        "read_file" | "list_dir" | "grep_search" | "write_file" | "edit_file"
    ) {
        bail!(
            "review模式禁止{}；仅允许读取审查范围与写入本节点报告",
            call.name
        );
    }
    let writing = matches!(call.name.as_str(), "write_file" | "edit_file");
    let path = call.arguments["path"].as_str().unwrap_or(".");
    let resolved = sandbox.resolve(path, writing)?;
    if c.artifact_path(path).as_ref() == Some(&resolved) {
        if writing && path != c.report { bail!("review只能写本节点报告{}", c.report); }
        return Ok(());
    }
    let relative = resolved
        .strip_prefix(&sandbox.root)
        .context("review禁止读取工作区外部")?
        .to_str()
        .context("路径不是UTF-8")?;
    if writing {
        if relative != c.report {
            bail!("review只能写本节点报告{}，禁止修改源码或其他报告", c.report);
        }
    } else if call.name == "list_dir" || (call.name == "grep_search" && resolved.is_dir()) {
        if !within(relative, &c.root) {
            bail!("路径不在审查目录中");
        }
    } else if !c.sources.contains_key(relative)
        && relative != c.report
        && !c.read_reports.iter().any(|p| p == relative)
    {
        bail!("文件不在冻结审查清单或本节点输入报告中：{relative}");
    }
    Ok(())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submission {
    report: serde_json::Value,
}
pub fn submission(arguments: &serde_json::Value) -> Result<String> {
    let submission: Submission =
        serde_json::from_value(arguments.clone()).context("submit_review只接受report对象")?;
    if let Some(findings) = submission.report.get("findings").and_then(|v| v.as_array()) {
        for (index, finding) in findings.iter().enumerate() {
            let _: Finding = serde_json::from_value(finding.clone()).with_context(|| format!("report.findings[{index}]字段或类型错误；source_ids如提供必须是数组，普通节点可省略或填[]，汇总必须引用真实上游；不要把source_ids放在报告根对象"))?;
        }
    }
    let _: Report = serde_json::from_value(submission.report.clone())
        .context("report根对象字段或类型不符合审查合同")?;
    let content = submission.report.to_string();
    if content.len() > 24 * 1024 {
        bail!("审查报告超过24KiB");
    }
    Ok(content)
}

/// Repair a common model error where a Python package directory is omitted from
/// a reviewed/evidence path. Only an unambiguous frozen-source match is used.
pub fn normalize_submission_paths(c: &Contract, arguments: &serde_json::Value) -> Result<serde_json::Value> {
    let mut value = arguments.clone();
    let report = value
        .get_mut("report")
        .and_then(serde_json::Value::as_object_mut)
        .context("submit_review只接受report对象")?;
    let normalize = |path: &str| -> String {
        if c.sources.contains_key(path) {
            return path.to_owned();
        }
        let requested = Path::new(path);
        let Some(parent) = requested.parent() else { return path.to_owned(); };
        let Some(file_name) = requested.file_name() else { return path.to_owned(); };
        let mut matches = c.sources.keys().filter(|candidate| {
            let candidate = Path::new(candidate.as_str());
            candidate.starts_with(parent) && candidate.file_name() == Some(file_name)
        });
        let Some(first) = matches.next() else { return path.to_owned(); };
        if matches.next().is_some() { path.to_owned() } else { first.clone() }
    };
    if let Some(files) = report.get_mut("reviewed_files").and_then(serde_json::Value::as_array_mut) {
        for file in files {
            if let Some(path) = file.as_str() { *file = json!(normalize(path)); }
        }
    }
    if let Some(findings) = report.get_mut("findings").and_then(serde_json::Value::as_array_mut) {
        for finding in findings {
            let Some(evidence) = finding.get_mut("evidence").and_then(serde_json::Value::as_array_mut) else { continue; };
            for item in evidence {
                let Some(path) = item.get("path").and_then(serde_json::Value::as_str) else { continue; };
                item["path"] = json!(normalize(path));
            }
        }
    }
    Ok(value)
}
pub fn prefetch(config: &Config) -> Result<Vec<Message>> {
    let c = config.review.as_ref().context("缺少review合同")?;
    let sandbox = Sandbox::new(config)?;
    revalidate(c, &sandbox)?;
    let mut paths: Vec<_> = c.sources.keys().collect();
    let changed = changed_paths(&sandbox.root);
    paths.sort_by_key(|p| (priority(&sandbox.root.join(p), &changed), !source(Path::new(p)), (*p).clone()));
    let mut history = Vec::new();
    for path in paths.into_iter().take(6) {
        let call = ToolCall {
            kind: "tool_call".into(),
            name: "read_file".into(),
            arguments: json!({"path":path,"start_line":1,"end_line":200}),
        };
        let tools::Plan::Read(data) = tools::prepare(&sandbox, &call)? else {
            bail!("源码预读未返回只读结果");
        };
        if let Some(t) = &config.trace {
            t.log("review_source_prefetched",json!({"path":path,"start_line":1,"requested_end_line":200,"content_sha256":data["content_sha256"],"next_line":data["next_line"]}));
        }
        history.push(Message::Assistant(serde_json::to_string(&call)?));
        history.push(Message::tool_result(
            "read_file",
            ToolOutcome::Success(data),
        ));
    }
    Ok(history)
}

pub fn revalidate(c: &Contract, sandbox: &Sandbox) -> Result<()> {
    c.validate()?;
    let paths = c.sources.keys().cloned().collect::<Vec<_>>();
    if verification::capture(sandbox, &paths)? != c.sources {
        bail!("审查源码在任务开始后发生变化，旧报告不能继续使用");
    }
    Ok(())
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    path: String,
    start_line: usize,
    end_line: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Finding {
    id: String,
    title: String,
    severity: String,
    confidence: String,
    impact: String,
    recommendation: String,
    evidence: Vec<Evidence>,
    details: BTreeMap<String, String>,
    #[serde(default)]
    source_ids: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dismissed {
    source_id: String,
    reason: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    dimension: Dimension,
    analysis_mode: String,
    runtime_verified: bool,
    scope_file_count: usize,
    scope_truncated: bool,
    coverage_complete: bool,
    reviewed_files: Vec<String>,
    findings: Vec<Finding>,
    dismissed: Vec<Dismissed>,
    limitations: Vec<String>,
    summary: String,
}
fn text(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 4096
}
fn read_ranges(history: &[Message]) -> BTreeMap<String, BTreeSet<usize>> {
    let mut ranges = BTreeMap::new();
    for message in history {
        if let Message::ToolResult {
            name,
            outcome: ToolOutcome::Success(data),
        } = message
        {
            if name == "read_file" {
                if let (Some(path), Some(content)) =
                    (data["path"].as_str(), data["content"].as_str())
                {
                    let lines = ranges.entry(path.to_owned()).or_insert_with(BTreeSet::new);
                    for line in content.lines() {
                        if let Some((number, _)) = line.split_once(": ") {
                            if let Ok(number) = number.parse() {
                                lines.insert(number);
                            }
                        }
                    }
                }
            }
        }
    }
    ranges
}
pub fn evaluate_traced(
    c: &Contract,
    sandbox: &Sandbox,
    history: &[Message],
    trace: Option<&crate::trace::Trace>,
    gate: &str,
) -> Result<()> {
    let started = std::time::Instant::now();
    if let Some(t) = trace {
        t.log(
            "review_verification_started",
            json!({"dimension":c.dimension,"gate":gate,"report":c.report}),
        );
    }
    let result = evaluate(c, sandbox, history);
    if let Some(t) = trace {
        let mut data = json!({"dimension":c.dimension,"gate":gate,"report":c.report,"duration_ms":started.elapsed().as_millis()});
        if let Err(error) = &result {
            data["error"] = json!(format!("{error:#}"));
        }
        t.log(
            if result.is_ok() {
                "review_verification_passed"
            } else {
                "review_verification_failed"
            },
            data,
        );
    }
    result
}
pub fn evaluate(c: &Contract, sandbox: &Sandbox, history: &[Message]) -> Result<()> {
    revalidate(c, sandbox)?;
    let path = c.artifact_path(&c.report).context("缺少审查报告物理路径")?;
    let mut bytes = Vec::new();
    tools::regular_file(&path).with_context(|| format!(
        "审查报告尚未提交；必须先成功调用submit_review生成{}",
        c.report
    ))?
        .take(24 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 24 * 1024 {
        bail!("审查报告超过24KiB，请精简");
    }
    let report: Report = serde_json::from_slice(&bytes).context("审查报告结构不符合合同")?;
    if report.dimension != c.dimension
        || report.analysis_mode != "static"
        || report.runtime_verified
    {
        bail!("审查维度或验证状态不正确；静态分析不能宣称已运行验证");
    }
    if report.findings.len() > 12
        || report.reviewed_files.is_empty()
        || report.reviewed_files.len() > 128
        || report.limitations.is_empty()
        || report.limitations.len() > 16
        || !report.limitations.iter().all(|s| text(s))
        || !text(&report.summary)
    {
        bail!("审查报告缺少覆盖/限制/总结，或条目超限");
    }
    if report.scope_file_count != c.sources.len() || report.scope_truncated != c.truncated {
        bail!("审查范围计数或截断标志与冻结清单不符");
    }
    let ranges = read_ranges(history);
    let mut reviewed = BTreeSet::new();
    for file in &report.reviewed_files {
        let canonical = sandbox.root.join(file).to_string_lossy().into_owned();
        if !c.sources.contains_key(file)
            || ranges.get(&canonical).is_none_or(|r| r.is_empty())
            || !reviewed.insert(file.clone())
        {
            bail!("reviewed_files必须是不重复且已真实read_file的冻结文件：{file}");
        }
    }
    if !reviewed.iter().any(|p| source(Path::new(p))) {
        bail!("每个审查节点必须实际读取源码，不能只读取文档或上游报告");
    }
    if report.coverage_complete {
        if c.truncated {
            bail!("截断范围不能宣称完整覆盖");
        }
        for file in c.sources.keys() {
            let full = sandbox.root.join(file);
            let lines = fs::read_to_string(&full)?.lines().count();
            let key = full.to_string_lossy().into_owned();
            if !(1..=lines).all(|n| ranges.get(&key).is_some_and(|read| read.contains(&n))) {
                bail!("不能宣称完整覆盖未读取的文件/行：{file}");
            }
        }
    }
    let mut originals = BTreeMap::new();
    if c.dimension == Dimension::Synthesis {
        let data = history
            .iter()
            .find_map(|m| match m {
                Message::ToolResult {
                    name,
                    outcome: ToolOutcome::Success(data),
                } if name == "dag_inputs" => Some(data),
                _ => None,
            })
            .context("汇总缺少执行器提供的结构化输入")?;
        for name in ["performance", "functional", "architecture"] {
            let parent: Report = serde_json::from_value(data["bindings"][name].clone())
                .context("汇总输入报告缺失或无效")?;
            if parent.dimension.name() != name {
                bail!("汇总输入维度不一致");
            }
            for finding in parent.findings {
                originals.insert(format!("{name}:{}", finding.id), ());
            }
        }
    }
    let mut ids = BTreeSet::new();
    let mut accounted = BTreeSet::new();
    for finding in report.findings {
        if !crate::node_state::name(&finding.id)
            || !ids.insert(finding.id)
            || !text(&finding.title)
            || !text(&finding.impact)
            || !text(&finding.recommendation)
            || !matches!(
                finding.severity.as_str(),
                "critical" | "high" | "medium" | "low"
            )
            || !matches!(
                finding.confidence.as_str(),
                "code_evidence" | "needs_runtime_validation"
            )
            || finding.evidence.is_empty()
            || finding.evidence.len() > 4
        {
            bail!("发现缺少有效ID、严重性、证据或影响/建议");
        }
        let fields: &[&str] = match c.dimension {
            Dimension::Performance => &["resource", "mechanism", "validation_plan"],
            Dimension::Functional => &["scenario", "expected_behavior", "observed_behavior"],
            Dimension::Architecture => &["boundary", "coupling", "consequence"],
            Dimension::Synthesis => &["rationale"],
        };
        if fields
            .iter()
            .any(|key| !finding.details.get(*key).is_some_and(|v| text(v)))
        {
            bail!("{}发现缺少维度专用字段{:?}", c.dimension.name(), fields);
        }
        if c.dimension == Dimension::Performance
            && !matches!(
                finding.details["resource"].as_str(),
                "cpu" | "memory" | "io" | "concurrency" | "latency"
            )
        {
            bail!("无效性能资源类别");
        }
        for evidence in finding.evidence {
            if evidence.start_line == 0
                || evidence.end_line < evidence.start_line
                || evidence.end_line - evidence.start_line > 999
                || !reviewed.contains(&evidence.path)
            {
                bail!("无效源码证据范围");
            }
            let full = sandbox
                .root
                .join(&evidence.path)
                .to_string_lossy()
                .into_owned();
            if !(evidence.start_line..=evidence.end_line)
                .all(|line| ranges.get(&full).is_some_and(|read| read.contains(&line)))
            {
                bail!("发现引用了未真实读取的源码行：{}", evidence.path);
            }
        }
        if c.dimension == Dimension::Synthesis {
            if finding.source_ids.is_empty() {
                bail!("汇总发现缺少source_ids");
            }
            for id in finding.source_ids {
                if !originals.contains_key(&id) || !accounted.insert(id) {
                    bail!("汇总发明或重复引用了上游发现");
                }
            }
        } else if !finding.source_ids.is_empty() {
            bail!("独立审查发现不能伪造上游来源");
        }
    }
    for dismissed in report.dismissed {
        if c.dimension != Dimension::Synthesis
            || !text(&dismissed.reason)
            || !originals.contains_key(&dismissed.source_id)
            || !accounted.insert(dismissed.source_id)
        {
            bail!("驳回记录缺少有效来源和理由，或重复处理发现");
        }
    }
    if c.dimension == Dimension::Synthesis && accounted.len() != originals.len() {
        bail!("汇总遗漏上游发现；每条必须保留、合并或明确驳回");
    }
    revalidate(c, sandbox)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::Value;
    fn setup() -> (tempfile::TempDir, Config, Plan) {
        let root = tempfile::tempdir().unwrap();
        fs::write(
            root.path().join("demo.py"),
            "def lookup(values, key):\n    return values[0]\n",
        )
        .unwrap();
        let config = Config::parse_from(["R", "--workspace", root.path().to_str().unwrap()]);
        let plan = create(&config, ".").unwrap();
        (root, config, plan)
    }
    fn history(sandbox: &Sandbox) -> Vec<Message> {
        let call = ToolCall {
            kind: "tool_call".into(),
            name: "read_file".into(),
            arguments: json!({"path":"demo.py"}),
        };
        let tools::Plan::Read(data) = tools::prepare(sandbox, &call).unwrap() else {
            panic!()
        };
        vec![Message::tool_result(
            "read_file",
            ToolOutcome::Success(data),
        )]
    }
    fn finding(d: Dimension) -> Value {
        let details = match d {
            Dimension::Performance => {
                json!({"resource":"memory","mechanism":"unbounded input","validation_plan":"measure allocation"})
            }
            Dimension::Functional => {
                json!({"scenario":"empty input","expected_behavior":"explicit validation","observed_behavior":"IndexError"})
            }
            Dimension::Architecture => {
                json!({"boundary":"public API","coupling":"implicit caller validation","consequence":"inconsistent error contract"})
            }
            Dimension::Synthesis => {
                json!({"rationale":"cross-checked source and upstream records"})
            }
        };
        json!({"id":"issue1","title":"Input assumptions","severity":"medium","confidence":"needs_runtime_validation","impact":"Unhandled input can fail","recommendation":"Define and validate input contract","evidence":[{"path":"demo.py","start_line":1,"end_line":2}],"details":details,"source_ids":[]})
    }
    fn report(c: &Contract) -> Value {
        json!({"dimension":c.dimension,"analysis_mode":"static","runtime_verified":false,"scope_file_count":c.sources.len(),"scope_truncated":c.truncated,"coverage_complete":false,"reviewed_files":["demo.py"],"findings":[finding(c.dimension)],"dismissed":[],"limitations":["Static analysis only; runtime behavior not verified"],"summary":"One input-contract risk in read scope"})
    }
    fn save(_root: &Path, c: &Contract, value: &Value) {
        fs::write(c.artifact_path(&c.report).unwrap(), value.to_string()).unwrap();
    }
    #[test]
    fn review_prioritizes_changes_and_neighbors() {
        let root = tempfile::tempdir().unwrap();
        let changed = BTreeSet::from([root.path().join("z_core/cache.rs")]);
        assert_eq!(priority(&root.path().join("z_core"), &changed), 0);
        assert_eq!(priority(&root.path().join("z_core/cache.rs"), &changed), 0);
        assert_eq!(priority(&root.path().join("z_core/tests.rs"), &changed), 1);
        assert_eq!(priority(&root.path().join("a_docs/intro.rs"), &changed), 2);
    }
    #[test]
    fn review_accepts_an_absolute_path_outside_the_current_workspace() {
        let current = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        fs::write(target.path().join("demo.py"), "def run():\n    return 1\n").unwrap();
        let mut config = Config::parse_from(["R"]);
        config.workspace = current.path().to_path_buf();

        let plan = create(&config, target.path().to_str().unwrap()).unwrap();
        let contract = plan.nodes[0].review.as_ref().unwrap();
        assert_eq!(contract.workspace, target.path().canonicalize().unwrap());
        assert_eq!(contract.root, ".");
        assert!(contract.sources.contains_key("demo.py"));
        plan.validate_executable().unwrap();
    }
    #[test]
    fn review_template_is_real_fan_out_and_fan_in() {
        let (_root, _config, plan) = setup();
        assert_eq!(plan.nodes.len(), 4);
        plan.validate_executable().unwrap();
        for node in &plan.nodes[..3] {
            assert!(node.depends_on.is_empty());
            assert!(node.inputs.is_empty());
            assert!(matches!(node.kind, NodeKind::Review));
        }
        assert_eq!(plan.nodes[3].depends_on.len(), 3);
        assert_eq!(plan.nodes[3].inputs.len(), 3);
        let mut invalid = plan.clone();
        invalid.nodes[3].depends_on.pop();
        assert!(invalid.validate().is_err());
        let mut invalid = plan;
        invalid.nodes[0].review.as_mut().unwrap().report = "demo.py".into();
        assert!(invalid.validate().is_err());
    }
    #[test]
    fn review_enforces_tools_and_report_ownership_even_in_auto_mode() {
        let (root, mut config, plan) = setup();
        config.review = plan.nodes[0].review.clone();
        config.auto_approve_tools = true;
        let sandbox = Sandbox::new(&config).unwrap();
        let c = config.review.as_ref().unwrap();
        for (name, args) in [
            ("execute_shell", json!({"command":"printf x"})),
            ("mcp_call", json!({})),
            ("http_get", json!({"url":"http://localhost"})),
            ("write_file", json!({"path":"demo.py","content":"changed"})),
            (
                "write_file",
                json!({"path":plan.nodes[1].review.as_ref().unwrap().report,"content":"{}"}),
            ),
        ] {
            assert!(tools::prepare(
                &sandbox,
                &ToolCall {
                    kind: "tool_call".into(),
                    name: name.into(),
                    arguments: args
                }
            )
            .is_err());
        }
        assert!(tools::prepare(
            &sandbox,
            &ToolCall {
                kind: "tool_call".into(),
                name: "write_file".into(),
                arguments: json!({"path":c.report,"content":"{}"})
            }
        )
        .is_ok());
        let mut submitted = report(c);
        submitted["findings"][0].as_object_mut().unwrap().remove("source_ids");
        assert!(submission(&json!({"report":submitted})).is_ok());
        submitted["findings"][0]["source_ids"] = json!("wrong_type");
        let error = format!("{:#}", submission(&json!({"report":submitted})).unwrap_err());
        assert!(error.contains("report.findings[0]"));
        submitted = report(c);
        let call = |value| ToolCall { kind: "tool_call".into(), name: "submit_review".into(), arguments: json!({"report":value}) };
        assert!(tools::prepare(&sandbox, &call(submitted.clone())).is_ok());
        submitted["findings"][0]["source_ids"] = json!(["performance:issue1"]);
        assert!(tools::prepare(&sandbox, &call(submitted.clone())).is_err());
        assert!(!c.artifact_path(&c.report).unwrap().exists());
        submitted = report(c);
        submitted["dimension"] = json!("functional");
        assert!(tools::prepare(&sandbox, &call(submitted)).is_err());
        assert!(submission(&json!({"report":report(c),"path":"demo.py"})).is_err());
        assert!(tools::prepare(
            &sandbox,
            &ToolCall {
                kind: "tool_call".into(),
                name: "read_file".into(),
                arguments: json!({"path":"demo.py"})
            }
        )
        .is_ok());
        fs::write(root.path().join("secret.txt"), "private").unwrap();
        assert!(tools::prepare(
            &sandbox,
            &ToolCall {
                kind: "tool_call".into(),
                name: "read_file".into(),
                arguments: json!({"path":"secret.txt"})
            }
        )
        .is_err());
    }
    #[test]
    fn submit_review_normalizes_unambiguous_omitted_package_paths() {
        let (_root, _config, plan) = setup();
        let c = plan.nodes[0].review.as_ref().unwrap();
        let mut nested = c.clone();
        let fingerprint = nested.sources.remove("demo.py").unwrap();
        nested.sources.insert("package/package/demo.py".into(), fingerprint);
        let mut submitted = report(&nested);
        submitted["reviewed_files"] = json!(["package/demo.py"]);
        submitted["findings"][0]["evidence"][0]["path"] = json!("package/demo.py");

        let normalized = normalize_submission_paths(&nested, &json!({"report":submitted})).unwrap();

        assert_eq!(normalized["report"]["reviewed_files"], json!(["package/package/demo.py"]));
        assert_eq!(
            normalized["report"]["findings"][0]["evidence"][0]["path"],
            json!("package/package/demo.py")
        );
    }
    #[test]
    fn review_rejects_fake_evidence_wrong_dimensions_and_stale_source() {
        let (root, config, plan) = setup();
        let sandbox = Sandbox::new(&config).unwrap();
        let c = plan.nodes[0].review.as_ref().unwrap();
        let h = history(&sandbox);
        let value = report(c);
        save(root.path(), c, &value);
        evaluate(c, &sandbox, &h).unwrap();
        assert!(evaluate(c, &sandbox, &[]).is_err());
        let mut bad = value.clone();
        bad["findings"][0]["evidence"][0]["end_line"] = json!(99);
        save(root.path(), c, &bad);
        assert!(evaluate(c, &sandbox, &h).is_err());
        let mut bad = value.clone();
        bad["dimension"] = json!("functional");
        save(root.path(), c, &bad);
        assert!(evaluate(c, &sandbox, &h).is_err());
        let mut bad = value.clone();
        bad["findings"][0]["details"] = json!({});
        save(root.path(), c, &bad);
        assert!(evaluate(c, &sandbox, &h).is_err());
        let mut bad = value.clone();
        bad["runtime_verified"] = json!(true);
        save(root.path(), c, &bad);
        assert!(evaluate(c, &sandbox, &h).is_err());
        save(root.path(), c, &value);
        fs::write(root.path().join("demo.py"), "modified\n").unwrap();
        assert!(evaluate(c, &sandbox, &h).is_err());
    }
    #[test]
    fn synthesis_accounts_for_every_upstream_finding() {
        let (root, config, plan) = setup();
        let sandbox = Sandbox::new(&config).unwrap();
        let c = plan.nodes[3].review.as_ref().unwrap();
        let mut h = history(&sandbox);
        let mut bindings = serde_json::Map::new();
        for node in &plan.nodes[..3] {
            let c = node.review.as_ref().unwrap();
            bindings.insert(c.dimension.name().into(), report(c));
        }
        h.insert(
            0,
            Message::tool_result(
                "dag_inputs",
                ToolOutcome::Success(json!({"bindings":bindings})),
            ),
        );
        let mut value = report(c);
        value["findings"][0]["source_ids"] = json!(["performance:issue1"]);
        save(root.path(), c, &value);
        assert!(evaluate(c, &sandbox, &h).is_err());
        value["dismissed"] = json!([{"source_id":"functional:issue1","reason":"Same input assumption; consolidated in final issue"},{"source_id":"architecture:issue1","reason":"No separate architecture defect evidenced"}]);
        save(root.path(), c, &value);
        evaluate(c, &sandbox, &h).unwrap();
        value["findings"][0].as_object_mut().unwrap().remove("source_ids");
        save(root.path(), c, &value);
        assert!(evaluate(c, &sandbox, &h).is_err());
        value["findings"][0]["source_ids"] = json!(["performance:invented"]);
        save(root.path(), c, &value);
        assert!(evaluate(c, &sandbox, &h).is_err());
    }
    #[tokio::test]
    async fn review_dag_runs_three_isolated_workers_before_verified_synthesis() {
        exercise_review_dag(0).await;
    }
    #[tokio::test]
    async fn review_dag_recovers_after_rate_limit_without_releasing_dependencies_early() {
        exercise_review_dag(1).await;
    }
    #[tokio::test]
    async fn review_dag_preserves_http_failure_when_no_report_was_submitted() {
        exercise_review_dag(2).await;
    }
    #[tokio::test]
    async fn review_dag_cancels_cooldown_wait_promptly() {
        exercise_review_dag(3).await;
    }
    #[tokio::test]
    async fn review_dag_bounds_cooldown_wait_by_task_deadline() {
        exercise_review_dag(4).await;
    }
    #[tokio::test]
    async fn review_dag_shared_breaker_does_not_spend_retries_while_cooling() {
        exercise_review_dag(5).await;
    }
    async fn exercise_review_dag(rate_limit: u8) {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (root, mut config, plan) = setup();
        let original = fs::read(root.path().join("demo.py")).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        config.provider = crate::config::Provider::DeepSeek;
        config.base_url = url;
        config.model = "review-fixture".into();
        config.max_steps = 8;
        config.task_timeout = if rate_limit >= 4 { 2 } else { 20 };
        config.trace_file = Some(root.path().join("review.trace.jsonl"));
        let contracts: Arc<BTreeMap<String, Contract>> = Arc::new(
            plan.nodes
                .iter()
                .map(|n| (n.id.clone(), n.review.clone().unwrap()))
                .collect(),
        );
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let started = Arc::new(Mutex::new(BTreeSet::new()));
        let observed = started.clone();
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let request_count = requests.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let contracts = contracts.clone();
                let barrier = barrier.clone();
                let observed = observed.clone();
                let request_count = request_count.clone();
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut buffer = [0; 4096];
                    let end = loop {
                        let n = socket.read(&mut buffer).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buffer[..n]);
                        if let Some(i) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                            break i + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&bytes[..end]);
                    let length: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(|s| s.trim().parse().unwrap())
                        })
                        .unwrap();
                    while bytes.len() < end + length {
                        let n = socket.read(&mut buffer).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buffer[..n]);
                    }
                    let request: Value = serde_json::from_slice(&bytes[end..end + length]).unwrap();
                    request_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let messages = request["messages"].as_array().unwrap();
                    let objects: Vec<Value> = messages
                        .iter()
                        .filter_map(|m| m["content"].as_str())
                        .filter_map(|s| serde_json::from_str(s).ok())
                        .collect();
                    let context = objects.iter().find(|v| v.get("node").is_some()).unwrap();
                    let id = context["node"]["id"].as_str().unwrap();
                    let contract = &contracts[id];
                    let first = if contract.dimension != Dimension::Synthesis {
                        observed.lock().unwrap().insert(id.to_owned())
                    } else {
                        false
                    };
                    if first {
                        tokio::time::timeout(std::time::Duration::from_secs(5), barrier.wait())
                            .await
                            .unwrap();
                    }
                    if rate_limit >= 2 || (rate_limit == 1 && first) {
                        let seconds = if rate_limit >= 3 { 30 } else { 1 };
                        let header = if rate_limit == 5 { String::new() } else { format!("Retry-After: {seconds}\r\n") };
                        let response = format!("HTTP/1.1 429 Too Many Requests\r\n{header}Content-Length: 0\r\nConnection: close\r\n\r\n");
                        socket.write_all(response.as_bytes()).await.unwrap();
                        return;
                    }
                    let reads = objects.iter().any(|v| v["tool_result"] == "read_file");
                    let writes = objects.iter().any(|v| {
                        matches!(
                            v["tool_result"].as_str(),
                            Some("write_file" | "submit_review")
                        ) && v["result"]["ok"] == true
                    });
                    let denied = objects
                        .iter()
                        .any(|v| v["tool_result"] == "write_file" && v["result"]["ok"] == false);
                    let answer = if !reads {
                        json!({"type":"tool_call","name":"read_file","arguments":{"path":"demo.py"}}).to_string()
                    } else if contract.dimension == Dimension::Performance && !denied {
                        json!({"type":"tool_call","name":"write_file","arguments":{"path":"demo.py","content":"must never be written"}}).to_string()
                    } else if !writes {
                        let mut report = report(contract);
                        if contract.dimension == Dimension::Synthesis {
                            let input = &objects
                                .iter()
                                .find(|v| v["tool_result"] == "dag_inputs")
                                .unwrap()["result"]["data"]["bindings"];
                            assert_eq!(input.as_object().unwrap().len(), 3);
                            for name in ["performance", "functional", "architecture"] {
                                assert_eq!(input[name]["dimension"], name);
                            }
                            report["findings"][0]["source_ids"] = json!([
                                "performance:issue1",
                                "functional:issue1",
                                "architecture:issue1"
                            ]);
                            report["findings"][0]["details"] = json!({"rationale":"Consolidated three dimension reports after independent source cross-check"});
                        }
                        json!({"type":"tool_call","name":"submit_review","arguments":{"report":report}}).to_string()
                    } else {
                        "Review complete. Findings are static risks; runtime validation was not run.".into()
                    };
                    let body = format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        json!({"choices":[{"delta":{"content":answer}}]}),
                        json!({"choices":[{"delta":{},"finish_reason":"stop"}]})
                    );
                    let header=format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len());
                    socket.write_all(header.as_bytes()).await.unwrap();
                    socket.write_all(body.as_bytes()).await.unwrap();
                });
            }
        });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancel, cancelled) = tokio::sync::watch::channel(false);
        let began = std::time::Instant::now();
        let runner = tokio::spawn(crate::engine::run(
            plan.clone(),
            vec![config.clone(); 3],
            tx,
            300,
            cancelled,
            None,
        ));
        let mut controls = BTreeMap::new();
        let mut completed = BTreeSet::new();
        let mut synth_waited = false;
        let mut cancelled_at = None;
        while let Some(event) = rx.recv().await {
            match event {
                crate::engine::Event::Control(_, node, tx) => {
                    if node == "review_synthesis" {
                        assert_eq!(completed.len(), 3);
                        synth_waited = true;
                    }
                    controls.insert(node, tx);
                }
                crate::engine::Event::Agent(
                    _,
                    node,
                    crate::agent::Event::Approval { token, target, .. },
                ) => {
                    assert!(!target.ends_with("demo.py"));
                    controls[&node]
                        .send(crate::agent::Control::Approve { token, allow: true })
                        .unwrap();
                }
                crate::engine::Event::NodeDone(_, node, _, None) => {
                    completed.insert(node);
                }
                crate::engine::Event::Agent(_, _, crate::agent::Event::Status(status))
                    if rate_limit == 3 && status.contains("等待期间可取消") => {
                        cancelled_at.get_or_insert_with(std::time::Instant::now);
                        cancel.send(true).unwrap();
                    },
                crate::engine::Event::Done(_) => break,
                _ => {}
            }
        }
        runner.await.unwrap();
        server.abort();
        if rate_limit >= 3 {
            if let Some(at) = cancelled_at { assert!(at.elapsed() < std::time::Duration::from_secs(2)); }
            else { assert!(rate_limit >= 4); assert!(began.elapsed() < std::time::Duration::from_secs(5)); }
            assert_eq!(requests.load(std::sync::atomic::Ordering::Relaxed), 3);
            let progress = crate::workflow::Progress::load(root.path()).unwrap().unwrap();
            assert!(progress.nodes.values().all(|node| node.state == "stopped"));
            assert!(progress.nodes["review_performance"].result.as_ref().unwrap().contains("429"));
            return;
        }
        if rate_limit > 0 { assert!(began.elapsed() >= std::time::Duration::from_secs(1)); }
        if rate_limit == 2 {
            let progress = crate::workflow::Progress::load(root.path()).unwrap().unwrap();
            for node in ["review_performance", "review_functional", "review_architecture"] {
                assert_eq!(progress.nodes[node].state, "failed");
                let error = progress.nodes[node].result.as_ref().unwrap();
                assert!(error.contains("429"), "{error}");
                assert!(!error.contains("报告尚未提交"), "{error}");
            }
            assert_eq!(progress.nodes["review_synthesis"].state, "blocked");
            assert_eq!(requests.load(std::sync::atomic::Ordering::Relaxed), 6);
            let summary = crate::trace_summary::inspect(config.trace_file.as_ref().unwrap()).unwrap();
            let markdown = crate::trace_summary::markdown(&summary);
            assert!(markdown.contains("HTTP 429"));
            assert!(markdown.contains("实际 HTTP 尝试：6"));
            return;
        }
        assert!(synth_waited);
        assert_eq!(started.lock().unwrap().len(), 3);
        assert_eq!(fs::read(root.path().join("demo.py")).unwrap(), original);
        let progress = crate::workflow::Progress::load(root.path())
            .unwrap()
            .unwrap();
        for node in progress.nodes.values() {
            assert_eq!(node.state, "succeeded", "{:?}", node.result);
        }
        let output = &progress.nodes["review_synthesis"]
            .data
            .as_ref()
            .unwrap()
            .outputs["report"];
        assert_eq!(
            output["findings"][0]["source_ids"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(output["runtime_verified"], false);
        let mut verification_config = config.clone();
        verification_config.review = plan.nodes[3].review.clone();
        let sandbox = Sandbox::new(&verification_config).unwrap();
        crate::node_state::validate_success("review_synthesis", &plan, &progress, &sandbox)
            .unwrap();
        fs::write(root.path().join("demo.py"), "changed source\n").unwrap();
        assert!(crate::node_state::validate_success(
            "review_synthesis",
            &plan,
            &progress,
            &sandbox
        )
        .is_err());
        println!("REVIEW_DAG: 3 concurrent isolated workers -> verified synthesis; source mutation denied; all findings accounted; stale source invalidates result");
    }
}
