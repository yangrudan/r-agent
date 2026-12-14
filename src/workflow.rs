use crate::{api::{self, Delta}, config::Config, message::Message};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::{HashMap, HashSet}, fs::{self, File, OpenOptions}, io::Write, os::unix::fs::OpenOptionsExt, path::Path};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind { #[default] Unspecified, Observe, Artifact, Run,
    Review }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub id: String,
    #[serde(default)]
    pub review: Option<crate::review::Contract>,
    pub task: String,
    #[serde(default)] pub kind: NodeKind,
    #[serde(default)] pub depends_on: Vec<String>,
    #[serde(default)] pub acceptance: Vec<crate::verification::Check>,
    #[serde(default)] pub outputs: std::collections::BTreeMap<String, crate::node_state::Output>,
    #[serde(default)] pub inputs: std::collections::BTreeMap<String, crate::node_state::Input>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan { pub goal: String, pub nodes: Vec<Node> }

impl Plan {
    pub fn save(&self, root: &Path) -> Result<()> {
        self.validate()?;
        let directory = root.join(".r-agent"); fs::create_dir_all(&directory)?;
        let temporary = directory.join(format!("plan-{}.tmp", std::process::id()));
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
        serde_json::to_writer_pretty(&mut file, self)?; file.write_all(b"\n")?; file.sync_all()?;
        fs::rename(temporary, directory.join("plan.json"))?;
        let _ = fs::remove_file(Self::progress_path(root));
        File::open(directory)?.sync_all()?;
        Ok(())
    }
    fn progress_path(root: &Path) -> std::path::PathBuf { root.join(".r-agent/autopilot.json") }
    pub fn load(root: &Path) -> Result<Option<Self>> {
        let path = root.join(".r-agent/plan.json");
        let bytes = match fs::read(path) { Ok(b) => b, Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None), Err(error) => return Err(error.into()) };
        let plan: Self = serde_json::from_slice(&bytes)?; plan.validate()?; Ok(Some(plan))
    }
    pub fn validate(&self) -> Result<()> {
        if self.goal.trim().is_empty() || self.nodes.is_empty() || self.nodes.len() > 20 { bail!("计划必须有目标和 1-20 个节点"); }
        let mut ids = HashSet::new();
        for node in &self.nodes {
            if node.id.is_empty() || !node.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') || !ids.insert(node.id.clone()) || node.task.trim().is_empty() { bail!("计划节点 ID 重复、无效或任务为空"); }
        }
        let lookup: HashMap<_, _> = self.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        fn visit<'a>(id: &'a str, lookup: &HashMap<&'a str, &'a Node>, stack: &mut HashSet<&'a str>, done: &mut HashSet<&'a str>) -> Result<()> {
            if done.contains(id) { return Ok(()); }
            if !stack.insert(id) { bail!("DAG 存在环：{id}"); }
            for dep in &lookup[id].depends_on {
                if !lookup.contains_key(dep.as_str()) { bail!("节点 {id} 引用不存在的依赖 {dep}"); }
                visit(dep, lookup, stack, done)?;
            }
            stack.remove(id); done.insert(id); Ok(())
        }
        for node in &self.nodes {
            if !matches!(node.kind, NodeKind::Review) && node.review.is_some() {
                bail!("非审查节点不能携带review合同");
            }
            crate::node_state::validate_contract(&node.outputs)?;
            if node.inputs.len() > 16 { bail!("节点 {} 最多16个输入绑定", node.id); }
            if node.depends_on.iter().collect::<HashSet<_>>().len() != node.depends_on.len() { bail!("节点 {} 的依赖重复", node.id); }
            for (key, input) in &node.inputs {
                if !crate::node_state::name(key) || !node.depends_on.contains(&input.node) { bail!("节点 {} 输入 {key} 必须绑定显式直接依赖", node.id); }
                let spec = lookup.get(input.node.as_str()).and_then(|n| n.outputs.get(&input.output)).with_context(|| format!("输入 {key} 引用了不存在的节点输出"))?;
                if spec.value_type != input.value_type { bail!("输入 {key} 与上游输出类型不匹配"); }
            }
        }
        let (mut stack, mut done) = (HashSet::new(), HashSet::new());
        for node in &self.nodes { visit(&node.id, &lookup, &mut stack, &mut done)?; }
        crate::review::validate_plan(self)?;
        Ok(())
    }
    pub fn apply_policy(&mut self, policy: &std::collections::BTreeMap<String, Vec<crate::verification::Check>>) -> Result<()> {
        for (id, required) in policy {
            let node = self.nodes.iter_mut().find(|n| &n.id == id).with_context(|| format!("计划缺少用户规则要求的节点 {id}"))?;
            for check in required { if !node.acceptance.contains(check) { node.acceptance.push(check.clone()); } }
        }
        Ok(())
    }
    pub fn validate_executable(&self) -> Result<()> {
        self.validate()?;
        for node in &self.nodes {
            if node.acceptance.is_empty() || node.acceptance.len() > 16 { bail!("节点 {} 缺少有效验收条件，请重新 /plan（每节点 1-16 项）", node.id); }
            let appropriate = match node.kind {
                NodeKind::Unspecified => false,
                NodeKind::Review => {
                    node.review.is_some()
                        && node
                            .acceptance
                            .iter()
                            .any(|c| matches!(c, crate::verification::Check::Json { .. }))
                        && !node
                            .acceptance
                            .iter()
                            .any(|c| matches!(c, crate::verification::Check::Command { .. }))
                }
                NodeKind::Observe => node.acceptance.iter().all(|c| matches!(c, crate::verification::Check::Read { .. })),
                NodeKind::Artifact => node.acceptance.iter().any(|c| matches!(c, crate::verification::Check::File { .. } | crate::verification::Check::Json { .. })),
                NodeKind::Run => node.acceptance.iter().any(|c| matches!(c, crate::verification::Check::Command { .. })),
            };
            if !appropriate { bail!("节点 {} 的 kind 与验收条件不匹配，请重新 /plan", node.id); }
            for check in &node.acceptance { check.validate().with_context(|| format!("节点 {} 验收条件无效", node.id))?; }
        }
        Ok(())
    }
    pub fn display(&self) -> String {
        let mut out = format!("计划：{}\n", self.goal);
        for node in &self.nodes { out.push_str(&format!("{} ← [{}]：{}\n", node.id, node.depends_on.join(", "), node.task)); out.push_str(&format!("  验收：{}\n", serde_json::to_string(&node.acceptance).unwrap_or_default())); if !node.outputs.is_empty() || !node.inputs.is_empty() { out.push_str(&format!("  输出：{}\n  输入：{}\n", serde_json::to_string(&node.outputs).unwrap_or_default(), serde_json::to_string(&node.inputs).unwrap_or_default())); } }
        out
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub summary: String,
    pub questions: Vec<Question>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub prompt: String,
    pub options: Vec<String>,
}

