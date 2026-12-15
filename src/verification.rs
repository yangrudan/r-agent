//! Frozen node contracts, checked against client observations and disk, never assistant claims.
use crate::{message::{Message, ToolOutcome}, tools::Sandbox};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, io::Read, path::{Component, Path}};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Check {
    Read { path: String },
    File { path: String, contains: Vec<String> },
    Json { path: String, pointer: String, equals: serde_json::Value },
    Command { command: String, inputs: Vec<String>, #[serde(default)] output_contains: Vec<String>, #[serde(default)] min_tests: Option<u64> },
}

pub fn relative_path(path: &str) -> Result<()> {
    if path.is_empty() || path.len() > 4096 || Path::new(path).is_absolute()
        || Path::new(path).components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
        || Path::new(path).components().any(|c| matches!(c.as_os_str().to_str(), Some(".git" | ".r-agent"))) {
        bail!("验收路径必须位于工作区，不能访问受保护目录：{path}");
    }
    Ok(())
}
impl Check {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Read { path } => relative_path(path)?,
            Self::File { path, contains } => {
                relative_path(path)?;
                if contains.is_empty() || contains.len() > 16 || contains.iter().any(|s| s.trim().is_empty() || s.len() > 4096) { bail!("文件验收必须有 1-16 个非空内容断言"); }
            }
            Self::Json { path, pointer, equals } => {
                relative_path(path)?;
                if (!pointer.is_empty() && !pointer.starts_with('/')) || serde_json::to_vec(equals)?.len() > 32768 { bail!("JSON 验收断言无效或过大"); }
            }
            Self::Command { command, inputs, output_contains, min_tests } => {
                if command.trim().is_empty() || command.len() > 16384 || command.trim() != command { bail!("验收命令为空、过长或有首尾空白"); }
                if inputs.is_empty() || inputs.len() > 32 { bail!("命令验收必须声明 1-32 个输入文件或目录"); }
                for input in inputs { relative_path(input)?; }
                if output_contains.len() > 16 || output_contains.iter().any(|s| s.trim().is_empty() || s.len() > 4096) { bail!("命令输出断言无效"); }
                if output_contains.is_empty() && min_tests.is_none() && !unittest_command(command) { bail!("命令验收必须声明输出断言或 min_tests"); }
                if let Some(count) = min_tests {
                    if *count == 0 || !unittest_command(command) {
                        bail!("min_tests 仅支持真实 python unittest 命令且必须大于零");
                    }
                }
            }
        }
        Ok(())
    }
    fn paths(&self) -> Vec<String> {
        match self { Self::Read { path } | Self::File { path, .. } | Self::Json { path, .. } => vec![path.clone()], Self::Command { inputs, .. } => inputs.clone() }
    }
}

fn unittest_command(command: &str) -> bool {
    ["python3 -m unittest", "python -m unittest"].iter().any(|p| command == *p || command.starts_with(&format!("{p} ")))
}

fn json_assertion(sandbox: &Sandbox, path: &str, pointer: &str, expected: &serde_json::Value) -> Result<()> {
    let value: serde_json::Value = serde_json::from_slice(&file_bytes(sandbox, path)?)?;
    if value.pointer(pointer) != Some(expected) { bail!("JSON 文件 {path} 在 {pointer} 的实际值与冻结断言不一致"); }
    Ok(())
}

pub type Fingerprints = BTreeMap<String, String>;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt { pub checks: Vec<Check>, pub fingerprints: Fingerprints, pub strict_fingerprints: Fingerprints }

pub(crate) fn file_bytes(sandbox: &Sandbox, path: &str) -> Result<Vec<u8>> {
    relative_path(path)?;
    let logical = path;
    let path = sandbox.resolve(path, false)?;
    let review_artifact = sandbox.review.as_ref().and_then(|review| review.artifact_path(logical));
    if !path.starts_with(&sandbox.root) && review_artifact.as_ref() != Some(&path) { bail!("验收只支持工作区内文件"); }
    let mut bytes = Vec::new();
    crate::tools::regular_file(&path)?.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 16 * 1024 * 1024 { bail!("验收文件超出 16 MiB 预算"); }
    Ok(bytes)
}

