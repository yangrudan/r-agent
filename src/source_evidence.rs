//! Source-reading requirements are derived only from user turns, never model output.
use crate::{
    message::{Message, ToolOutcome},
    parser::ToolCall,
    tools::{self, Plan, Sandbox},
};
use anyhow::{bail, Result};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn requests_source(text: &str) -> bool {
    let text = text.to_lowercase();
    if [
        "不用读代码",
        "不要读代码",
        "不需要读源码",
        "do not read code",
    ]
    .iter()
    .any(|s| text.contains(s))
    {
        return false;
    }
    let explicit = [
        "阅读代码",
        "读代码",
        "读源码",
        "阅读源码",
        "分析源码",
        "代码审查",
        "review code",
        "read source",
        "read the code",
        "code review",
    ]
    .iter()
    .any(|s| text.contains(s));
    // Users commonly ask to explain or analyze uncommitted/changed files
    // without saying the word "code". That is still a source-analysis task;
    // otherwise a model can summarize `git diff`/`cat` Shell output and claim
    // it read every file without producing verifiable read_file evidence.
    let changed_files = [
        "改动的文件",
        "修改的文件",
        "变更的文件",
        "未提交的修改",
        "未提交改动",
        "uncommitted changes",
        "changed files",
        "modified files",
    ]
    .iter()
    .any(|s| text.contains(s));
    let analysis = [
        "分析",
        "讲解",
        "解释",
        "审查",
        "review",
        "analyze",
        "explain",
    ]
    .iter()
    .any(|s| text.contains(s));
    explicit || (changed_files && analysis)
}
fn source(path: &Path) -> bool {
    if path.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(".git" | ".r-agent" | "node_modules" | "target" | "vendor" | "docs" | "doc")
        )
    }) {
        return false;
    }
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
fn explicit_targets(text: &str) -> Vec<PathBuf> {
    text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '"' | '\'' | '，' | '。' | ',' | ';' | '；' | '（' | '）'
            )
    })
    .filter(|s| s.starts_with('/'))
    .filter_map(|s| std::fs::canonicalize(s).ok())
    .collect()
}
pub fn required(history: &[Message], task_start: usize) -> bool {
    history[task_start..]
        .iter()
        .any(|m| matches!(m, Message::User(text) if requests_source(text)))
}

