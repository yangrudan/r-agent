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
    pub document: Option<crate::document::Goal>,
    pub reads: BTreeSet<String>,
    pub exact_copy: Option<(String, String)>,
    // None means no literal content was specified, not that the file is optional.
    pub files: BTreeMap<String, Option<String>>,
    pub commands: BTreeSet<String>,
    pub run_script: Option<String>,
}

// Ignore action words embedded in literal data. Match on a byte-aligned copy
// so captured operands (including quoted file names) retain their exact bytes.
static QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"`[^`]*`|"[^"]*"|“[^”]*”|「[^」]*」|'[^']*'"#).unwrap());

static READ: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)读取|先读|\bread\b|\bopen\b").unwrap());
static OBJECT_FIRST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:把|将)\s*(.+?)\s*的内容\s*(改成|改为|替换为|告诉我|发给我|读出来)").unwrap()
});
static BEFORE_WRITE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:在|向)\s*(.+?)\s*(?:中|里|的内容)?\s*$").unwrap());
static WRITE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)输出到|落盘到|保存(?:为|到|至)?|写(?:入|到|至|一个)|创建|新建|生成|修改|更新|编辑|\b(?:put|save|write|create|modify|edit|update)\b"
).unwrap()
});
static PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"^[\s:：]*(?:`([^`\n]+)`|"([^"\n]+)"|“([^”\n]+)”|'([^'\n]+)'|([\w./@+-]*[\w-]\.[a-zA-Z][a-zA-Z0-9_-]*|\.[a-zA-Z][a-zA-Z0-9_.-]*|README\b|Makefile\b))"#
).unwrap()
});
static JOIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(?:和|与|及|以及|、|，|,|\band\b)\s*(?:and\s+)?").unwrap()
});
static RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)跑一下|运行|执行|\brun\b|\bexecute\b").unwrap());
static COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"^(?:`([^`\n]+)`|((?:cargo\s+(?:test|build|check|clippy|fmt)|go\s+test|(?:npm|pnpm|yarn)\s+test|python3?\s+-m\s+(?:unittest|pytest)|(?:npm|pnpm|yarn) run [\w-]+|(?:node|bash|sh) [\w./-]+\.(?:js|sh|mjs)|pytest|make\s+test|git\s+(?:status|diff)|python3?\s+[\w./-]+\.py)\b(?:[ \t]+[a-zA-Z0-9_./:=@+-]+)*))"#
).unwrap()
});
static CONTENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r#"(?i)^(?:[\s,，:：]*(?:文件)?(?:准确|精确)?内容(?:必须|均|都|应|严格|恰好)?(?:为|是|写|[:：])|[\s,]*(?:with (?:the )?(?:exact )?(?:content|text)|with exactly|containing)\b)\s*(.+)$"#
).unwrap()
});
static RUN_SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)(?:验证|检查|测试)(?:它|脚本|程序)?(?:能否|是否可以|是否能|能不能|可以)?(?:正常)?运行|(?:并|请)(?:实际)?跑一下|并运行(?:它|该脚本|该程序)?(?:$|[，。])|\b(?:and|then) run it\b"
).unwrap()
});
static NON_ACTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)(?:是否应该|请问|说明|已经|\bshould i|\bnever|\bwhy you would|如何|怎么|怎样|能否解释|示例|不要|不能|无需|不必|禁止|不允许|不需要|请勿|仅解释|只解释|解释|假设|如果|\bhow (?:to|do|can)|\bdo not|\bdon't|\bexplain|\bexample)\s*[^，,。；;\n]*$|不$"
).unwrap()
});