/// Bound directory traversal; track membership as well as bytes. No symlink traversal.
pub fn capture(sandbox: &Sandbox, paths: &[String]) -> Result<Fingerprints> {
    let mut pending = paths.to_vec();
    let mut seen_paths = std::collections::BTreeSet::new();
    let mut found = BTreeMap::new();
    let mut bytes_left = 16 * 1024 * 1024usize;
    let mut visited = 0;
    while let Some(relative) = pending.pop() {
        relative_path(&relative)?;
        if let Some(artifact) = sandbox.review.as_ref().and_then(|review| review.artifact_path(&relative)) {
            if !seen_paths.insert(artifact) { continue; }
            let bytes = file_bytes(sandbox, &relative)?;
            bytes_left = bytes_left.checked_sub(bytes.len()).context("验收输入总量超过 16 MiB")?;
            if found.insert(relative.clone(), format!("{:x}", Sha256::digest(&bytes))).is_some() { bail!("验收输入路径指纹键冲突"); }
            continue;
        }
        let canonical = sandbox.resolve(&relative, false)?;
        visited += 1;
        if visited > 512 { bail!("验收输入超出 512 个条目预算"); }
        let candidate = sandbox.root.join(&relative);
        // Reject symlinks in any component, including ancestor directories.
        let mut ancestor = sandbox.root.clone();
        for component in Path::new(&relative).components() {
            ancestor.push(component);
            if fs::symlink_metadata(&ancestor)?.file_type().is_symlink() { bail!("验收输入不能包含符号链接：{relative}"); }
        }
        if !seen_paths.insert(canonical) { continue; }
        let path = sandbox.resolve(&relative, false)?;
        if !path.starts_with(&sandbox.root) { bail!("验收输入超出工作区"); }
        let metadata = fs::symlink_metadata(&candidate)?;
        let key = path.strip_prefix(&sandbox.root)?.to_str().context("验收路径不是 UTF-8")?.to_owned();
        if metadata.is_dir() {
            if found.insert(format!("dir:{key}"), "directory".into()).is_some() { bail!("验收输入路径指纹键冲突"); }
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                if matches!(entry.file_name().to_str(), Some(".git" | ".r-agent" | "__pycache__" | "target" | "node_modules")) { continue; }
                pending.push(entry.path().strip_prefix(&sandbox.root)?.to_str().context("验收路径不是 UTF-8")?.to_owned());
            }
        } else if metadata.is_file() {
            let bytes = file_bytes(sandbox, &relative)?;
            bytes_left = bytes_left.checked_sub(bytes.len()).context("验收输入总量超过 16 MiB")?;
            if found.insert(key, format!("{:x}", Sha256::digest(&bytes))).is_some() { bail!("验收输入路径指纹键冲突"); }
        } else { bail!("验收输入必须是普通文件或目录：{relative}"); }
    }
    Ok(found)
}

fn selected_inputs(sandbox: &Sandbox, paths: &[String], fingerprints: &Fingerprints) -> Result<Fingerprints> {
    let mut prefixes=Vec::new();
    for path in paths {
        let resolved=sandbox.resolve(path,false)?;
        prefixes.push(resolved.strip_prefix(&sandbox.root)?.to_str().context("验收路径不是 UTF-8")?.to_owned());
    }
    Ok(fingerprints.iter().filter(|(key,value)| {
        let path=if value.as_str()=="directory" { key.strip_prefix("dir:").unwrap_or(key) } else { key.as_str() };
        prefixes.iter().any(|prefix| prefix.is_empty() || path==prefix || path.starts_with(&format!("{prefix}/")))
    }).map(|(k,v)|(k.clone(),v.clone())).collect())
}

// Pair the canonical invocation with the immediately following client receipt.
// Even failures, which carry no command metadata, supersede earlier attempts.
pub fn last_command<'a>(history: &'a [Message], command: &str) -> Option<(usize, &'a ToolOutcome)> {
    history.windows(2).enumerate().rev().find_map(|(i, pair)| {
        let [Message::Assistant(text), Message::ToolResult { name, outcome }] = pair else { return None };
        if name != "execute_shell" { return None; }
        let call = serde_json::from_str::<crate::parser::ToolCall>(text).ok()?;
        (call.kind == "tool_call" && call.name == "execute_shell" && call.arguments["command"] == command)
            .then_some((i + 1, outcome))
    })
}

