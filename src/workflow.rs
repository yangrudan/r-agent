use crate::{api::{self, Delta}, config::Config, message::Message};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::{HashMap, HashSet}, fs::{self, File, OpenOptions}, io::Write, os::unix::fs::OpenOptionsExt, path::Path};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node { pub id: String, pub task: String, #[serde(default)] pub depends_on: Vec<String> }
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
        let (mut stack, mut done) = (HashSet::new(), HashSet::new());
        for node in &self.nodes { visit(&node.id, &lookup, &mut stack, &mut done)?; }
        Ok(())
    }
    pub fn display(&self) -> String {
        let mut out = format!("计划：{}\n", self.goal);
        for node in &self.nodes { out.push_str(&format!("{} ← [{}]：{}\n", node.id, node.depends_on.join(", "), node.task)); }
        out
    }
}

pub async fn create(config: &Config, task: &str) -> Result<Plan> {
    let messages = vec![
        Message::System("你是任务规划器。只输出一个 JSON 对象，格式：{\"goal\":\"...\",\"nodes\":[{\"id\":\"n1\",\"task\":\"可独立执行的具体任务\",\"depends_on\":[]}] }。节点 ID 只能用 ASCII 字母、数字和下划线；最多 20 个节点。只有真正存在依赖时才加边。不要执行工具，不要输出 markdown。".into()).to_wire(),
        Message::User(task.into()).to_wire(),
    ];
    let mut text = String::new();
    let report = api::stream(config, &messages, |delta| { if let Delta::Content(chunk) = delta { text.push_str(&chunk); } Ok(()) }).await?;
    if report.truncated() { bail!("计划生成被截断，请缩小任务或提高 max-tokens"); }
    let trimmed = text.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim();
    let plan: Plan = serde_json::from_str(trimmed).with_context(|| format!("模型未返回有效 DAG JSON：{}", trimmed.chars().take(300).collect::<String>()))?;
    plan.validate()?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn plan_and_progress_survive_restart() {
        let root = tempfile::tempdir().unwrap();
        let plan = Plan { goal: "goal".into(), nodes: vec![Node { id: "one".into(), task: "task".into(), depends_on: vec![] }] };
        plan.save(root.path()).unwrap();
        assert_eq!(Plan::load(root.path()).unwrap().unwrap().nodes[0].id, "one");
        let mut progress = Progress { plan: plan.clone(), nodes: HashMap::new(), schema_version: 2 };
        progress.nodes.insert("one".into(), NodeProgress { state: "running".into(), result: None, model: Some("m".into()) });
        progress.save(root.path()).unwrap();
        assert_eq!(Progress::load(root.path()).unwrap().unwrap().nodes["one"].state, "running");
        plan.save(root.path()).unwrap();
        assert!(Progress::load(root.path()).unwrap().is_none());
    }
    #[test]
    fn rejects_cycle_and_missing_dependencies() {
        let plan = Plan { goal: "goal".into(), nodes: vec![
            Node { id: "a".into(), task: "A".into(), depends_on: vec!["b".into()] },
            Node { id: "b".into(), task: "B".into(), depends_on: vec!["a".into()] },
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
pub struct NodeProgress { pub state: String, pub result: Option<String>, pub model: Option<String> }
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