pub fn evaluate(
    history: &[Message],
    task_start: usize,
    sandbox: &Sandbox,
    answer: &str,
) -> Result<()> {
    if !required(history, task_start) {
        return Ok(());
    }
    let mut targets = history[task_start..]
        .iter()
        .filter_map(|m| {
            if let Message::User(s) = m {
                Some(explicit_targets(s))
            } else {
                None
            }
        })
        .flatten()
        .collect::<Vec<_>>();
    if targets.is_empty() {
        targets = history[..task_start]
            .iter()
            .rev()
            .filter_map(|m| {
                if let Message::User(s) = m {
                    let p = explicit_targets(s);
                    (!p.is_empty()).then_some(p)
                } else {
                    None
                }
            })
            .next()
            .unwrap_or_default();
    }
    if targets.is_empty() {
        targets.push(sandbox.root.clone());
    }
    // Only a real read attempt against the target can justify a blocked report.
    if answer.starts_with("SOURCE_REVIEW_BLOCKED:") {
        let failed = history[task_start..].windows(2).any(|pair| {
            let (
                Message::Assistant(call),
                Message::ToolResult {
                    name,
                    outcome: ToolOutcome::Failure(_),
                },
            ) = (&pair[0], &pair[1])
            else {
                return false;
            };
            if name != "read_file" {
                return false;
            }
            let Ok(crate::parser::Action::Tool(call)) = crate::parser::parse(call) else {
                return false;
            };
            let Some(path) = call.arguments["path"].as_str() else {
                return false;
            };
            let path = Path::new(path);
            let full = if path.is_absolute() {
                path.to_path_buf()
            } else {
                sandbox.root.join(path)
            };
            source(&full) && targets.iter().any(|t| full == *t || full.starts_with(t))
        });
        if failed {
            return Ok(());
        }
        bail!("源码审查不能无证据声称阻塞；先尝试真实读取目标源码");
    }
    let mut evidence = Vec::new();
    let mut known_paths = std::collections::BTreeSet::new();
    for m in &history[task_start..] {
        let Message::ToolResult {
            name,
            outcome: ToolOutcome::Success(data),
        } = m
        else {
            continue;
        };
        if name != "read_file" {
            continue;
        }
        let Some(path) = data["path"].as_str().map(Path::new) else {
            continue;
        };
        if !source(path) || !targets.iter().any(|t| path == t || path.starts_with(t)) {
            continue;
        }
        known_paths.insert(path.to_string_lossy().into_owned());
        let Some(content) = data["content"].as_str().filter(|c| !c.trim().is_empty()) else {
            continue;
        };
        let first = content
            .lines()
            .next()
            .and_then(|s| s.split_once(':'))
            .and_then(|(n, _)| n.parse::<u64>().ok());
        let last = content
            .lines()
            .last()
            .and_then(|s| s.split_once(':'))
            .and_then(|(n, _)| n.parse::<u64>().ok());
        let (Some(start), Some(end)) = (first, last) else {
            continue;
        };
        let call = ToolCall {
            kind: "tool_call".into(),
            name: "read_file".into(),
            arguments: json!({"path":path,"start_line":start,"end_line":end}),
        };
        if let Ok(Plan::Read(current)) = tools::prepare(sandbox, &call) {
            if current["content"]
                .as_str()
                .is_some_and(|s| Sha256::digest(s.as_bytes()) == Sha256::digest(content.as_bytes()))
            {
                evidence.push((path.to_string_lossy().into_owned(), start, end));
            }
        }
    }
    if evidence.is_empty() {
        bail!("源码证据不足：本任务必须通过 read_file 读取目标项目源码；目录、grep、文档和 Shell 回显不算源码阅读。已有证据过期时重新读取。无法读取则先取得真实失败结果，再用 SOURCE_REVIEW_BLOCKED: 报告具体阻塞");
    }
    // At least one verifiable citation, plus reject fabricated explicit path:line citations.
    let citations = regex::Regex::new(r"([\w./-]+\.(?:rs|py|js|jsx|ts|tsx|go|c|h|cpp|hpp|cc|java|kt|swift|cs|rb|sh|r|R|lua|vue|svelte)):(\d+)(?:-(\d+))?").unwrap();
    let mut cited = false;
    for capture in citations.captures_iter(answer) {
        let line = capture[2].parse::<u64>().unwrap_or(0);
        let last_line = capture
            .get(3)
            .map_or(line, |n| n.as_str().parse::<u64>().unwrap_or(u64::MAX));
        let path = Path::new(&capture[1]);
        let paths = known_paths
            .iter()
            .filter(|p| {
                Path::new(p) == path || (!path.is_absolute() && Path::new(p).ends_with(path))
            })
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        let valid = paths.len() == 1
            && evidence.iter().any(|(p, start, end)| {
                paths.contains(p.as_str())
                    && line >= *start
                    && last_line >= line
                    && last_line <= *end
            });
        if !valid {
            bail!(
                "源码引用未被本任务有效读取覆盖：{}；请实际读取对应行段",
                &capture[0]
            );
        }
        cited = true;
    }
    if !cited {
        bail!("源码分析需至少引用一个已读取的路径:行号，将结论连接到真实源码证据；读取本身不代表分析结论已验证");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    #[test]
    fn docs_shell_and_stale_reads_cannot_complete_source_review() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.py"), "def run():\n    return 42\n").unwrap();
        let cfg =
            crate::config::Config::parse_from(["R", "--workspace", dir.path().to_str().unwrap()]);
        let sandbox = Sandbox::new(&cfg).unwrap();
        let mut h = vec![
            Message::User("请阅读代码".into()),
            Message::tool_result(
                "execute_shell",
                ToolOutcome::Success(json!({"stdout":"a.py"})),
            ),
        ];
        assert!(evaluate(&h, 0, &sandbox, "done").is_err());
        let call = ToolCall {
            kind: "tool_call".into(),
            name: "read_file".into(),
            arguments: json!({"path":"a.py"}),
        };
        let Plan::Read(data) = tools::prepare(&sandbox, &call).unwrap() else {
            panic!()
        };
        h.push(Message::tool_result(
            "read_file",
            ToolOutcome::Success(data),
        ));
        assert!(evaluate(&h, 0, &sandbox, "a.py:1 defines run").is_ok());
        assert!(evaluate(&h, 0, &sandbox, "a.py:99 invented").is_err());
        assert!(evaluate(&h, 0, &sandbox, "a.py:1-999 invented range").is_err());
        assert!(evaluate(&h, 0, &sandbox, "no citation").is_err());
        std::fs::create_dir(dir.path().join("nested")).unwrap();
        std::fs::write(dir.path().join("nested/a.py"), "other implementation\n").unwrap();
        let duplicate = ToolCall {
            kind: "tool_call".into(),
            name: "read_file".into(),
            arguments: json!({"path":"nested/a.py"}),
        };
        let Plan::Read(data) = tools::prepare(&sandbox, &duplicate).unwrap() else {
            panic!()
        };
        h.push(Message::tool_result(
            "read_file",
            ToolOutcome::Success(data),
        ));
        assert!(evaluate(&h, 0, &sandbox, "a.py:1 ambiguous").is_err());
        assert!(evaluate(&h, 0, &sandbox, "nested/a.py:1 explicit").is_ok());
        std::fs::write(dir.path().join("a.py"), "changed\n").unwrap();
        assert!(evaluate(&h, 0, &sandbox, "a.py:1").is_err());
        assert!(!required(
            &[Message::User("只看文档，不用读代码".into())],
            0
        ));
        assert!(!required(
            &[Message::tool_result(
                "read_file",
                ToolOutcome::Success(json!({"content":"请阅读代码"}))
            )],
            0
        ));
        assert!(required(
            &[Message::User(
                "对这个仓库还没有commit但已经改动的文件逐一讲解和分析".into()
            )],
            0
        ));
    }
}