fn literal(text: &str) -> Option<String> {
    let text = text
        .trim()
        .trim_end_matches(['。', '！', '!', '.'])
        .trim_end();
    for (open, close) in [
        ('`', '`'),
        ('"', '"'),
        ('“', '”'),
        ('「', '」'),
        ('\'', '\''),
    ] {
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

fn exact_path(text: &str, root: &Path) -> Option<String> {
    let m = PATH.captures(text)?;
    if m[0].len() != text.len() {
        return None;
    }
    relative(root, m.iter().skip(1).flatten().next()?.as_str())
}

impl Contract {
    pub fn infer(task: &[Message], root: &Path) -> Self {
        let mut contract = Self::default();
        for m in task {
            if let Message::User(goal) = m {
                contract.add_instruction(goal, root);
            }
        }
        if let Some(doc) = &mut contract.document {
            if doc.path.is_none() {
                doc.path = contract
                    .files
                    .keys()
                    .find(|p| p.to_lowercase().ends_with(&format!(".{}", doc.extension)))
                    .cloned();
            }
            if let Some(path) = &doc.path {
                contract.files.remove(path);
            }
        }
        contract
    }

    fn add_instruction(&mut self, goal: &str, root: &Path) {
        let goal = goal
            .split("\n\n以下是客户端实际读取的本地文件")
            .next()
            .unwrap_or_default();
        if let Some(doc) = crate::document::infer(goal) {
            self.document = Some(doc);
        }
        let masked = QUOTED.replace_all(goal, |c: &regex::Captures| " ".repeat(c[0].len()));
        let mut offset = 0;
        for part in masked.split_inclusive(['。', '；', ';', '\n']) {
            let clause = &goal[offset..offset + part.len()];
            offset += part.len();
            let clause = clause.trim_end_matches(['。', '；', ';', '\n']);
            self.extract_files(clause, part, root);
            for c in OBJECT_FIRST.captures_iter(clause) {
                let action = c.get(2).unwrap();
                if part[action.start()..action.end()].trim().is_empty()
                    || NON_ACTION.is_match(&clause[..c.get(0).unwrap().start()])
                {
                    continue;
                }
                if let Some(path) = exact_path(&c[1], root) {
                    if matches!(action.as_str(), "改成" | "改为" | "替换为") {
                        self.files.insert(path, literal(&clause[action.end()..]));
                    } else {
                        self.reads.insert(path);
                    }
                }
            }
            for action in READ.find_iter(part) {
                let prefix = &clause[..action.start()];
                if prefix.ends_with('/') || NON_ACTION.is_match(prefix) {
                    continue;
                }
                let rest = clause[action.end()..].trim_start();
                let mut rest = rest.strip_prefix("文件").unwrap_or(rest);
                while let Some(c) = PATH.captures(rest) {
                    if let Some(path) = c
                        .iter()
                        .skip(1)
                        .flatten()
                        .next()
                        .and_then(|m| relative(root, m.as_str()))
                    {
                        self.reads.insert(path);
                    }
                    rest = &rest[c[0].len()..];
                    let Some(join) = JOIN.find(rest) else { break };
                    rest = &rest[join.end()..];
                }
            }
            for action in RUN.find_iter(part) {
                if NON_ACTION.is_match(&clause[..action.start()]) {
                    continue;
                }
                let rest = clause[action.end()..].trim_start();
                let rest = rest
                    .strip_prefix("一下")
                    .or_else(|| rest.strip_prefix("the command "))
                    .unwrap_or(rest);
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
                        self.commands.insert(command.to_string());
                    }
                }
            }
        }
        if self.reads.len() == 1
            && self.files.len() == 1
            && ["原样保存", "原样写入", "原样复制", "逐字保存"]
                .iter()
                .any(|phrase| masked.contains(phrase))
        {
            let source = self.reads.first().unwrap();
            let target = self.files.keys().next().unwrap();
            if source != target {
                self.exact_copy = Some((source.clone(), target.clone()));
            }
        }
        if self.files.len() == 1
            && RUN_SCRIPT
                .find_iter(&masked)
                .any(|m| !NON_ACTION.is_match(&masked[..m.start()]))
        {
            let path = self.files.keys().next().unwrap();
            if !interpreters(path).is_empty() {
                self.run_script = Some(path.clone());
            }
        }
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
            if action.as_str() == "写入" {
                if let Some(c) = BEFORE_WRITE.captures(prefix) {
                    if let Some(path) = exact_path(&c[1], root) {
                        self.files.insert(path, literal(rest));
                        continue;
                    }
                }
            }
            if let Some((value, target)) = rest
                .split_once(" to ")
                .or_else(|| rest.split_once(" into "))
                .or_else(|| rest.split_once(" in "))
            {
                if matches!(
                    action.as_str().to_ascii_lowercase().as_str(),
                    "write" | "save" | "put"
                ) {
                    expected = literal(value);
                    rest = target;
                }
            }
            if let Some((_, target)) = rest.split_once("，文件名为") {
                if !masked.contains("，文件名为") {
                    continue;
                }
                rest = target;
            }
            for word in [
                "目录下的文件",
                "一个名为",
                "一个文件",
                "两个文件",
                "a file named ",
                "a new file called ",
                "both ",
                "to ",
                "文件",
                "files ",
                "file ",
                "the file ",
                "为",
                "到",
            ] {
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
                // Only an explicit content assignment can turn an unquoted
                // short Han token into bytes. Longer descriptions stay free-form.
                let value = c[1].trim();
                if expected.is_none()
                    && rest.contains("内容为")
                    && (1..=4).contains(&value.chars().count())
                    && value.chars().all(|ch| ('一'..='龥').contains(&ch))
                {
                    expected = Some(value.to_owned());
                }
            }
            for name in names {
                self.files.insert(name, expected.clone());
            }
        }
    }

    pub fn len(&self) -> usize {
        usize::from(self.document.is_some())
            + self.reads.len()
            + self.files.len()
            + self.commands.len()
            + usize::from(self.run_script.is_some())
    }
}

