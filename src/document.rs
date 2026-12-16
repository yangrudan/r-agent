//! Structured drafts are task-local tool observations. Only export touches disk.
use crate::{
    message::{Message, ToolOutcome},
    parser::ToolCall,
    tools::{self, Plan, Sandbox},
    verification,
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Goal {
    pub extension: &'static str,
    pub path: Option<String>,
    pub count: Option<usize>,
}

pub fn infer(text: &str) -> Option<Goal> {
    use regex::Regex;
    use std::sync::LazyLock;
    static ACTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)制作|做一|做个|帮我做|生成|创建|导出|输出|新建|保存为|设计|\b(create|make|generate|export|build)\b").unwrap()
    });
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)(?:^|[\s：:、，,/"“`])([\w./+-]+\.(?:pptx|docx|xlsx|pdf))\b"#).unwrap()
    });
    static COUNT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)([0-9]+)\s*(?:页|张幻灯片|slides?\b)").unwrap());
    let lower = text.to_lowercase();
    // Avoid treating a quoted operation in documentation as an instruction.
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"`[^`]*`|"[^"]*"|“[^”]*”|「[^」]*」"#).unwrap());
    let plain = QUOTED.replace_all(&lower, |c: &regex::Captures| " ".repeat(c[0].len()));
    let action = ACTION.find(&plain)?;
    if lower[..action.start()].contains("不要") || lower[..action.start()].contains("无需") {
        return None;
    }
    if [
        "如何",
        "怎么",
        "不要制作",
        "示例",
        "解释",
        "请勿",
        "how to",
        "do not",
        "don't",
        "只要大纲",
        "只写大纲",
        "仅大纲",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return None;
    }
    let tail = &lower[action.end()..];
    if [
        "ppt大纲",
        "ppt 大纲",
        "ppt脚本",
        "ppt 脚本",
        "ppt提纲",
        "pdf解析器",
        "pptx generator",
        "pptx 文件的脚本",
        "ppt的代码",
        "ppt 的代码",
        "ppt outline",
    ]
    .iter()
    .any(|v| tail.contains(v))
    {
        return None;
    }
    let ext = if ["ppt", "powerpoint", "幻灯片", "演示文稿", "slide deck"]
        .iter()
        .any(|s| tail.contains(s))
    {
        "pptx"
    } else if tail.contains("docx")
        || tail.contains("word文档")
        || tail.contains("word 文档")
        || tail.contains("word document")
    {
        "docx"
    } else if tail.contains("xlsx")
        || tail.contains("excel")
        || tail.contains("电子表格")
        || tail.contains("spreadsheet")
    {
        "xlsx"
    } else if tail.contains("pdf") {
        "pdf"
    } else {
        return None;
    };
    let quoted = QUOTED
        .find_iter(text)
        .filter_map(|m| {
            let mut chars = m.as_str().chars();
            chars.next()?;
            chars.next_back()?;
            let path = chars.as_str();
            path.to_lowercase()
                .ends_with(&format!(".{ext}"))
                .then(|| path.to_owned())
        })
        .next();
    let path = quoted.or_else(|| {
        NAME.captures_iter(text)
            .filter_map(|m| m.get(1))
            .map(|m| m.as_str())
            .find(|p| p.to_lowercase().ends_with(ext))
            .map(str::to_owned)
    });
    let count = if ext == "pptx" {
        COUNT.captures(text).and_then(|c| c[1].parse().ok())
    } else {
        None
    };
    Some(Goal {
        extension: ext,
        path,
        count,
    })
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Outline {
    path: String,
    title: String,
    sections: Vec<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    start: usize,
    pages: Vec<Vec<String>>,
}
#[derive(Default, Serialize)]
pub struct Draft {
    outline: Option<Outline>,
    pages: Vec<Vec<String>>,
}

fn text_ok(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control)
}
pub fn validate(call: &ToolCall) -> Result<()> {
    match call.name.as_str() {
        "document_outline" => {
            let o: Outline = serde_json::from_value(call.arguments.clone())?;
            verification::relative_path(&o.path)?;
            ensure!(
                text_ok(&o.path, 220)
                    && text_ok(&o.title, 90)
                    && (1..=48).contains(&o.sections.len())
                    && o.sections.iter().all(|s| text_ok(s, 70)),
                "大纲要求文件名、标题和 1–48 个简短章节名"
            );
        }
        "document_section" => {
            let b: Batch = serde_json::from_value(call.arguments.clone())?;
            ensure!(
                b.start > 0
                    && (1..=3).contains(&b.pages.len())
                    && b.pages.iter().all(|lines| (1..=8).contains(&lines.len())
                        && lines.iter().all(|s| text_ok(s, 320))),
                "start 从 1 开始，每批 1–3 页，每页 1–8 条，每条最多 320 字"
            );
        }
        "document_export" => ensure!(call.arguments == json!({}), "导出参数应为空对象"),
        _ => bail!("未知文档操作"),
    }
    Ok(())
}

