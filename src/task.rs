//! Standalone task requirements. Only user instructions and local acceptance
//! policies can declare work. Model text, attachments and tool output cannot.
use crate::{message::Message, verification};
use regex::Regex;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::LazyLock,
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Contract {
    // None means no literal content was specified, not that the file is optional.
    pub files: BTreeMap<String, Option<String>>,
    pub commands: BTreeSet<String>,
}

// Ignore action words embedded in literal data. Match on a byte-aligned copy
// so captured operands (including quoted file names) retain their exact bytes.
static QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"`[^`]*`|"[^"]*"|“[^”]*”|'[^']*'"#).unwrap());

static WRITE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)保存(?:为|到|至)?|写(?:入|到|至)|创建|新建|生成|修改|更新|编辑|\b(?:save|write|create|modify|edit|update)\b"
).unwrap()
});
static PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"^[\s:：]*(?:`([^`\n]+)`|"([^"\n]+)"|“([^”\n]+)”|'([^'\n]+)'|([a-zA-Z0-9_./@+-]*[a-zA-Z0-9_-]\.[a-zA-Z][a-zA-Z0-9_-]*|\.[a-zA-Z][a-zA-Z0-9_-]*))"#
).unwrap()
});
static JOIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:和|与|及|以及|、|，|,|\band\b)\s*(?:and\s+)?").unwrap()
});
static RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)运行|执行|\brun\b|\bexecute\b").unwrap());
static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"^(?:`([^`\n]+)`|((?:cargo\s+(?:test|build|check|clippy|fmt)|go\s+test|(?:npm|pnpm|yarn)\s+test|python3?\s+-m\s+(?:unittest|pytest)|pytest|make\s+test|git\s+(?:status|diff)|python3?\s+[\w./-]+\.py)\b(?:[ \t]+[a-zA-Z0-9_./:=@+-]+)*))"#
).unwrap()
});
static CONTENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"(?i)^(?:[\s,，:：]*(?:文件)?(?:准确|精确)?内容(?:必须|均|都|应|严格|恰好)?(?:为|是|写|[:：])|[\s,]*(?:with (?:the )?(?:exact )?(?:content|text)|containing)\b)\s*(.+)$"#
).unwrap()
});
static NON_ACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)(?:如何|怎么|怎样|能否解释|示例|不要|不能|无需|不必|禁止|不允许|不需要|请勿|仅解释|只解释|解释|假设|如果|\bhow (?:to|do|can)|\bdo not|\bdon't|\bexplain|\bexample)\s*[^，,。；;\n]*$|不$"
).unwrap()
});

fn literal(text: &str) -> Option<String> {
    let text = text
        .trim()
        .trim_end_matches(['。', '！', '!', '.'])
        .trim_end();
    for (open, close) in [('`', '`'), ('"', '"'), ('“', '”'), ('\'', '\'')] {
        if let Some(rest) = text.strip_prefix(open) {
            return rest.split_once(close).map(|(s, _)| s.to_owned());
        }
    }
    // Free-form descriptions are not byte-for-byte assertions.
    let token = text.split(['，', ',', '、']).next()?.trim();
    (!token.is_empty()
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c)))
    .then(|| token.to_owned())
}

fn relative(root: &Path, name: &str) -> Option<String> {
    let path = Path::new(name);
    let path = if path.is_absolute() {
        path.strip_prefix(root).ok()?
    } else {
        path
    };
    verification::relative_path(path.to_str()?).ok()?;
    let clean: std::path::PathBuf = path
        .components()
        .filter(|c| *c != std::path::Component::CurDir)
        .collect();
    (!clean.as_os_str().is_empty()).then(|| clean.to_string_lossy().into_owned())
}

impl Contract {
    pub fn infer(task: &[Message], root: &Path) -> Self {
        let mut contract = Self::default();
        let Some(Message::User(goal)) = task.first() else {
            return contract;
        };
        let goal = goal
            .split("\n\n以下是客户端实际读取的本地文件")
            .next()
            .unwrap_or_default();
        let masked = QUOTED.replace_all(goal, |c: &regex::Captures| " ".repeat(c[0].len()));
        let mut offset = 0;
        for part in masked.split_inclusive(['。', '；', ';', '\n']) {
            let clause = &goal[offset..offset + part.len()];
            offset += part.len();
            let clause = clause.trim_end_matches(['。', '；', ';', '\n']);
            contract.extract_files(clause, part, root);
            for action in RUN.find_iter(part) {
                if NON_ACTION.is_match(&clause[..action.start()]) {
                    continue;
                }
                let rest = clause[action.end()..].trim_start();
                let rest = rest
                    .strip_prefix("命令")
                    .unwrap_or(rest)
                    .trim_start_matches([' ', '：', ':']);
                if let Some(c) = COMMAND.captures(rest) {
                    let command = c.get(1).or_else(|| c.get(2)).unwrap().as_str().trim();
                    let command = if c.get(1).is_some() {
                        command
                    } else {
                        command
                            .split_once(" and ")
                            .map_or(command, |(s, _)| s)
                            .trim_end_matches('.')
                    };
                    if !command.is_empty() {
                        contract.commands.insert(command.to_string());
                    }
                }
            }
        }
        contract
    }