pub async fn clarify(config: &Config, conversation: &[Message]) -> Result<Intent> {
    let mut local = config.clone();
    local.json_response = true;
    local.trace = config.trace_file.as_ref().map(|p| crate::trace::Trace::open(p, config.trace_content, config.api_key.clone()).map(crate::trace::Trace::workflow)).transpose()?;
    let mut lifecycle = crate::trace::Lifecycle::start(local.trace.clone(), "intent_clarification", serde_json::json!({"messages":conversation.len()}));
    let result = clarify_impl(&local, conversation).await;
    lifecycle.finish(serde_json::json!({"status":if result.is_ok(){"succeeded"}else{"failed"}}));
    if let Some(trace) = &local.trace { trace.check_async().await?; }
    result
}

async fn clarify_impl(config: &Config, conversation: &[Message]) -> Result<Intent> {
    let mut messages = vec![Message::System(r#"你是需求澄清助手，当前处于 plan 模式的意图识别阶段，禁止生成 DAG、节点或执行任务。只输出一个 JSON 对象：{"summary":"基于用户原话的需求摘要","questions":[{"prompt":"需要用户补充的问题","options":["选项一","选项二","选项三"]}]}。摘要说明已知目标、范围、约束、交付物与验收标准，区分用户已提供的信息和未确定事项，禁止将猜测写成事实。只问会影响任务方向、实现范围或验收的关键问题，一次列出当前可确定的完整问题清单，每轮最多5个，每项只问一个问题，客户端会逐题展示并显示总数，等待当前问题回答后再展示下一题。优先目标和交付物，其次环境、边界和成功标准；每题必须提供3个简短、具体且互不重复的选项，选项不要包含编号或“其他/自定义”；客户端负责显示1/2/3编号和独立的自定义入口。选项必须对应当前问题，不得用无关内容凑数；用户始终可以自由回答。结合全部问答，不重复询问已回答的问题；用户明确让你决定的常规细节可以提出清晰的默认方案并在摘要中标注。信息充分时 questions 返回空数组，由客户端请用户确认摘要；不要仅因用户回答过一次就判定充分，也不要为无关细节无限追问。不得虚构已读取工作区或已执行工具。不要输出 markdown。"#.into()).to_wire()];
    messages.extend(conversation.iter().map(Message::to_wire));
    // Keep the schema after the natural-language question/answer history too.
    messages.push(Message::User("现在只返回需求评估 JSON：{\"summary\":\"需求摘要\",\"questions\":[]}。信息不足时 questions 的每项为 {\"prompt\":\"问题\",\"options\":[\"选项一\",\"选项二\",\"选项三\"]}，充分时为空数组；不要直接回答原始问题或生成方案。".into()).to_wire());
    for attempt in 0..=2 {
        let mut text = String::new();
        let report = api::stream(config, &messages, |delta| {
            if let Delta::Content(chunk) = delta { text.push_str(&chunk); }
            Ok(())
        }).await?;
        let result = parse_intent(&text, &report);
        match result {
            Ok(intent) => return Ok(intent),
            Err(error) => {
                if let Some(trace) = &config.trace {
                    trace.log("clarification_rejected", serde_json::json!({"attempt":attempt+1,"diagnostic":report.diagnostic(),"truncated":report.truncated(),"empty_content":text.trim().is_empty()}));
                }
                if attempt == 2 { return Err(error).context("需求澄清连续3次返回无效结果，已保留全部问答"); }
                // Invalid responses never enter model history or the question queue.
                messages.push(Message::User("客户端拒绝了上次无效响应。保留此前真实问答，只输出一个完整 JSON 对象，且仅含 summary（非空字符串）和 questions（最多5个问题对象的数组，每项仅含 prompt 非空字符串及 options 三个非空且不同的选项字符串）。信息已充分则 questions 为 []，无需再次提问。禁止普通正文、工具调用、Markdown或直接讲解原始问题。请简洁输出。".into()).to_wire());
            }
        }
    }
    unreachable!("bounded clarification attempts")
}

fn parse_intent(text: &str, report: &api::StreamReport) -> Result<Intent> {
    if report.truncated() { bail!("需求澄清被截断：{}", report.diagnostic()); }
    if report.protocol_error.is_some() || report.tool_call.is_some() { bail!("需求澄清返回了工具调用或无效协议：{}", report.diagnostic()); }
    if text.trim().is_empty() { bail!("需求澄清没有返回正文：{}", report.diagnostic()); }
    let intent: Intent = serde_json::from_str(json_body(text))
        .map_err(|_| anyhow::anyhow!("模型未返回有效的需求澄清 JSON：{}", report.diagnostic()))?;
    if intent.summary.trim().is_empty() || intent.questions.len() > 5 || intent.questions.iter().any(|q| {
        q.prompt.trim().is_empty() || q.options.len() != 3
            || q.options.iter().any(|option| option.trim().is_empty())
            || q.options.iter().map(|option| option.trim()).collect::<HashSet<_>>().len() != 3
    }) {
        bail!("需求摘要或问题无效（每轮最多5题，每题须有3个非空且不同的选项）");
    }
    Ok(intent)
}

fn json_body(text: &str) -> &str {
    text.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim()
}

pub async fn create(config: &Config, conversation: &[Message]) -> Result<Plan> {
    let mut local=config.clone();
    local.json_response = true;
    local.trace=config.trace_file.as_ref().map(|p|crate::trace::Trace::open(p,config.trace_content,config.api_key.clone()).map(crate::trace::Trace::workflow)).transpose()?;
    let mut lifecycle=crate::trace::Lifecycle::start(local.trace.clone(),"planning",serde_json::json!({"messages":conversation.len()}));
    let result=create_impl(&local,conversation).await;
    let mut data=serde_json::json!({"status":if result.is_ok(){"succeeded"}else{"failed"}});
    if let Err(error)=&result {data["error"]=serde_json::json!(format!("{error:#}"));}
    if let Ok(plan)=&result {
        if let Some(t)=&local.trace {t.value_event("plan_created",serde_json::json!({"nodes":plan.nodes.len()}),serde_json::to_value(plan)?);}
    }
    lifecycle.finish(data);
    if let Some(t)=&local.trace {t.check_async().await?;}
    result
}
async fn create_impl(config: &Config, conversation: &[Message]) -> Result<Plan> {
    let mut messages = vec![
        Message::System(r#"你是任务规划器。只输出一个 JSON 对象：{"goal":"...","nodes":[{"id":"n1","task":"具体任务","kind":"observe","depends_on":[],"acceptance":[{"type":"read","path":"SPEC.md"}]}]}。ID 只能用 ASCII 字母、数字和下划线；最多20节点。每节点必须有1-16个冻结验收项，路径仅工作区相对路径，不含 .git 或 .r-agent。每节点 kind 必须为 observe（只读观察）、artifact（文件交付）、run（实际运行）。artifact 必须有 file 或 json 验收；JSON数据优先使用json验收字段类型和值，不要用file.contains匹配包含空白格式假设的序列化JSON片段。run 必须有 command 验收，observe 只能用 read。支持四种验收：json（path,pointer,equals；解析交付 JSON 并按类型比较实际值），read（path；要求节点真实读取）；file（path,contains 非空字符串数组；要求交付文件存在并包含所有内容）；command（command 原样命令,inputs 非空文件/目录列表,output_contains 字符串数组,min_tests 可选整数）。编写代码/测试/文档节点必须用 file 验收交付物，不能只验收 read。纯调研节点使用 read。运行节点使用 command；inputs 声明影响结果的代码/测试/数据路径，不能漏掉测试目录。python3 -m unittest 使用 min_tests>=1 和 output_contains:["OK"]；其他命令用有意义的 output_contains。文件验收内容断言必须来自任务目标，禁止以 TODO 或占位文本作为完成条件。验收项不是待执行工具调用，不要在规划时执行。接口确定后可并发编写实现和测试，最后验证节点必须依赖相关实现和测试节点完成。节点间使用结构化状态，不传递自然语言总结。可选 outputs 为具名输出对象，例如 {"total":{"path":"report.json","pointer":"/total","value_type":"number"}}；执行器从实际JSON文件提取，不能在最终回答里虚构输出。可选 inputs 为输入绑定，例如 {"amount":{"node":"producer","output":"total","value_type":"number"}}，producer必须是直接depends_on依赖，类型与其输出声明一致。类型支持 string,number,integer,boolean,object,array,null；下游需要上游计算值或调研字段时必须声明 outputs/inputs，禁止只在task或最终总结中描述要传递的数据。没有业务数据时使用空对象。需要传值的生产节点必须先产出相应JSON文件；文件仍需适当验收，观察节点只能从已有JSON读取。不要输出 markdown。"#.into()).to_wire(),
    ];
    messages[0]["content"] = serde_json::json!(format!("{}\n以下是完整需求澄清对话。以用户最新补充和已确认摘要为准生成计划，保留明确的范围、约束和验收目标。", messages[0]["content"].as_str().unwrap_or_default()));
    messages.extend(conversation.iter().map(Message::to_wire));
    if !config.required_node_checks.is_empty() {
        messages[0]["content"] = serde_json::json!(format!("{}\n用户固定验收规则：{}。这些节点ID必须原样存在，规则必须全部包含，不能改写或降低；可额外添加依赖和更强断言。JSON值验收格式为 {{\"type\":\"json\",\"path\":\"report.json\",\"pointer\":\"/total\",\"equals\":\"203.53\"}}。", messages[0]["content"].as_str().unwrap_or_default(), serde_json::to_string(config.required_node_checks.as_ref())?));
    }
    let mut text = String::new();
    let report = api::stream(config, &messages, |delta| { if let Delta::Content(chunk) = delta { text.push_str(&chunk); } Ok(()) }).await?;
    if report.truncated() { bail!("计划生成被截断，请缩小任务或提高 max-tokens"); }
    let trimmed = json_body(&text);
    let mut plan: Plan = serde_json::from_str(trimmed).with_context(|| format!("模型未返回有效 DAG JSON：{}", trimmed.chars().take(300).collect::<String>()))?;
    plan.apply_policy(&config.required_node_checks)?;
    plan.validate_executable()?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clarification_requires_three_distinct_nonempty_options_per_question() {
        let report = api::StreamReport::default();
        for options in [vec!["a", "b"], vec!["a", "a", "b"], vec!["a", " ", "b"]] {
            let text = serde_json::json!({"summary":"目标", "questions":[{"prompt":"范围？", "options":options}]}).to_string();
            assert!(parse_intent(&text, &report).is_err());
        }
        let text = serde_json::json!({"summary":"目标", "questions":[{"prompt":"范围？", "options":["a", "b", "c"]}]}).to_string();
        assert!(parse_intent(&text, &report).is_ok());
    }

    #[test]
    fn plan_and_progress_survive_restart() {
        let root = tempfile::tempdir().unwrap();
        let plan = Plan { goal: "goal".into(), nodes: vec![Node { id: "one".into(), task: "task".into(), depends_on: vec![], kind: crate::workflow::NodeKind::Observe, acceptance: vec![crate::verification::Check::Read { path: "SPEC.md".into() }], outputs: Default::default(), inputs: Default::default(),
                review: None }] };
        plan.save(root.path()).unwrap();
        assert_eq!(Plan::load(root.path()).unwrap().unwrap().nodes[0].id, "one");
        let mut progress = Progress { plan: plan.clone(), nodes: HashMap::new(), schema_version: 2 };
        progress.nodes.insert("one".into(), NodeProgress { state: "running".into(), result: None, model: Some("m".into()), verification: None, data: None });
        progress.save(root.path()).unwrap();
        assert_eq!(Progress::load(root.path()).unwrap().unwrap().nodes["one"].state, "running");
        plan.save(root.path()).unwrap();
        assert!(Progress::load(root.path()).unwrap().is_none());
    }
    #[test]
    fn rejects_cycle_and_missing_dependencies() {
        let plan = Plan { goal: "goal".into(), nodes: vec![
            Node { id: "a".into(), task: "A".into(), depends_on: vec!["b".into()], kind: crate::workflow::NodeKind::Observe, acceptance: vec![], outputs: Default::default(), inputs: Default::default(),
                    review: None },
            Node { id: "b".into(), task: "B".into(), depends_on: vec!["a".into()], kind: crate::workflow::NodeKind::Observe, acceptance: vec![], outputs: Default::default(), inputs: Default::default(),
                    review: None },
        ] };
        assert!(plan.validate().is_err());
        let mut missing = plan.clone(); missing.nodes[1].depends_on = vec!["missing".into()];
        assert!(missing.validate().is_err());
        let mut valid = plan; valid.nodes[1].depends_on.clear();
        assert!(valid.validate().is_ok());
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Progress { pub plan: Plan, pub nodes: HashMap<String, NodeProgress>, #[serde(default)] pub schema_version: u8 }
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeProgress {
    pub state: String,
    /// Human-facing summary or diagnostic; never used as DAG input.
    pub result: Option<String>,
    pub model: Option<String>,
    #[serde(default)] pub verification: Option<crate::verification::Receipt>,
    #[serde(default)] pub data: Option<crate::node_state::State>,
}
impl Progress {
    pub fn path(root: &Path) -> std::path::PathBuf { root.join(".r-agent/autopilot.json") }
    pub fn load(root: &Path) -> Result<Option<Self>> {
        let bytes = match fs::read(Self::path(root)) { Ok(b) => b, Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None), Err(e) => return Err(e.into()) };
        let state: Self = serde_json::from_slice(&bytes)?; state.plan.validate()?; Ok(Some(state))
    }
    pub fn save(&self, root: &Path) -> Result<()> {
        let directory = root.join(".r-agent"); fs::create_dir_all(&directory)?;
        let temporary = directory.join(format!("autopilot-{}.tmp", std::process::id()));
        let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temporary)?;
        serde_json::to_writer_pretty(&mut file, self)?; file.write_all(b"\n")?; file.sync_all()?;
        fs::rename(temporary, Self::path(root))?; File::open(directory)?.sync_all()?; Ok(())
    }
}

/// User-owned workflow amendments survive node transitions and process restarts.
pub fn amendments(root: &Path, plan: &Plan) -> Result<Vec<String>> {
    let path = amendment_path(root, plan)?;
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}
fn amendment_path(root: &Path, plan: &Plan) -> Result<std::path::PathBuf> {
    use sha2::{Digest, Sha256};
    Ok(root.join(".r-agent").join(format!("steer-{:x}.json", Sha256::digest(serde_json::to_vec(plan)?))))
}
pub fn amend(root: &Path, plan: &Plan, text: String) -> Result<usize> {
    let mut items = amendments(root, plan)?;
    if items.len() >= 64 || text.len() > 16 * 1024 { bail!("工作流补充要求超过预算"); }
    if items.last() == Some(&text) { return Ok(items.len()); }
    items.push(text);
    let path = amendment_path(root, plan)?;
    fs::create_dir_all(root.join(".r-agent"))?;
    let mut temp = tempfile::NamedTempFile::new_in(root.join(".r-agent"))?;
    serde_json::to_writer(temp.as_file_mut(), &items)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(items.len())
}

#[cfg(test)]
mod amendment_tests {
    use super::*;
    #[test]
    fn amendments_survive_restart_and_are_bound_to_plan() {
        let root = tempfile::tempdir().unwrap();
        let plan = Plan { goal: "original".into(), nodes: vec![] };
        assert_eq!(amend(root.path(), &plan, "focus concurrency".into()).unwrap(), 1);
        assert_eq!(amend(root.path(), &plan, "focus concurrency".into()).unwrap(), 1);
        assert_eq!(amendments(root.path(), &plan).unwrap(), vec!["focus concurrency"]);
        let other = Plan { goal: "other".into(), nodes: vec![] };
        assert!(amendments(root.path(), &other).unwrap().is_empty());
    }
}