pub fn command_inputs(checks: &[Check], command: &str) -> Option<Vec<String>> {
    let mut inputs = Vec::new();
    for check in checks {
        if let Check::Command { command: expected, inputs: declared, .. } = check {
            if expected == command { inputs.extend(declared.iter().cloned()); }
        }
    }
    (!inputs.is_empty()).then_some(inputs)
}

#[cfg(test)]
pub fn evaluate(checks: &[Check], sandbox: &Sandbox, history: &[Message]) -> Result<Receipt> {
    evaluate_traced(checks, sandbox, history, None, "untraced")
}
pub fn evaluate_traced(checks: &[Check], sandbox: &Sandbox, history: &[Message], trace: Option<&crate::trace::Trace>, gate: &str) -> Result<Receipt> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let owned=trace.map(|t|t.child_span(&format!("verification:{id}")));
    let trace=owned.as_ref();
    let started = std::time::Instant::now();
    if let Some(t) = trace { t.log("verification_started", serde_json::json!({"verification_id":id,"gate":gate,"checks":checks.len()})); }
    let result = evaluate_impl(checks, sandbox, history, trace, id);
    if let Some(t) = trace {
        let mut data = serde_json::json!({"verification_id":id,"gate":gate,"duration_ms":started.elapsed().as_millis(),"ok":result.is_ok()});
        if let Err(error) = &result { data["error"] = serde_json::json!(format!("{error:#}")); }
        if let Ok(receipt) = &result { data["fingerprints"] = serde_json::json!(receipt.fingerprints); }
        t.log(if result.is_ok() { "verification_passed" } else { "verification_failed" }, data);
    }
    result
}
fn evaluate_impl(checks: &[Check], sandbox: &Sandbox, history: &[Message], trace: Option<&crate::trace::Trace>, id: u64) -> Result<Receipt> {
    if checks.is_empty() { bail!("节点没有冻结的验收条件，请重新 /plan"); }
    let paths: Vec<_> = checks.iter().flat_map(Check::paths).collect();
    let initial = capture(sandbox, &paths).inspect_err(|error| {
        if let Some(t) = trace {
            let index = checks.iter().position(|check| capture(sandbox, &check.paths()).is_err());
            t.log("verification_check_failed", serde_json::json!({"verification_id":id,"check_index":index,"stage":"capture","error":format!("{error:#}")}));
        }
    }).context("验收输入或交付文件不存在/不可访问")?;
    let test_count = regex::Regex::new(r"(?m)^Ran (\d+) tests? in ")?;
    let test_ok = regex::Regex::new(r"(?m)^OK(?:\s|$)")?;
    for (index, check) in checks.iter().enumerate() {
        let mut detail = serde_json::to_value(check)?;
        if trace.is_none_or(|t| !t.content_enabled()) {
            detail.as_object_mut().unwrap().retain(|key,_| matches!(key.as_str(), "type"|"path"|"pointer"));
        }
        let started = std::time::Instant::now();
        if let Some(t)=trace { t.log("verification_check_started",serde_json::json!({"verification_id":id,"check_index":index,"check":detail})); }
        let result = (|| -> Result<()> {
        check.validate()?;
        match check {
            Check::File { path, contains } => {
                let bytes = file_bytes(sandbox, path)?;
                let text = std::str::from_utf8(&bytes).context("验收交付物不是 UTF-8 文本")?;
                for marker in contains { if !text.contains(marker) { bail!("交付文件 {path} 缺少必需内容：{marker}"); } }
            }
            Check::Json { path, pointer, equals } => json_assertion(sandbox, path, pointer, equals)?,
            Check::Read { path } => {
                let resolved = sandbox.resolve(path, false)?;
                let bytes = file_bytes(sandbox, path)?;
                let text = std::str::from_utf8(&bytes)?;
                let lines: Vec<_> = text.lines().collect();
                let observed = history.iter().any(|message| {
                    let Message::ToolResult { name, outcome: ToolOutcome::Success(data) } = message else { return false; };
                    if name != "read_file" || data["path"].as_str() != resolved.to_str() { return false; }
                    let Some(content) = data["content"].as_str() else { return false; };
                    if content.is_empty() { return bytes.is_empty(); }
                    content.lines().all(|line| {
                        line.split_once(": ").and_then(|(number, observed)| number.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).map(|n| lines.get(n).is_some_and(|current| *current == observed))).unwrap_or(false)
                    })
                });
                if !observed { bail!("缺少文件 {path} 的真实且仍有效的 read_file 观察"); }
            }
            Check::Command { command, inputs, output_contains, min_tests } => {
                let current = capture(sandbox, inputs)?;
                let (_, attempt) = last_command(history, command)
                    .with_context(|| format!("缺少验收命令的真实记录：{command}"))?;
                let ToolOutcome::Success(evidence) = attempt else { bail!("最近一次验收命令未成功：{command}"); };
                if evidence["command"] != command.as_str() { bail!("验收命令结果与调用不匹配"); }
                let recorded: Fingerprints = serde_json::from_value(evidence["verification_inputs"].clone()).context("命令缺少客户端输入指纹")?;
                if evidence["exit_code"].as_i64() != Some(0) || evidence["verification_inputs_unchanged"] != true || selected_inputs(sandbox, inputs, &recorded)? != current {
                    bail!("命令验证失败或输入已变化，必须重新运行：{command}");
                }
                if evidence["truncated"] == true { bail!("验收命令输出已截断，不能证明完成：{command}"); }
                let output = format!("{}\n{}", evidence["stdout"].as_str().unwrap_or_default(), evidence["stderr"].as_str().unwrap_or_default());
                for marker in output_contains { if !output.contains(marker) { bail!("命令输出缺少必需内容：{marker}"); } }
                // This floor belongs to the executor, not the planning model.
                let required_tests = if unittest_command(command) { Some(min_tests.unwrap_or(1).max(1)) } else { *min_tests };
                if let Some(minimum) = required_tests {
                    let count = test_count.captures(&output).and_then(|m| m[1].parse::<u64>().ok()).unwrap_or(0);
                    if count < minimum || !test_ok.is_match(&output) { bail!("测试数量不足或未通过：实际 {count}，至少 {minimum}"); }
                }
            }
        }
        Ok(())
        })();
        if let Some(t)=trace {
            let mut data=serde_json::json!({"verification_id":id,"check_index":index,"duration_ms":started.elapsed().as_millis(),"check":detail});
            if let Err(error)=&result { data["error"]=serde_json::json!(format!("{error:#}")); }
            t.log(if result.is_ok(){"verification_check_passed"}else{"verification_check_failed"},data);
        }
        result?;
    }
    if initial != capture(sandbox, &paths)? { bail!("验收过程中输入发生变化，需重新验证"); }
    let strict: Vec<_> = checks.iter().filter(|c| !matches!(c, Check::File { .. } | Check::Json { .. })).flat_map(Check::paths).collect();
    Ok(Receipt { checks: checks.to_vec(), fingerprints: initial, strict_fingerprints: capture(sandbox, &strict)? })
}