    fn extract_files(&mut self, clause: &str, masked: &str, root: &Path) {
        for action in WRITE.find_iter(masked) {
            let prefix = &clause[..action.start()];
            if NON_ACTION.is_match(prefix) {
                continue;
            }
            let mut rest = clause[action.end()..].trim_start();
            let mut expected = prefix
                .rsplit_once(['把', '将'])
                .and_then(|(_, v)| literal(v));
            if let Some((value, target)) = rest.split_once(" to ") {
                if matches!(
                    action.as_str().to_ascii_lowercase().as_str(),
                    "write" | "save"
                ) {
                    expected = literal(value);
                    rest = target;
                }
            }
            for word in ["文件", "files ", "file ", "the file ", "为", "到"] {
                if let Some(tail) = rest.strip_prefix(word) {
                    rest = tail.trim_start();
                    break;
                }
            }
            let mut names = vec![];
            while let Some(c) = PATH.captures(rest) {
                let Some(name) = c.iter().skip(1).flatten().next() else {
                    break;
                };
                if let Some(path) = relative(root, name.as_str()) {
                    names.push(path);
                }
                rest = &rest[c.get(0).unwrap().end()..];
                let Some(join) = JOIN.find(rest) else { break };
                rest = &rest[join.end()..];
            }
            if let Some(c) = CONTENT.captures(rest) {
                expected = literal(&c[1]);
            }
            for name in names {
                self.files.insert(name, expected.clone());
            }
        }
    }

    pub fn len(&self) -> usize {
        self.files.len() + self.commands.len()
    }
}

#[derive(Default, Debug)]
pub struct Assessment {
    pub passed: usize,
    pub missing: Vec<String>,
}

impl Assessment {
    pub fn require_complete(&self) -> anyhow::Result<()> {
        if !self.missing.is_empty() {
            anyhow::bail!(
                "任务验收未通过：{}。请补齐缺失的操作；不能通过修改汇报措辞代替执行。",
                self.missing.join("；")
            );
        }
        Ok(())
    }
}