impl Draft {
    pub fn restore(history: &[Message]) -> Self {
        let mut draft = Self::default();
        for m in history {
            let Message::ToolResult {
                name,
                outcome: ToolOutcome::Success(data),
            } = m
            else {
                continue;
            };
            match name.as_str() {
                "document_outline" => {
                    draft.outline = serde_json::from_value(data.clone()).ok();
                    draft.pages.clear();
                }
                "document_section" => {
                    if let Ok(batch) = serde_json::from_value::<Batch>(data.clone()) {
                        if batch.start == draft.pages.len() + 1 {
                            draft.pages.extend(batch.pages);
                        }
                    }
                }
                _ => {}
            }
        }
        draft
    }
    pub fn progress(&self, g: &Goal) -> String {
        format!(
            "文档 .{} · 已保存 {}/{} 节",
            g.extension,
            self.pages.len(),
            self.outline.as_ref().map_or(0, |o| o.sections.len())
        )
    }
    // Only advance immediately after a confirmed batch, or a fresh explicit
    // continuation. A refusal never schedules another approval on its own.
    pub fn ready_to_export(history: &[Message]) -> bool {
        let advance = match history.last() {
            Some(Message::ToolResult {
                name,
                outcome: ToolOutcome::Success(_),
            }) => name == "document_section",
            Some(Message::User(text)) => matches!(
                text.trim(),
                "继续" | "请继续" | "继续做" | "接着做" | "continue"
            ),
            _ => false,
        };
        advance && !history.iter().any(|m|matches!(m,Message::ToolResult{name,outcome:ToolOutcome::Success(_)} if name=="document_export")) && Self::restore(history).complete()
    }
    pub fn complete(&self) -> bool {
        self.outline
            .as_ref()
            .is_some_and(|o| !o.sections.is_empty() && self.pages.len() == o.sections.len())
    }
    pub fn prompt(&self, g: &Goal) -> String {
        let mut hint=format!("\n此任务要交付真实 .{} 文件。使用内置文档工具，不要探测环境、写脚本或运行 Shell。先做大纲，再分批填充正文，最后导出。每次只返回一个 JSON tool_call，示例 {{\"type\":\"tool_call\",\"name\":\"document_outline\",\"arguments\":{{\"path\":\"report.{}\",\"title\":\"标题\",\"sections\":[\"第一节\",\"第二节\"]}}}}。大纲首项也是正文页，不另加封面。",g.extension,g.extension);
        if let Some(p) = &g.path {
            hint.push_str(&format!("目标路径必须为 {p:?}。"));
        }
        if let Some(n) = g.count {
            hint.push_str(&format!("大纲必须有 {n} 页。"));
        }
        if let Some(o) = &self.outline {
            hint.push_str(&format!(
                "已保存 {} / {} 节。",
                self.pages.len(),
                o.sections.len()
            ));
            if self.pages.len() >= o.sections.len() {
                hint.push_str(
                    "现在调用 document_export，arguments 为 {}。导出通过后报告真实文件路径。",
                );
            } else {
                hint.push_str(&format!("调用 document_section，arguments 示例 {{\"start\":{},\"pages\":[[\"观点\",\"例子\"],[\"第二节内容\"]]}}。每批 1–3 节，依次填写，不重复。剩余标题：{:?}。",self.pages.len()+1,&o.sections[self.pages.len()..]));
            }
        } else {
            hint.push_str("现在只调用 document_outline。未指定页数时建议 6–10 节。");
        }
        if g.extension == "pptx" {
            hint.push_str("每页建议 2–4 个短句，每句最多 64 字。");
        }
        if g.extension == "xlsx" {
            hint.push_str("每节为一张表，条目为行，首行为列名，列用 | 分隔。");
        }
        hint
    }
    pub fn prepare(&self, g: &Goal, sandbox: &Sandbox, call: &ToolCall) -> Result<Plan> {
        validate(call)?;
        if call.name == "document_outline" {
            let o: Outline = serde_json::from_value(call.arguments.clone())?;
            ensure!(
                o.path
                    .to_lowercase()
                    .ends_with(&format!(".{}", g.extension))
                    && g.path.as_ref().is_none_or(|p| p == &o.path),
                "文件名与任务目标不符"
            );
            ensure!(
                g.count.is_none_or(|n| n == o.sections.len()),
                "大纲页数与用户要求不同"
            );
            ensure!(
                !sandbox.resolve(&o.path, true)?.exists(),
                "目标已存在，请使用新文件名，不能覆盖"
            );
            ensure!(self.pages.is_empty(), "已有正文，不可重置大纲");
            return Ok(Plan::Read(call.arguments.clone()));
        }
        let o = self.outline.as_ref().context("请先调用 document_outline")?;
        if call.name == "document_section" {
            let b: Batch = serde_json::from_value(call.arguments.clone())?;
            ensure!(
                b.start == self.pages.len() + 1
                    && self.pages.len() + b.pages.len() <= o.sections.len(),
                "请从第 {} 节继续，不能越界或重复",
                self.pages.len() + 1
            );
            if g.extension == "pptx" {
                ensure!(
                    b.pages
                        .iter()
                        .all(|p| p.len() <= 4 && p.iter().all(|s| text_ok(s, 64))),
                    "每页最多四条，每条最多64字，请缩短本批"
                );
            }
            return Ok(Plan::Read(call.arguments.clone()));
        }
        ensure!(
            g.path.as_ref().is_none_or(|path| path == &o.path)
                && o.path
                    .to_lowercase()
                    .ends_with(&format!(".{}", g.extension))
                && g.count.is_none_or(|n| n == o.sections.len()),
            "当前目标和已保存草稿不匹配"
        );
        ensure!(
            self.complete(),
            "还缺 {} 节，不能导出",
            o.sections.len().saturating_sub(self.pages.len())
        );
        ensure!(
            !sandbox.resolve(&o.path, true)?.exists(),
            "目标已存在，不覆盖"
        );
        let body = serde_json::to_string(self)?;
        ensure!(body.len() < 90000, "文档超过单次导出上限");
        // A single JSON line in a quoted heredoc cannot terminate it. No
        // model-controlled text is parsed as shell or Python source.
        let code = include_str!("document_export.py");
        let command = format!(
            "python3 -EP -c '{}' <<'R_DOCUMENT_END'\n{body}\nR_DOCUMENT_END",
            code.replace('\'', "'\\''")
        );
        let mut plan = tools::prepare(
            sandbox,
            &ToolCall {
                kind: "tool_call".into(),
                name: "execute_shell".into(),
                arguments: json!({"command":command,"timeout_secs":90}),
            },
        )?;
        if let Plan::Shell { preview, .. } = &mut plan {
            *preview = format!(
                "导出 {} · {} 节 · 不覆盖现有文件\n{}\n\n{preview}",
                o.path,
                self.pages.len(),
                serde_json::to_string_pretty(self)?
            );
        }
        Ok(plan)
    }
    pub fn receipt(&self, sandbox: &Sandbox, value: Value) -> Result<Value> {
        ensure!(value["exit_code"] == 0, "导出失败：{}", value["stderr"]);
        let data: Value =
            serde_json::from_str(value["stdout"].as_str().context("缺少导出凭据")?.trim())?;
        let o = self.outline.as_ref().context("缺少大纲")?;
        ensure!(
            data["path"] == o.path
                && data["sections"] == self.pages.len()
                && Self::matches(sandbox, &data),
            "导出文件与凭据不一致"
        );
        Ok(data)
    }
    fn matches(sandbox: &Sandbox, data: &Value) -> bool {
        let Some(path) = data["path"].as_str() else {
            return false;
        };
        verification::file_bytes(sandbox, path).is_ok_and(|bytes| {
            !bytes.is_empty() && data["sha256"] == format!("{:x}", Sha256::digest(&bytes))
        })
    }
}
impl Goal {
    pub fn verified(&self, sandbox: &Sandbox, history: &[Message]) -> bool {
        history
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::ToolResult {
                    name,
                    outcome: ToolOutcome::Success(data),
                } if name == "document_export" => Some(data),
                _ => None,
            })
            .is_some_and(|data| {
                data["path"].as_str().is_some_and(|s| {
                    Path::new(s)
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case(self.extension))
                        && self.path.as_ref().is_none_or(|p| p == s)
                }) && Draft::matches(sandbox, data)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identifies_deliverables_without_turning_advice_into_exports() {
        for (request, ext) in [
            ("制作一个Transformer的PPT", "pptx"),
            ("帮我做个 Word 文档", "docx"),
            ("生成 Excel 表格", "xlsx"),
            ("Export as PDF", "pdf"),
        ] {
            assert_eq!(infer(request).unwrap().extension, ext);
        }
        for request in [
            "解释怎么制作 PPT",
            "不要生成文件，只讲 PPT",
            "make a PPT outline",
            "如何生成 PDF？",
            "制作一个PPT大纲",
            "生成一个文本文件",
            "“制作 PPT”这句话是什么意思",
        ] {
            assert!(infer(request).is_none(), "{request}");
        }
        let g = infer("请生成 8 页演示文稿，保存为 report.pptx").unwrap();
        assert_eq!(g.path.as_deref(), Some("report.pptx"));
        assert_eq!(g.count, Some(8));
        assert_eq!(
            infer("请生成 `季度 总结.pptx`").unwrap().path.as_deref(),
            Some("季度 总结.pptx")
        );
    }
    #[test]
    fn rejects_invalid_batches_and_protected_destinations() {
        for (name, args) in [
            ("document_section", json!({"start":0,"pages":[["x"]]})),
            ("document_section", json!({"start":1,"pages":[[]]})),
            (
                "document_section",
                json!({"start":1,"pages":[["a"],["b"],["c"],["d"]]}),
            ),
            (
                "document_outline",
                json!({"title":"a","path":"../report.pdf","sections":["a"]}),
            ),
            (
                "document_outline",
                json!({"title":"a","path":".r-agent/report.pdf","sections":["a"]}),
            ),
            ("document_export", json!({"command":"invalid"})),
        ] {
            assert!(validate(&ToolCall {
                kind: "tool_call".into(),
                name: name.into(),
                arguments: args
            })
            .is_err());
        }
    }
}