pub fn revalidate(receipt: &Receipt, checks: &[Check], sandbox: &Sandbox) -> Result<()> {
    if receipt.checks != checks || checks.is_empty() { bail!("验收契约与记录不匹配"); }
    for check in checks {
        check.validate()?;
        if let Check::Json { path, pointer, equals } = check { json_assertion(sandbox, path, pointer, equals)?; }
        if let Check::File { path, contains } = check {
            let bytes = file_bytes(sandbox, path)?;
            let text = std::str::from_utf8(&bytes)?;
            if contains.iter().any(|marker| !text.contains(marker)) { bail!("文件 {path} 不再满足验收条件"); }
        }
    }
    let strict: Vec<_> = checks.iter().filter(|c| !matches!(c, Check::File { .. } | Check::Json { .. })).flat_map(Check::paths).collect();
    if capture(sandbox, &strict)? != receipt.strict_fingerprints { bail!("已读取或已运行验证的输入发生变化，节点结果失效"); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::json;
    fn sandbox(root: &Path) -> Sandbox {
        let mut config = crate::config::Config::parse_from(["R"]);
        config.workspace = root.into(); Sandbox::new(&config).unwrap()
    }
    fn file(path: &str) -> Check { Check::File { path: path.into(), contains: vec!["def test_".into()] } }
    #[test]
    fn trace_verification_records_exact_failed_check() {
        let root=tempfile::tempdir().unwrap();let sandbox=sandbox(root.path());let path=root.path().join("trace.jsonl");
        let trace=crate::trace::Trace::open(&path,false,None).unwrap();
        let checks=vec![Check::Json{path:"report.json".into(),pointer:"/ok".into(),equals:serde_json::json!(true)}];
        std::fs::write(root.path().join("report.json"),r#"{"ok":false}"#).unwrap();
        assert!(evaluate_traced(&checks,&sandbox,&[],Some(&trace),"executor").is_err());
        std::fs::write(root.path().join("report.json"),r#"{"ok":true}"#).unwrap();
        evaluate_traced(&checks,&sandbox,&[],Some(&trace),"executor").unwrap();trace.check().unwrap();
        let rows:Vec<serde_json::Value>=std::fs::read_to_string(path).unwrap().lines().map(|s|serde_json::from_str(s).unwrap()).collect();
        let failed=rows.iter().find(|r|r["event"]=="verification_check_failed").unwrap();
        assert_eq!(failed["data"]["check_index"],0);assert_eq!(failed["data"]["check"]["pointer"],"/ok");
        assert!(failed["data"]["check"].get("equals").is_none());
        assert!(rows.iter().any(|r|r["event"]=="verification_passed" && r["data"]["gate"]=="executor"));
        println!("TRACE_VERIFICATION: exact check, failure, repair, pass, metadata mode");
    }
    #[test]
    fn english_promise_and_missing_artifact_cannot_satisfy_contract() {
        let root = tempfile::tempdir().unwrap(); let sandbox = sandbox(root.path());
        let history = vec![Message::Assistant("Spec read. Now let me check the existing implementation and app structure to write accurate integration tests.".into())];
        assert!(evaluate(&[file("test_cli.py")], &sandbox, &history).is_err());
        fs::write(root.path().join("test_cli.py"), "TODO tests later").unwrap();
        assert!(evaluate(&[file("test_cli.py")], &sandbox, &history).is_err());
        fs::write(root.path().join("test_cli.py"), "def test_cli(): pass").unwrap();
        let receipt = evaluate(&[file("test_cli.py")], &sandbox, &history).unwrap();
        fs::write(root.path().join("test_cli.py"), "removed").unwrap();
        assert!(revalidate(&receipt, &[file("test_cli.py")], &sandbox).is_err());
    }
    #[test]
    fn commands_require_exact_fresh_client_evidence_and_nonzero_tests() {
        let root = tempfile::tempdir().unwrap(); let sandbox = sandbox(root.path());
        fs::write(root.path().join("source.py"), "version one").unwrap();
        let checks = vec![Check::Command { command: "python3 -m unittest discover -s tests -v".into(), inputs: vec!["source.py".into()], output_contains: vec!["OK".into()], min_tests: Some(1) }];
        let result = |command: &str, tests: u64| Message::tool_result("execute_shell", ToolOutcome::Success(json!({"command":command,"exit_code":0,"stdout":"","stderr":format!("Ran {tests} tests in 0.001s\n\nOK\n"),"verification_inputs_unchanged":true,"verification_inputs":capture(&sandbox,&["source.py".into()]).unwrap()})));
        let history_for = |command: &str, tests| vec![Message::Assistant(json!({"type":"tool_call","name":"execute_shell","arguments":{"command":command}}).to_string()), result(command,tests)];
        assert!(evaluate(&checks, &sandbox, &history_for("echo OK", 10)).is_err());
        assert!(evaluate(&checks, &sandbox, &history_for("python3 -m unittest discover -s tests -v", 0)).is_err());
        let mut default_floor = checks.clone();
        if let Check::Command { min_tests, .. } = &mut default_floor[0] { *min_tests = None; }
        assert!(evaluate(&default_floor, &sandbox, &history_for("python3 -m unittest discover -s tests -v", 0)).is_err());
        let history = history_for("python3 -m unittest discover -s tests -v", 2);
        let mut failed_later = history.clone();
        failed_later.push(history[0].clone());
        failed_later.push(Message::tool_result("execute_shell",ToolOutcome::Failure("latest attempt failed".into())));
        assert!(evaluate(&checks, &sandbox, &failed_later).is_err());
        let receipt = evaluate(&checks, &sandbox, &history).unwrap();
        fs::write(root.path().join("source.py"), "version two").unwrap();
        assert!(evaluate(&checks, &sandbox, &history).is_err());
        assert!(revalidate(&receipt, &checks, &sandbox).is_err());
    }
    #[test]
    fn overlapping_user_command_rules_share_proof_but_detect_deleted_inputs() {
        let root=tempfile::tempdir().unwrap();let sandbox=sandbox(root.path());
        fs::write(root.path().join("app.py"),"source").unwrap();fs::create_dir(root.path().join("tests")).unwrap();fs::write(root.path().join("tests/test_a.py"),"test").unwrap();
        let command="python3 -m unittest discover -s tests -v";
        let checks=vec![
            Check::Command { command:command.into(),inputs:vec!["app.py".into()],output_contains:vec!["OK".into()],min_tests:None },
            Check::Command { command:command.into(),inputs:vec!["app.py".into(),"tests".into()],output_contains:vec![],min_tests:Some(2) },
        ];
        let history=vec![Message::Assistant(json!({"type":"tool_call","name":"execute_shell","arguments":{"command":command}}).to_string()),Message::tool_result("execute_shell",ToolOutcome::Success(json!({"command":command,"exit_code":0,"verification_inputs_unchanged":true,"verification_inputs":capture(&sandbox,&["app.py".into(),"tests".into()]).unwrap(),"stderr":"Ran 2 tests in 0.001s\n\nOK\n"})))];
        assert!(evaluate(&checks,&sandbox,&history).is_ok());
        fs::remove_file(root.path().join("tests/test_a.py")).unwrap();assert!(evaluate(&checks,&sandbox,&history).is_err());
        fs::write(root.path().join("dir:tests"),"file with type-like prefix").unwrap();
        assert!(capture(&sandbox,&["tests".into(),"dir:tests".into()]).is_err());
    }
    #[test]
    fn json_rules_compare_typed_values_in_actual_output() {
        let root = tempfile::tempdir().unwrap();let sandbox=sandbox(root.path());
        let checks=vec![Check::Json {path:"report.json".into(),pointer:"/total".into(),equals:json!("203.53")}];
        fs::write(root.path().join("report.json"),r#"{"total":"203.53"}"#).unwrap();
        let receipt=evaluate(&checks,&sandbox,&[]).unwrap();
        fs::write(root.path().join("report.json"),r#"{"total":203.53}"#).unwrap();
        assert!(evaluate(&checks,&sandbox,&[]).is_err());assert!(revalidate(&receipt,&checks,&sandbox).is_err());
    }
    #[test]
    fn read_checks_require_observation_not_just_an_existing_file() {
        let root = tempfile::tempdir().unwrap(); let sandbox = sandbox(root.path());
        fs::write(root.path().join("SPEC.md"), "real specification\n").unwrap();
        let checks = vec![Check::Read { path: "SPEC.md".into() }];
        assert!(evaluate(&checks, &sandbox, &[]).is_err());
        let history = vec![Message::tool_result("read_file", ToolOutcome::Success(json!({"path":root.path().join("SPEC.md"),"content":"1: real specification\n"})))];
        let receipt = evaluate(&checks, &sandbox, &history).unwrap();
        fs::write(root.path().join("SPEC.md"), "different specification\n").unwrap();
        assert!(evaluate(&checks, &sandbox, &history).is_err());
        assert!(revalidate(&receipt, &checks, &sandbox).is_err());
    }
    #[test]
    fn directory_membership_and_symlinks_invalidate_evidence() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap(); let sandbox = sandbox(root.path());
        fs::create_dir(root.path().join("tests")).unwrap();
        let before = capture(&sandbox, &["tests".into()]).unwrap();
        fs::write(root.path().join("tests/test_new.py"), "new test").unwrap();
        assert_ne!(before, capture(&sandbox, &["tests".into()]).unwrap());
        symlink(root.path().join("tests"),root.path().join("alias")).unwrap();
        assert!(capture(&sandbox, &["alias/test_new.py".into()]).is_err());
        assert!(relative_path("../outside").is_err());
        assert!(relative_path(".r-agent/operations.jsonl").is_err());
    }
}
