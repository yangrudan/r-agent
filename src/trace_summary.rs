//! Offline, bounded-memory execution summaries. Never emits conversation/SSE bodies.
use crate::usage::TokenUsage;
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{BufRead, BufReader, Read},
    path::Path,
};

#[derive(Default, Serialize)]
pub struct Node {
    state: String,
    attempts: BTreeSet<String>,
    models: BTreeSet<String>,
    duration_ms: Option<u64>,
    checks_passed: usize,
    checks_failed: usize,
    failures: BTreeSet<String>,
    root_failure: Option<Value>,
    terminal_failure: Option<Value>,
    recoveries: Vec<Value>,
    dependencies: Vec<String>,
    blocked_by: Vec<String>,
    resumed: bool,
    usage: Value,
    #[serde(skip)]
    attempt_durations: BTreeMap<String, u64>,
}
#[derive(Default, Clone)]
struct Request {
    usage: TokenUsage,
    node_id: Option<String>,
    http_attempts: BTreeSet<u64>,
    skipped_models: BTreeSet<String>,
}
#[derive(Default, Serialize)]
pub struct Execution {
    task_passed: Option<u64>,
    task_required: Option<u64>,
    tool_successes: usize,
    tool_failures: usize,
    parser_errors: usize,
    http_errors: usize,
    failovers: usize,
    kind: String,
    status: String,
    duration_ms: Option<u64>,
    nodes: BTreeMap<String, Node>,
    plan_digest: Option<String>,
    checks_passed: usize,
    checks_failed: usize,
    recoveries: Vec<Value>,
    usage: Value,
    #[serde(skip)]
    requests: BTreeMap<String, Request>,
    #[serde(skip)]
    started: bool,
    #[serde(skip)]
    finished: bool,
}
#[derive(Default, Serialize)]
pub struct Summary {
    schema_version: u8,
    complete: bool,
    records: usize,
    warnings: BTreeSet<String>,
    executions: BTreeMap<String, Execution>,
}
fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}
fn usage(requests: &BTreeMap<String, Request>) -> Value {
    let mut totals = TokenUsage::default();
    for request in requests.values() {
        macro_rules! sum {($($field:ident),*)=>{$(if let Some(n)=request.usage.$field {totals.$field=Some(totals.$field.unwrap_or(0).saturating_add(n));})*};}
        sum!(input, output, reasoning, cached, total);
    }
    json!({"requests":requests.len(),"http_attempts":requests.values().map(|r|r.http_attempts.len()).sum::<usize>(),
        "skipped_models":requests.values().map(|r|r.skipped_models.len()).sum::<usize>(),
        "reported_requests":requests.values().filter(|r|r.usage.reported()).count(),
        "input_coverage":requests.values().filter(|r|r.usage.input.is_some()).count(),
        "output_coverage":requests.values().filter(|r|r.usage.output.is_some()).count(),"known_totals":totals})
}
fn blockers(
    id: &str,
    nodes: &BTreeMap<String, Node>,
    seen: &mut BTreeSet<String>,
) -> BTreeSet<String> {
    let mut result = BTreeSet::new();
    if !seen.insert(id.into()) {
        return result;
    }
    if let Some(node) = nodes.get(id) {
        for dep in &node.dependencies {
            if let Some(parent) = nodes.get(dep) {
                if matches!(parent.state.as_str(), "blocked" | "needs_review") {
                    let roots = blockers(dep, nodes, seen);
                    if roots.is_empty() {
                        result.insert(dep.clone());
                    } else {
                        result.extend(roots);
                    }
                } else if matches!(parent.state.as_str(), "failed" | "needs_review" | "stopped") {
                    result.insert(dep.clone());
                }
            }
        }
    }
    result
}