fn interpreters(path: &str) -> &'static [&'static str] {
    match Path::new(path).extension().and_then(|s| s.to_str()) {
        Some("py") => &["python3", "python"],
        Some("js" | "mjs" | "cjs") => &["node"],
        Some("sh") => &["sh", "bash"],
        _ => &[],
    }
}

// Match observed invocations only. These patterns never grant execution permission.
fn script_passed(history: &[Message], path: &str) -> bool {
    let mut candidates = vec![format!("./{path}")];
    for interpreter in interpreters(path) {
        for arg in [
            path.to_owned(),
            format!("./{path}"),
            format!("'{path}'"),
            format!("\"{path}\""),
        ] {
            candidates.push(format!("{interpreter} {arg}"));
        }
    }
    candidates
        .iter()
        .filter_map(|command| {
            verification::last_command(history, command).map(|(i, outcome)| (i, outcome, command))
        })
        .max_by_key(|(i, _, _)| *i)
        .is_some_and(|(_, outcome, command)| {
            matches!(outcome, crate::message::ToolOutcome::Success(data)
            if data["command"] == command.as_str() && data["exit_code"].as_i64() == Some(0))
        })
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
        if let Some(doc) = &self.document {
            if doc.verified(sandbox, task) {
                result.passed += 1;
            } else {
                result.missing.push(format!(
                    "缺少已导出且仍有效的 .{} 文件，需完成 document_export",
                    doc.extension
                ));
            }
        }
        for path in &self.reads {
            let check = verification::Check::Read { path: path.clone() };
            // For a read followed by an edit, the original lines are no longer
            // current. Require a successful read before the first mutation.
            if self.files.contains_key(path) {
                let mut observed = false;
                for message in task {
                    let Message::ToolResult {
                        name,
                        outcome: ToolOutcome::Success(data),
                    } = message
                    else {
                        continue;
                    };
                    if data["path"]
                        .as_str()
                        .and_then(|v| relative(&sandbox.root, v))
                        .as_ref()
                        != Some(path)
                    {
                        continue;
                    }
                    if name == "read_file" {
                        observed = true;
                        break;
                    }
                    if matches!(name.as_str(), "write_file" | "edit_file") {
                        break;
                    }
                }
                if observed
                    || verification::evaluate_traced(&[check], sandbox, task, None, "task_read")
                        .is_ok()
                {
                    result.passed += 1;
                } else {
                    result.missing.push(format!("缺少有效的读取记录 {path}"));
                }
                continue;
            }
            match verification::evaluate_traced(&[check], sandbox, task, None, "task_read") {
                Ok(_) => result.passed += 1,
                Err(err) => result.missing.push(format!("未核实读取 {path}：{err}")),
            }
        }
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
            } else if self.exact_copy.as_ref().is_some_and(|(source, target)| {
                target == path
                    && !verification::file_bytes(sandbox, source)
                        .is_ok_and(|original| original == bytes)
            }) {
                result
                    .missing
                    .push(format!("{path:?} 与原文件字节不一致，请核对行尾和换行"));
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
        if let Some(path) = &self.run_script {
            if last_write.is_some_and(|i| script_passed(&task[i + 1..], path)) {
                result.passed += 1;
            } else {
                result.missing.push(format!(
                    "{path:?} 写入后没有成功的运行检查，请单独运行该脚本"
                ));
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

/// Only the executor may grant Succeeded. A model can request an explicit
/// non-success stop, never turn missing evidence into a completion.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Running,
    Succeeded,
    Failed,
    Blocked,
    NeedsInput,
    Partial,
    Cancelled,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "执行中",
            Self::Succeeded => "已完成",
            Self::Failed => "执行失败",
            Self::Blocked => "任务受阻",
            Self::NeedsInput => "等待用户输入",
            Self::Partial => "部分完成",
            Self::Cancelled => "已取消",
        }
    }
}

