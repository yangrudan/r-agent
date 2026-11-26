use crate::{agent::{self, Control}, config::Config, message::Message};
use tokio::sync::mpsc;
use std::time::Duration;
pub enum Event { NodeDone(u64,String,String,Option<String>), Done(u64), Agent(u64,String,agent::Event), Control(u64,String,mpsc::UnboundedSender<Control>) }
pub(crate) fn incomplete_autopilot_result(task: &str, answer: &str, history: &[Message]) -> Option<String> {
    let text = answer.trim();
    if let Some(reason) = text.strip_prefix("AUTOPILOT_BLOCKED:") {
        return Some(format!("节点受阻：{}", reason.trim()));
    }
    if ["若需要你确认", "需要你确认", "请确认取舍", "在能联网的环境里安装", "安装依赖后运行即可", "无法在当前环境运行"].iter().any(|phrase| text.contains(phrase)) {
        return Some("节点只给出后续建议或待确认方案，尚未完成目标".into());
    }
    let has_successful_run = history.iter().any(|message| matches!(message,
        Message::ToolResult { name, outcome: crate::message::ToolOutcome::Success(data) }
            if name == "execute_shell" && data["exit_code"].as_i64() == Some(0)
    ));
    let task = task.trim_start();
    if ["运行", "执行", "测试", "验证"].iter().any(|prefix| task.starts_with(prefix))
        && !has_successful_run && (text.contains("预期输出") || text.contains("运行即可") || text.contains("测试通过")) {
        return Some("节点要求实际运行，但没有成功的 Shell 执行记录".into());
    }
    None
}