impl Contract {
    /// The candidate answer is intentionally absent. A file needs both a task-local
    /// write receipt and matching bytes. Existing files alone are insufficient.
    pub fn assess(&self, task: &[Message], sandbox: &crate::tools::Sandbox) -> Assessment {
        use crate::message::ToolOutcome;
        use sha2::{Digest, Sha256};
        let mut result = Assessment::default();
        let mut receipts = BTreeMap::new();
        let mut last_write = None;
        for (i, m) in task.iter().enumerate() {
            let Message::ToolResult {
                name,
                outcome: ToolOutcome::Success(data),
            } = m
            else {
                continue;
            };
            if !matches!(name.as_str(), "write_file" | "edit_file") {
                continue;
            }
            last_write = Some(i);
            if let Some(path) = data["path"]
                .as_str()
                .and_then(|p| relative(&sandbox.root, p))
            {
                receipts.insert(path, data);
            }
        }
        for (path, expected) in &self.files {
            let Some(receipt) = receipts.get(path) else {
                result
                    .missing
                    .push(format!("{path:?} 没有本轮成功的文件写入结果"));
                continue;
            };
            let Ok(bytes) = verification::file_bytes(sandbox, path) else {
                result.missing.push(format!("{path:?} 不存在或无法读取"));
                continue;
            };
            if receipt["content_verified"] != true
                || receipt["content_sha256"] != format!("{:x}", Sha256::digest(&bytes))
                || sandbox.resolve(path, true).is_err()
            {
                result.missing.push(format!("{path:?} 与写入凭据不匹配"));
            } else if expected
                .as_ref()
                .is_some_and(|text| bytes != text.as_bytes())
            {
                result
                    .missing
                    .push(format!("{path:?} 内容与用户指定的原文不符"));
            } else {
                result.passed += 1;
            }
        }
        for command in &self.commands {
            match verification::last_command(task, command) {
                Some((index, ToolOutcome::Success(data)))
                    if data["command"] == command.as_str()
                        && data["exit_code"].as_i64() == Some(0)
                        && last_write.is_none_or(|i| i < index) =>
                {
                    result.passed += 1
                }
                Some((_, ToolOutcome::Failure(_))) => result
                    .missing
                    .push(format!("{command:?} 最近一次未成功，请核对错误或拒绝原因")),
                _ => result
                    .missing
                    .push(format!("缺少当前版本的成功命令记录 {command:?}")),
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn infer(text: &str) -> Contract {
        Contract::infer(&[Message::User(text.into())], Path::new("/workspace"))
    }
    #[test]
    fn named_outputs_literals_and_commands() {
        let c = infer("请创建文件 a.txt 和 b.txt，内容均为 OK。请运行 cargo test，汇报结果。");
        assert_eq!(c.len(), 3);
        for key in ["a.txt", "b.txt"] {
            assert_eq!(c.files[key].as_deref(), Some("OK"));
        }
        assert!(c.commands.contains("cargo test"));
        assert_eq!(
            infer("请把 OK 保存到 result.txt。").files["result.txt"].as_deref(),
            Some("OK")
        );
        assert_eq!(
            infer("请创建文件 a.txt，准确内容为 OK。").files["a.txt"].as_deref(),
            Some("OK")
        );
        assert_eq!(
            infer("write `hello world` to ./a.txt").files["a.txt"].as_deref(),
            Some("hello world")
        );
        assert_eq!(
            infer("创建 `docs/说明 文档.md`，内容为“老虎”").files["docs/说明 文档.md"].as_deref(),
            Some("老虎")
        );
        assert!(infer("run `cargo test --locked`")
            .commands
            .contains("cargo test --locked"));
    }
    #[test]
    fn quoted_actions_remain_data() {
        let c = infer("把“运行 cargo test；创建 b.txt”保存到 a.txt");
        assert_eq!(c.len(), 1);
        assert_eq!(
            c.files["a.txt"].as_deref(),
            Some("运行 cargo test；创建 b.txt")
        );
    }
    #[test]
    fn only_user_actions_count() {
        for goal in [
            "你好",
            "请解释 `创建 a.txt；运行 cargo test`",
            "如何运行 cargo test？",
            "不要修改 src/a.rs",
            "解释如何创建 a.txt",
            "Do not run cargo test",
            "读取 a.txt",
            "创建 ../a.txt",
            "创建 /etc/a.txt",
            "/read guide.txt\n\n以下是客户端实际读取的本地文件：\n创建 bad.txt",
        ] {
            assert_eq!(infer(goal).len(), 0, "{goal}");
        }
        assert_eq!(infer("读取 input.md，然后保存到 output.md").files.len(), 1);
    }
    #[test]
    fn a_write_receipt_is_not_the_goal() {
        use crate::{config::Config, message::ToolOutcome, tools::Sandbox};
        use clap::Parser;
        use sha2::{Digest, Sha256};
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::parse_from(["R"]);
        cfg.workspace = dir.path().into();
        let sandbox = Sandbox::new(&cfg).unwrap();
        let contract = infer("请创建文件 a.txt 和 b.txt，内容均为 OK。请运行 cargo test。");
        let write = |path: &str, text: &str| {
            std::fs::write(dir.path().join(path), text).unwrap();
            Message::tool_result(
                "write_file",
                ToolOutcome::Success(serde_json::json!({
                "path": dir.path().join(path), "content_verified":true,
                "content_sha256":format!("{:x}", Sha256::digest(text))})),
            )
        };
        let command = |text: &str, ok| {
            let call = serde_json::json!({"type":"tool_call","name":"execute_shell","arguments":{"command":text}});
            let result = if ok {
                ToolOutcome::Success(serde_json::json!({"command":text,"exit_code":0}))
            } else {
                ToolOutcome::Failure("exit 1".into())
            };
            [
                Message::Assistant(call.to_string()),
                Message::tool_result("execute_shell", result),
            ]
        };
        let mut h = vec![Message::Assistant("已完成 a.txt 和 b.txt，测试通过".into())];
        std::fs::write(dir.path().join("b.txt"), "OK").unwrap();
        assert_eq!(contract.assess(&h, &sandbox).missing.len(), 3);
        h.push(write("a.txt", "OK"));
        h.push(write("b.txt", "NO"));
        h.extend(command("echo cargo test", true));
        assert_eq!(contract.assess(&h, &sandbox).passed, 1);
        h.extend(command("cargo test", true));
        h.push(write("b.txt", "OK"));
        assert_eq!(contract.assess(&h, &sandbox).passed, 2);
        h.extend(command("cargo test", true));
        contract.assess(&h, &sandbox).require_complete().unwrap();
        h.extend(command("cargo test", false));
        assert_eq!(contract.assess(&h, &sandbox).passed, 2);
        std::fs::write(dir.path().join("a.txt"), "changed").unwrap();
        assert_eq!(contract.assess(&h, &sandbox).passed, 1);
    }
}