pub fn inspect(path: &Path) -> Result<Summary> {
    let mut reader = BufReader::new(File::open(path).context("无法读取trace摘要输入")?);
    let mut summary = Summary {
        schema_version: 1,
        complete: true,
        ..Default::default()
    };
    let mut bytes = 0usize;
    loop {
        let mut line = String::new();
        let count = match reader
            .by_ref()
            .take(20 * 1024 * 1024 + 1)
            .read_line(&mut line)
        {
            Ok(n) => n,
            Err(_) => {
                summary.warnings.insert("invalid_utf8_or_read_error".into());
                break;
            }
        };
        if count == 0 {
            break;
        }
        bytes += count;
        if count > 20 * 1024 * 1024 || bytes > 256 * 1024 * 1024 {
            summary.warnings.insert("read_limit_reached".into());
            break;
        }
        let row: Value = match serde_json::from_str(&line) {
            Ok(row) => row,
            Err(_) => {
                summary
                    .warnings
                    .insert("truncated_or_invalid_record".into());
                break;
            }
        };
        summary.records += 1;
        let Some(id) = row["workflow_id"]
            .as_str()
            .or_else(|| row["run_id"].as_str())
        else {
            summary.warnings.insert("missing_execution_id".into());
            continue;
        };
        let event = row["event"].as_str().unwrap_or("");
        let data = &row["data"];
        let group = summary.executions.entry(id.into()).or_default();
        if group.kind.is_empty() {
            group.kind = if row["workflow_id"].is_string() {
                "workflow"
            } else {
                "standalone"
            }
            .into();
        }
        match event {
            "parser_error" => group.parser_errors += 1,
            "tool_result" if data["ok"] == true => group.tool_successes += 1,
            "tool_result" if data["ok"] == false => group.tool_failures += 1,
            "http_error" => group.http_errors += 1,
            "model_failover" => group.failovers += 1,
            "workflow_started" => {
                group.started = true;
                group.kind = "workflow".into();
                for node in data["nodes"].as_array().into_iter().flatten() {
                    if let Some(id) = node["id"].as_str() {
                        group.nodes.entry(id.into()).or_default().dependencies =
                            strings(&node["depends_on"]);
                    }
                }
            }
            "planning_started" => {
                group.started = true;
                group.kind = "planning".into();
            }
            "run_start" if !row["workflow_id"].is_string() => {
                group.started = true;
            }
            "workflow_finished" | "planning_finished" => {
                group.finished = true;
                group.status = data["status"].as_str().unwrap_or("unknown").into();
                group.duration_ms = data["duration_ms"].as_u64();
                if let Some(nodes) = data["nodes"].as_object() {
                    for (id, state) in nodes {
                        group.nodes.entry(id.clone()).or_default().state =
                            state.as_str().unwrap_or("unknown").into();
                    }
                }
            }
            "run_end" if !row["workflow_id"].is_string() => {
                group.finished = true;
                group.task_passed = data["passed"].as_u64();
                group.task_required = data["required"].as_u64();
                group.status = if data["cancelled"] == true {
                    "cancelled"
                } else if let Some(state @ ("partial" | "needs_input" | "blocked" | "failed")) = data["status"].as_str() {
                    state
                } else if !data["error"].is_null() {
                    "failed"
                } else {
                    "succeeded"
                }
                .into();
                group.duration_ms = row["elapsed_ms"].as_u64();
            }
            "plan_created" | "plan_loaded" => {
                group.plan_digest = data["value_digest"].as_str().map(str::to_owned);
            }
            _ => {}
        }
        if let Some(request) = row["request_id"].as_str() {
            if matches!(event, "model_request" | "model_response" | "http_attempt" | "model_skipped") {
                let entry = group.requests.entry(request.into()).or_default();
                if let Some(node) = row["node_id"].as_str() {
                    entry.node_id = Some(node.into());
                }
                if event == "model_response" {
                    if let Ok(usage) = serde_json::from_value::<TokenUsage>(data["usage"].clone()) {
                        entry.usage.merge(&usage);
                    }
                }
                if event == "http_attempt" {
                    entry.http_attempts.insert(data["attempt"].as_u64().unwrap_or(1));
                }
                if event == "model_skipped" {
                    if let Some(model) = data["model"].as_str() { entry.skipped_models.insert(model.into()); }
                }
            }
        }
        let recovery = if matches!(
            event,
            "generation_recovery" | "protocol_recovery" | "node_retry_scheduled"
        ) {
            Some(
                json!({"failure":data["failure"],"action":data["action"],"reason":data["reason"],"delay_ms":data["delay_ms"],"attempt_id":row["attempt_id"]}),
            )
        } else {
            None
        };
        if let Some(recovery) = &recovery {
            group.recoveries.push(recovery.clone());
        }
        if matches!(event, "verification_check_passed" | "review_verification_passed") {
            group.checks_passed += 1;
        }
        if matches!(event, "verification_check_failed" | "review_verification_failed") {
            group.checks_failed += 1;
        }
        if let Some(node) = row["node_id"].as_str() {
            let entry = group.nodes.entry(node.into()).or_default();
            // Keep the first observed failure as a cause candidate; subsequent
            // cooldown / verification failures describe its effects, not a replacement.
            let cause = match event {
                "http_error" => Some(json!({"kind":"http_error","status":data["status"],"model":data["model"],"request_id":row["request_id"]})),
                "model_skipped" => Some(json!({"kind":"model_cooldown","model":data["model"],"request_id":row["request_id"]})),
                _ => None,
            };
            if let Some(cause) = cause {
                entry.failures.insert(if event == "http_error" { format!("http_{}",data["status"]) } else { "model_cooldown".into() });
                if entry.root_failure.is_none() { entry.root_failure = Some(cause.clone()); }
                entry.terminal_failure = Some(cause);
            }
            if matches!(event, "run_end" | "node_attempt_finished") {
                if let Some(attempt) = row["attempt_id"].as_str() {
                    if let Some(duration) = data["duration_ms"].as_u64().or_else(|| row["elapsed_ms"].as_u64()) {
                        entry.attempt_durations.insert(attempt.into(), duration);
                    }
                }
            }
            match event {
                "node_started" => {
                    entry.state = "running".into();
                    if let Some(id) = row["attempt_id"].as_str() {
                        entry.attempts.insert(id.into());
                    }
                }
                "node_finished" => {
                    entry.state = data["state"].as_str().unwrap_or("unknown").into();
                    if let Some(n) = data["duration_ms"].as_u64() {
                        entry.duration_ms = Some(entry.duration_ms.unwrap_or(0) + n);
                    }
                }
                "resume_skipped" => {
                    entry.state = "succeeded".into();
                    entry.resumed = true;
                }
                "dependency_invalidated" => {
                    entry.state = "needs_review".into();
                    entry.failures.insert("dependency_invalidated".into());
                }
                "model_selected" => {
                    if let Some(model) = data["model"].as_str() {
                        entry.models.insert(model.into());
                    }
                }
                "verification_check_passed" | "review_verification_passed" => entry.checks_passed += 1,
                "verification_check_failed" => {
                    entry.checks_failed += 1;
                    entry.failures.insert("verification_failed".into());
                }
                "review_verification_failed" => {
                    entry.checks_failed += 1;
                    entry.failures.insert("review_contract_failed".into());
                }
                "outputs_verification_failed" => {
                    entry.failures.insert("output_contract_failed".into());
                }
                "parser_error" => {
                    entry.failures.insert("protocol_or_validation_error".into());
                }
                "tool_result" if data["ok"] == false => {
                    entry.failures.insert("tool_failed".into());
                }
                _ => {}
            }
            if let Some(recovery) = recovery {
                entry.recoveries.push(recovery);
            }
        }
    }
    for group in summary.executions.values_mut() {
        group.usage = usage(&group.requests);
        if !group.started || !group.finished {
            group.status = "incomplete".into();
            summary.warnings.insert("missing_lifecycle_boundary".into());
        }
        if group.nodes.values().any(|n| n.state == "running") {
            summary.warnings.insert("unfinished_node".into());
        }
        for (id, node) in &mut group.nodes {
            if !node.attempt_durations.is_empty() {
                node.duration_ms = Some(node.attempt_durations.values().copied().sum());
            }
            node.usage = usage(
                &group
                    .requests
                    .iter()
                    .filter(|(_, r)| r.node_id.as_deref() == Some(id.as_str()))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            );
        }
        let blocked: Vec<_> = group
            .nodes
            .iter()
            .filter(|(_, n)| matches!(n.state.as_str(), "blocked" | "needs_review"))
            .map(|(id, _)| id.clone())
            .collect();
        for id in blocked {
            let causes = blockers(&id, &group.nodes, &mut BTreeSet::new());
            group.nodes.get_mut(&id).unwrap().blocked_by = causes.into_iter().collect();
        }
    }
    if summary.records == 0 {
        summary.warnings.insert("empty_trace".into());
    }
    summary.complete = summary.warnings.is_empty();
    Ok(summary)
}
fn cell(text: &str) -> String {
    text.replace('|', "\\|")
        .replace(['\n', '\r'], " ")
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}
pub fn markdown(summary: &Summary) -> String {
    let mut text = format!(
        "# 执行摘要\n\n记录：{} · 完整性：{}\n",
        summary.records,
        if summary.complete {
            "完整"
        } else {
            "不完整"
        }
    );
    if !summary.warnings.is_empty() {
        text.push_str(&format!(
            "\n注意：{}\n",
            summary
                .warnings
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    for (id, group) in &summary.executions {
        text.push_str(&format!(
            "\n## {}\n\n类型：{} · 状态：{} · 耗时：{}\n",
            cell(id),
            cell(&group.kind),
            cell(&group.status),
            group
                .duration_ms
                .map_or("未知".into(), |n| format!("{n} ms"))
        ));
        text.push_str(&format!(
            "\n工具成功 {} 次，失败 {} 次。解析或验收错误 {} 次，HTTP 错误 {} 次，模型切换 {} 次。\n",
            group.tool_successes, group.tool_failures, group.parser_errors, group.http_errors, group.failovers
        ));
        if let (Some(passed), Some(total @ 1..)) = (group.task_passed, group.task_required) {
            text.push_str(&format!("\n任务验收通过 {passed}/{total} 项。\n"));
        }
        let amount = |key: &str| {
            group.usage["known_totals"][key]
                .as_u64()
                .map_or("未知".into(), |n| n.to_string())
        };
        text.push_str(&format!(
            "\n已报告用量：入 {} · 出 {} · 思考 {}；有用量的请求 {}/{}（缺失值不按0计算）。\n",
            amount("input"),
            amount("output"),
            amount("reasoning"),
            group.usage["reported_requests"],
            group.usage["requests"]
        ));
        text.push_str(&format!("实际 HTTP 尝试：{}；模型因冷却跳过：{}；上述请求数为逻辑请求。\n", group.usage["http_attempts"], group.usage["skipped_models"]));
        if !group.nodes.is_empty() {
            text.push_str("\n| 节点 | 状态 | 尝试数 | 尝试累计耗时 | 验收通过/失败 | 阻塞来源 |\n|---|---|---:|---|---|---|\n");
            for (id, node) in &group.nodes {
                text.push_str(&format!(
                    "| {} | {}{} | {} | {} | {}/{} | {} |\n",
                    cell(id),
                    cell(&node.state),
                    if node.resumed {
                        "（恢复跳过）"
                    } else {
                        ""
                    },
                    node.attempts.len(),
                    node.duration_ms
                        .map_or("未知".into(), |n| format!("{n} ms")),
                    node.checks_passed,
                    node.checks_failed,
                    node.blocked_by
                        .iter()
                        .map(|s| cell(s))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        for (id, node) in &group.nodes {
            if let Some(cause) = &node.root_failure {
                let description = if cause["kind"] == "http_error" { format!("HTTP {}", cause["status"]) } else { "模型处于冷却期，请求未发送".into() };
                text.push_str(&format!("\n- {}：最初观测错误 {} · 模型 {} · 请求 {}{}\n", cell(id), description,
                    cell(cause["model"].as_str().unwrap_or("未知")), cell(cause["request_id"].as_str().unwrap_or("未知")),
                    if node.terminal_failure.as_ref().is_some_and(|c| c["kind"] == "model_cooldown") { "；后续请求被冷却拦截" } else { "" }));
            }
            if !node.models.is_empty() {
                text.push_str(&format!(
                    "\n- {}：模型 {}；已报告用量 {}\n",
                    cell(id),
                    cell(&node.models.iter().cloned().collect::<Vec<_>>().join(", ")),
                    format_args!(
                        "入 {} · 出 {}（覆盖 {}/{} 请求）",
                        node.usage["known_totals"]["input"]
                            .as_u64()
                            .map_or("未知".into(), |n| n.to_string()),
                        node.usage["known_totals"]["output"]
                            .as_u64()
                            .map_or("未知".into(), |n| n.to_string()),
                        node.usage["reported_requests"],
                        node.usage["requests"]
                    )
                ));
            }
        }
        for recovery in &group.recoveries {
            text.push_str(&format!(
                "\n- 恢复：{} → {}{}\n",
                cell(recovery["failure"].as_str().unwrap_or("node_retry")),
                cell(recovery["action"].as_str().unwrap_or("retry")),
                recovery["delay_ms"].as_u64().map_or(String::new(), |ms| format!("（等待 {ms} ms）"))
            ));
        }
    }
    text
}

#[cfg(test)]
pub fn export(path: &Path) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    export_for(path,None)
}
pub fn export_for(path: &Path, expected:Option<&str>) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let summary = inspect(path)?;
    if expected.is_some_and(|id|!summary.executions.contains_key(id)){anyhow::bail!("Trace路径已切换，当前文件不含本工作流；请读取归档文件，不能导出其他任务的摘要");}
    let json_path = path.with_extension("summary.json");
    let markdown_path = path.with_extension("summary.md");
    for (target, bytes) in [
        (&json_path, serde_json::to_vec_pretty(&summary)?),
        (&markdown_path, markdown(&summary).into_bytes()),
    ] {
        if let Ok(metadata) = target.symlink_metadata() {
            if !metadata.is_file() || metadata.nlink() != 1 {
                anyhow::bail!("摘要目标必须是独立普通文件");
            }
        }
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let temporary = target.with_extension(format!(
            "tmp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let result = (|| -> Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&temporary, target)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result?;
    }
    Ok((json_path, markdown_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_trace_preserves_http_cause_and_counts_real_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.jsonl");
        let mut rows = vec![
            json!({"event":"workflow_started","data":{"nodes":[{"id":"a","depends_on":[]},{"id":"b","depends_on":["a"]}]}}),
            json!({"event":"model_request","node_id":"a","request_id":"r1","data":{}}),
            json!({"event":"http_attempt","node_id":"a","request_id":"r1","data":{"attempt":1}}),
            json!({"event":"http_error","node_id":"a","request_id":"r1","data":{"status":429,"model":"fixture"}}),
            json!({"event":"run_end","node_id":"a","attempt_id":"a1","elapsed_ms":100,"data":{}}),
            json!({"event":"model_request","node_id":"a","request_id":"r2","data":{}}),
            json!({"event":"model_skipped","node_id":"a","request_id":"r2","data":{"model":"fixture","state":"Cooldown"}}),
            json!({"event":"run_end","node_id":"a","attempt_id":"a2","elapsed_ms":5,"data":{}}),
            json!({"event":"review_verification_failed","node_id":"a","data":{"error":"PRIVATE_BODY"}}),
            json!({"event":"node_finished","node_id":"a","data":{"state":"failed","duration_ms":5}}),
            json!({"event":"node_finished","node_id":"b","data":{"state":"blocked"}}),
            json!({"event":"workflow_finished","data":{"status":"failed"}}),
        ];
        for row in &mut rows { row["workflow_id"] = json!("w"); }
        std::fs::write(&path, rows.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
        let summary = inspect(&path).unwrap();
        let group = &summary.executions["w"];
        assert_eq!(group.usage["requests"], 2);
        assert_eq!(group.usage["http_attempts"], 1);
        assert_eq!(group.usage["skipped_models"], 1);
        assert_eq!(group.nodes["a"].duration_ms, Some(105));
        assert_eq!(group.nodes["a"].checks_failed, 1);
        assert_eq!(group.checks_failed, 1);
        assert_eq!(group.nodes["a"].root_failure.as_ref().unwrap()["status"], 429);
        assert_eq!(group.nodes["b"].blocked_by, vec!["a"]);
        let text = markdown(&summary);
        assert!(text.contains("HTTP 429"));
        assert!(!text.contains("PRIVATE_BODY"));
    }
    #[test]
    fn trace_summary_deduplicates_usage_and_explains_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.jsonl");
        let mut rows = vec![
            json!({"event":"workflow_started","data":{"nodes":[{"id":"a","depends_on":[]},{"id":"b","depends_on":["a"]}]}}),
            json!({"event":"model_request","node_id":"a","request_id":"r","data":{"conversation":"PRIVATE_BODY"}}),
            json!({"event":"model_response","node_id":"a","request_id":"r","data":{"usage":{"input":10,"output":2},"content":"PRIVATE_BODY"}}),
            json!({"event":"model_response","node_id":"a","request_id":"r","data":{"usage":{"input":10,"output":2}}}),
            json!({"event":"node_finished","node_id":"a","data":{"state":"failed"}}),
            json!({"event":"node_finished","node_id":"b","data":{"state":"blocked"}}),
            json!({"event":"workflow_finished","data":{"status":"failed","nodes":{"a":"failed","b":"blocked"},"duration_ms":50}}),
        ];
        for row in &mut rows {
            row["workflow_id"] = json!("w");
        }
        std::fs::write(
            &path,
            rows.iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let result = inspect(&path).unwrap();
        assert!(result.complete);
        let group = &result.executions["w"];
        assert_eq!(group.usage["known_totals"]["input"], 10);
        assert_eq!(group.nodes["b"].blocked_by, vec!["a"]);
        assert!(!markdown(&result).contains("PRIVATE_BODY"));
        assert!(!serde_json::to_string(&result)
            .unwrap()
            .contains("PRIVATE_BODY"));
        assert!(export_for(&path,Some("another_workflow")).is_err());
        let (json_path, md_path) = export(&path).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&json_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!std::fs::read_to_string(md_path)
            .unwrap()
            .contains("PRIVATE_BODY"));
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n{partial")
            .unwrap();
        assert!(!inspect(&path).unwrap().complete);
        println!("TRACE_SUMMARY: usage deduplicated; blocked b -> a; bodies excluded; partial trace detected");
    }
    use std::io::Write;
}