pub async fn run(
    plan: crate::workflow::Plan,
    configs: Vec<Config>,
    tx: mpsc::UnboundedSender<Event>,
    run_id: u64,
    cancelled: tokio::sync::watch::Receiver<bool>,
    previous: Option<crate::workflow::Progress>,
) {
    use std::collections::{HashMap, HashSet};
    let root = configs[0].workspace.clone();
    let shared_budget = configs[0].budget.clone();
    shared_budget.deadline(configs[0].task_timeout);
    let mut progress = previous.unwrap_or_else(|| crate::workflow::Progress { plan: plan.clone(), nodes: HashMap::new(), schema_version: 2 });
    if let Err(error) = progress.save(&root) {
        let _ = tx.send(Event::NodeDone(run_id, "workflow".into(), String::new(), Some(format!("保存进度失败：{error}"))));
        let _ = tx.send(Event::Done(run_id));
        return;
    }
    let mut done: HashMap<String, Result<String, String>> = progress.nodes.iter()
        .filter(|(_, entry)| entry.state == "succeeded")
        .map(|(id, entry)| (id.clone(), Ok(entry.result.clone().unwrap_or_default())))
        .collect();
    let mut started = HashSet::new();
    let mut attempts: HashMap<String, u8> = HashMap::new();
    let mut running = tokio::task::JoinSet::new();
    let mut next_model = 0usize;
    'schedule: while done.len() < plan.nodes.len() {
        if !*cancelled.borrow() {
            for node in &plan.nodes {
                if started.contains(&node.id) || done.contains_key(&node.id) { continue; }
                if node.depends_on.iter().any(|dep| done.get(dep).is_some_and(|r| r.is_err())) {
                    let message = "依赖节点失败，未执行".to_owned();
                    done.insert(node.id.clone(), Err(message.clone()));
                    progress.nodes.insert(node.id.clone(), crate::workflow::NodeProgress { state: "blocked".into(), result: Some(message.clone()), model: None });
                    if let Err(error) = progress.save(&root) {
                        let _ = tx.send(Event::NodeDone(run_id, "workflow".into(), String::new(), Some(format!("保存阻塞状态失败：{error}"))));
                        break 'schedule;
                    }
                    let _ = tx.send(Event::NodeDone(run_id, node.id.clone(), String::new(), Some(message)));
                    continue;
                }
                if !node.depends_on.iter().all(|dep| done.get(dep).is_some_and(|r| r.is_ok())) { continue; }
                if running.len() >= configs.len() { break; }
                let mut config = configs[next_model % configs.len()].clone();
                config.autopilot = true;
                config.budget = shared_budget.clone();
                config.derived_input = true;
                next_model += 1;
                let node_id = node.id.clone();
                let count = attempts.entry(node_id.clone()).or_insert(0); *count += 1;
                let deps = node.depends_on.iter()
                    .filter_map(|dep| done.get(dep).and_then(|r| r.as_ref().ok()).map(|r| format!("{dep}: {r}")))
                    .collect::<Vec<_>>().join("\n");
                let prompt = format!(
                    "目标：{}\n当前 DAG 节点 {}：{}\n已完成依赖结果：\n{}\n只完成当前节点。工具调用成功后不要重复写入或重复执行；遇到同样的错误不要反复调用，直接说明阻碍。",
                    plan.goal, node.id, node.task, deps
                );
                let task_tx = tx.clone();
                let (control_tx, control_rx) = mpsc::unbounded_channel();
                let _ = tx.send(Event::Control(run_id, node_id.clone(), control_tx));
                progress.nodes.insert(node_id.clone(), crate::workflow::NodeProgress { state: "running".into(), result: Some(format!("第 {} 次尝试", count)), model: Some(config.model.clone()) });
                if let Err(error) = progress.save(&root) {
                    let _ = tx.send(Event::NodeDone(run_id, node_id, String::new(), Some(format!("保存进度失败：{error}"))));
                    let _ = tx.send(Event::Done(run_id));
                    return;
                }
                started.insert(node_id.clone());
                running.spawn(async move {
                    let outcome = agent::run(config, Vec::new(), prompt, control_rx, |event| {
                        let _ = task_tx.send(Event::Agent(run_id, node_id.clone(), event));
                    }).await;
                    (node_id, outcome)
                });
            }
        }
        if running.is_empty() { break; }
        match running.join_next().await {
            Some(Ok((node, outcome))) => {
                let answer = outcome.history.iter().rev().find_map(|message| {
                    if let Message::Assistant(text) = message { Some(text.clone()) } else { None }
                }).unwrap_or_default();
                let mut error = outcome.error.or_else(|| outcome.cancelled.then(|| "已取消".into()));
                if error.is_none() {
                    if let Some(task) = plan.nodes.iter().find(|candidate| candidate.id == node).map(|candidate| candidate.task.as_str()) {
                        error = incomplete_autopilot_result(task, &answer, &outcome.history);
                    }
                }
                let had_side_effect = outcome.history.iter().any(|message| matches!(message,
                    Message::ToolResult { name, .. } if name == "write_file" || name == "edit_file" || name == "execute_shell"
                ));
                let explicit_block = error.as_deref().is_some_and(|message| message.starts_with("节点受阻："));
                if error.is_some() && !explicit_block && !*cancelled.borrow() && !had_side_effect && attempts.get(&node).copied().unwrap_or(0) < 2 {
                    started.remove(&node);
                    progress.nodes.insert(node.clone(), crate::workflow::NodeProgress { state: "retrying".into(), result: error, model: None });
                    if let Err(save_error) = progress.save(&root) {
                        let _ = tx.send(Event::NodeDone(run_id, node, String::new(), Some(format!("保存重试状态失败：{save_error}"))));
                        break;
                    }
                    let _ = tx.send(Event::Agent(run_id, node, agent::Event::Status("无副作用的节点失败；1 秒后进行最后一次重试".into())));
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                let state = if error.is_some() && had_side_effect { "needs_review" } else if *cancelled.borrow() { "stopped" } else if explicit_block { "blocked" } else if error.is_some() { "failed" } else { "succeeded" };
                let detail = error.clone().unwrap_or_else(|| answer.clone());
                progress.nodes.insert(node.clone(), crate::workflow::NodeProgress { state: state.into(), result: Some(detail.clone()), model: None });
                if let Err(save_error) = progress.save(&root) {
                    let _ = tx.send(Event::NodeDone(run_id, "workflow".into(), String::new(), Some(format!("保存进度失败：{save_error}"))));
                    break;
                }
                let _ = tx.send(Event::NodeDone(run_id, node.clone(), answer.clone(), error.clone()));
                done.insert(node, error.map_or(Ok(answer), Err));
            }
            Some(Err(error)) => {
                let _ = tx.send(Event::NodeDone(run_id, "worker".into(), String::new(), Some(error.to_string())));
                break;
            }
            None => break,
        }
    }
    for node in &plan.nodes {
        if !done.contains_key(&node.id) && !started.contains(&node.id) {
            let message = if *cancelled.borrow() { "用户停止，未执行" } else { "依赖未完成，未执行" };
            progress.nodes.insert(node.id.clone(), crate::workflow::NodeProgress { state: "stopped".into(), result: Some(message.into()), model: None });
            let _ = tx.send(Event::NodeDone(run_id, node.id.clone(), String::new(), Some(message.into())));
        }
    }
    if let Err(error) = progress.save(&root) {
        let _ = tx.send(Event::NodeDone(run_id, "workflow".into(), String::new(), Some(format!("保存最终进度失败：{error}"))));
    }
    let _ = tx.send(Event::Done(run_id));
}