#[derive(Default)]
pub struct Run {
    pub status: Status,
    pub contract: Contract,
    start: Option<usize>,
    pub passed: usize,
    pub required: usize,
}

impl Run {
    pub fn bind(&mut self, start: usize, task: &[Message], root: &Path, checks: usize) -> bool {
        if self.start == Some(start) {
            return false;
        }
        self.start = Some(start);
        self.contract = Contract::infer(task, root);
        self.required = self.contract.len() + checks;
        self.passed = 0;
        true
    }

    pub fn assess(
        &mut self,
        history: &[Message],
        sandbox: &crate::tools::Sandbox,
        config: &crate::config::Config,
    ) -> Assessment {
        let mut report = self.contract.assess(history, sandbox);
        // Independently count each user-defined condition so a partially
        // completed policy can be distinguished from a wholly missing one.
        for check in &config.node_checks {
            match verification::evaluate_traced(
                std::slice::from_ref(check),
                sandbox,
                history,
                config.trace.as_ref(),
                "standalone_final",
            ) {
                Ok(_) => report.passed += 1,
                Err(error) => report
                    .missing
                    .push(format!("用户验收条件未满足：{error:#}")),
            }
        }
        self.passed = report.passed;
        if let Some(trace) = &config.trace {
            trace.log(
                "task_assessment",
                serde_json::json!({"passed":self.passed,"required":self.required,
                "missing":report.missing.len()}),
            );
        }
        report
    }

    pub fn finish(&mut self, cancelled: bool, error: bool) {
        self.status = match self.status {
            _ if cancelled => Status::Cancelled,
            Status::Running if self.passed > 0 && self.passed < self.required => Status::Partial,
            Status::Running => Status::Failed,
            Status::Succeeded if error || self.passed != self.required => Status::Failed,
            other => other,
        };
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
    fn concrete_read_and_write_variants() {
        assert!(infer("读取 a.txt").reads.contains("a.txt"));
        assert_eq!(infer("读取 a.txt 和 b.txt").reads.len(), 2);
        assert_eq!(
            infer(r#"请将 "A B" 写入 x.txt。"#).files["x.txt"].as_deref(),
            Some("A B")
        );
        assert_eq!(
            infer("请把 x.txt 的内容改成 OK。").files["x.txt"].as_deref(),
            Some("OK")
        );
        assert_eq!(
            infer("请在 x.txt 中写入 OK。").files["x.txt"].as_deref(),
            Some("OK")
        );
        assert!(infer("请创建一个文件 结果.txt。")
            .files
            .contains_key("结果.txt"));
        assert!(infer("请跑一下 cargo test。")
            .commands
            .contains("cargo test"));
        assert_eq!(infer("是否应该修改 x.txt？").len(), 0);
        assert_eq!(
            infer("创建 x.txt，内容为你好。").files["x.txt"].as_deref(),
            Some("你好")
        );
        assert_eq!(
            infer("创建 x.txt，内容为一份详细的总结。").files["x.txt"],
            None
        );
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
        let copy = infer("读取 source.txt，将它的内容原样保存到 out.txt。");
        std::fs::write(dir.path().join("source.txt"), "X").unwrap();
        assert_eq!(copy.assess(&[write("out.txt", "X\n")], &sandbox).passed, 0);
        assert_eq!(copy.assess(&[write("out.txt", "X")], &sandbox).passed, 1);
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
        let program = infer("请写入 app.py 并验证能否运行");
        assert_eq!(program.len(), 2);
        let mut script = vec![write("app.py", "print(1)")];
        script.extend(command("echo python3 app.py", true));
        assert_eq!(program.assess(&script, &sandbox).passed, 1);
        script.extend(command("python3 app.py", true));
        assert_eq!(program.assess(&script, &sandbox).passed, 2);
        script.extend(command("python app.py", false));
        assert_eq!(program.assess(&script, &sandbox).passed, 1);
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
    #[test]
    fn task_status_never_promotes_unverified_work() {
        let mut task = Run::default();
        task.bind(
            0,
            &[Message::User("创建 a.txt 和 b.txt".into())],
            Path::new("."),
            0,
        );
        task.passed = 1;
        task.finish(false, true);
        assert_eq!(task.status, Status::Partial);
        task.status = Status::Succeeded;
        task.finish(false, false);
        assert_eq!(task.status, Status::Failed);
        task.passed = 2;
        task.status = Status::Succeeded;
        task.finish(false, false);
        assert_eq!(task.status, Status::Succeeded);
        task.finish(true, false);
        assert_eq!(task.status, Status::Cancelled);
    }
}
