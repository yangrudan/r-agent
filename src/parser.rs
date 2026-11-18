//! Tolerant framing, strict action validation. Nothing executes during parsing.
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug)]
pub enum Action {
    Tool(ToolCall),
    Final(String),
}

pub fn parse(response: &str) -> Result<Action> {
    let trimmed = response.trim();
    if trimmed.is_empty() {
        bail!("回复为空，请返回最终回答或一个工具调用");
    }
    if let Some(start) = trimmed.find("<｜DSML｜") {
        let prefix = &trimmed[..start];
        if prefix.chars().count() <= 160 && !explanatory(prefix) {
            return parse_dsml(trimmed);
        }
    }
    let framed =
        trimmed.starts_with('{') || trimmed.starts_with('[') || trimmed.starts_with("```json");
    // A field name mentioned in documentation is not an action. For prose-wrapped
    // calls require an actual object opening, not merely the word "tool_call".
    static ENVELOPE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"\{\s*"(?:type|name|arguments)"\s*:"#).unwrap()
    });
    let candidate = ENVELOPE.find(trimmed).map(|m| m.start());
    if !framed {
        let Some(start) = candidate else {
            return Ok(Action::Final(response.to_owned()));
        };
        let prefix = &trimmed[..start];
        if prefix.chars().count() > 160 || explanatory(prefix) {
            return Ok(Action::Final(response.to_owned()));
        }
    }
    // Fence lines may surround JSON, but must never be removed inside string values.
    let source = if let Some(inner) = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
    {
        inner.trim().strip_suffix("```").unwrap_or(inner).trim()
    } else if !framed {
        &trimmed[candidate.unwrap_or(0)..]
    } else {
        trimmed
    };
    let mut depth = 0usize;
    let mut start = 0;
    let mut quoted = false;
    let mut escaped = false;
    let mut objects = Vec::new();
    let mut array_depth = 0usize;
    let mut last_end = 0usize;
    for (index, ch) in source.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
            continue;
        }
        match ch {
            '"' if depth > 0 => quoted = true,
            '[' if depth == 0 => array_depth += 1,
            ']' if depth == 0 => array_depth = array_depth.saturating_sub(1),
            '{' => {
                if depth == 0 {
                    if array_depth > 0 {
                        bail!("禁止调用数组；每次只允许一个顶层工具调用对象");
                    }
                    start = index;
                }
                depth += 1;
            }
            '}' => {
                if depth == 0 {
                    bail!("JSON 存在多余的右括号");
                }
                depth -= 1;
                if depth == 0 {
                    objects.push(&source[start..index + 1]);
                    last_end = index + 1;
                }
            }
            _ => {}
        }
    }
    if depth != 0 || quoted || escaped || array_depth != 0 {
        bail!("JSON 不完整：括号或字符串未闭合");
    }
    if objects.len() != 1 {
        bail!("需要且仅允许 1 个 JSON 对象，实际为 {}", objects.len());
    }
    if !framed {
        let suffix = source[last_end..].trim();
        if suffix.chars().count() > 160 || explanatory(suffix) {
            return Ok(Action::Final(response.to_owned()));
        }
    }
    let value: Value = serde_json::from_str(objects[0]).context("JSON 反序列化失败")?;
    match value.get("type").and_then(Value::as_str) {
        Some("tool_call") => {
            let call: ToolCall = serde_json::from_value(value).context("工具调用字段无效")?;
            if call.kind != "tool_call" || !call.arguments.is_object() {
                bail!("arguments 必须是对象");
            }
            Ok(Action::Tool(call))
        }
        Some("final") => {
            if value.as_object().is_none_or(|o| o.len() != 2) {
                bail!("final 只允许 type、content 字段");
            }
            Ok(Action::Final(
                value
                    .get("content")
                    .and_then(Value::as_str)
                    .context("final.content 必须是字符串")?
                    .to_owned(),
            ))
        }
        _ => bail!("type 必须是 tool_call 或 final；自然语言最终回答不需要 JSON"),
    }
}

/// Normalize one DeepSeek DSML call into the same validated ToolCall used by JSON.
/// No DSML path can bypass tool schemas, serial scheduling, permissions or approval.
fn parse_dsml(response: &str) -> Result<Action> {
    static TAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"<(/?)｜DSML｜\s*(calls|tool_calls|invoke|parameter)([^>]*)>").unwrap()
    });
    let normalized = TAG
        .replace_all(response, "<$1｜DSML｜$2$3>")
        .replace("｜tool_calls>", "｜calls>");
    let start = normalized
        .find("<｜DSML｜calls>")
        .context("DSML 缺少 calls 容器，请改用单个 JSON 工具调用")?;
    let end = normalized
        .find("</｜DSML｜calls>")
        .context("DSML calls 未闭合")?;
    if end < start + "<｜DSML｜calls>".len() {
        bail!("DSML 标签顺序无效");
    }
    let tail = normalized[end + "</｜DSML｜calls>".len()..]
        .trim()
        .trim_matches('`')
        .trim();
    if !tail.is_empty() && (tail.chars().count() > 160 || explanatory(tail)) {
        return Ok(Action::Final(response.to_owned()));
    }
    if normalized.matches("<｜DSML｜calls>").count() != 1
        || normalized.matches("<｜DSML｜invoke ").count() != 1
    {
        bail!("DSML 每次仅允许 1 个 invoke，禁止嵌套或并行调用");
    }
    let body = normalized[start + "<｜DSML｜calls>".len()..end].trim();
    let invoke = body
        .strip_prefix("<｜DSML｜invoke name=\"")
        .context("DSML invoke 格式无效")?;
    let (name, parameters) = invoke
        .split_once("\">")
        .context("DSML invoke 缺少工具名结束标记")?;
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!("DSML 工具名无效");
    }
    let mut rest = parameters
        .trim()
        .strip_suffix("</｜DSML｜invoke>")
        .context("DSML invoke 未闭合")?
        .trim();
    static ATTR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"^name="([A-Za-z_][A-Za-z0-9_]*)"\s+string="(true|false)"$"#).unwrap()
    });
    let mut arguments = serde_json::Map::new();
    while !rest.is_empty() {
        let parameter = rest
            .strip_prefix("<｜DSML｜parameter ")
            .context("DSML parameter 格式无效或包含嵌套调用")?;
        let (attributes, content) = parameter.split_once('>').context("DSML parameter 未闭合")?;
        let attrs = ATTR
            .captures(attributes)
            .context("DSML parameter 属性无效")?;
        let (value, remaining) = content
            .split_once("</｜DSML｜parameter>")
            .context("DSML parameter 缺少结束标签")?;
        let key = attrs[1].to_owned();
        let value = if &attrs[2] == "true" {
            Value::String(value.to_owned())
        } else {
            serde_json::from_str(value).context("DSML 非字符串参数不是合法 JSON")?
        };
        if arguments.insert(key, value).is_some() {
            bail!("DSML 参数重复，拒绝执行");
        }
        rest = remaining.trim();
    }
    // Some gateways wrap all parameters in one `arguments` object (the reported case).
    let arguments = if arguments.contains_key("arguments") {
        if arguments.len() != 1 {
            bail!("DSML arguments 包裹不能与其他参数混用");
        }
        let value = arguments.remove("arguments").unwrap();
        if !value.is_object() {
            bail!("DSML arguments 必须是 JSON 对象");
        }
        value
    } else {
        Value::Object(arguments)
    };
    Ok(Action::Tool(ToolCall {
        kind: "tool_call".into(),
        name: name.to_owned(),
        arguments,
    }))
}

fn explanatory(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["示例：", "示例:", "举例：", "举例:", "例如："]
        .iter()
        .any(|marker| text.contains(marker))
        || lower.contains("example:")
        || text.lines().any(|line| line.trim_start().starts_with('#'))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fences_prose_and_escaped_braces() {
        for input in [
            "```json\n{\"type\":\"tool_call\",\"name\":\"read_file\",\"arguments\":{\"path\":\"a}\\\"{.rs\"}}\n```",
            "我先读文件。{\"type\":\"tool_call\",\"name\":\"list_dir\",\"arguments\":{}}然后继续。",
        ] { assert!(matches!(parse(input).unwrap(), Action::Tool(_))); }
        assert!(matches!(parse("你好").unwrap(), Action::Final(_)));
        assert!(matches!(
            parse("```rust\nfn main() {}\n```").unwrap(),
            Action::Final(_)
        ));
    }
    #[test]
    fn explaining_tool_fields_or_examples_is_not_a_call() {
        for text in [
            "parser.rs 的职责是识别 \"tool_call\" 和 \"type\":\"final\" 字段；`{`、`[` 开头有特殊处理。",
            "这是协议示例：\n```json\n{\"type\":\"tool_call\",\"name\":\"write_file\",\"arguments\":{\"path\":\"a\",\"content\":\"x\"}}\n```\n这里只是说明，不要执行。",
        ] { assert!(matches!(parse(text).unwrap(), Action::Final(_))); }
        let description = format!("## src 文件说明\n{}\n{{\"type\":\"tool_call\",\"name\":\"read_file\",\"arguments\":{{\"path\":\"a\"}}}}", "逐一介绍代码模块。".repeat(30));
        assert!(matches!(parse(&description).unwrap(), Action::Final(_)));
    }

    #[test]
    fn dsml_single_call_supports_wrapped_and_direct_parameters() {
        for source in [
            r#"<｜DSML｜ calls><｜DSML｜ invoke name="execute_shell"><｜DSML｜ parameter name="arguments" string="false">{"command":"curl http://127.0.0.1:4188/"}</｜DSML｜ parameter></｜DSML｜ invoke></｜DSML｜ calls>"#,
            r#"<｜DSML｜tool_calls><｜DSML｜invoke name="read_file"><｜DSML｜parameter name="path" string="true">src/main.rs</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜tool_calls>"#,
        ] {
            let Action::Tool(call) = parse(source).unwrap() else {
                panic!()
            };
            crate::tools::validate(&call).unwrap();
        }
        let one = r#"<｜DSML｜ invoke name="read_file"><｜DSML｜ parameter name="path" string="true">a</｜DSML｜ parameter></｜DSML｜ invoke>"#;
        assert!(parse(&format!("<｜DSML｜ calls>{one}{one}</｜DSML｜ calls>")).is_err());
        assert!(parse("<｜DSML｜ calls>").is_err());
        assert!(matches!(
            parse(&format!(
                "这是调用示例：<｜DSML｜ calls>{one}</｜DSML｜ calls>"
            ))
            .unwrap(),
            Action::Final(_)
        ));
    }

    #[test]
    fn rejects_batches_truncation_and_extra_fields() {
        for input in [
            "[{\"type\":\"tool_call\",\"name\":\"a\",\"arguments\":{}}]",
            "{\"type\":\"tool_call\"}{\"type\":\"tool_call\"}",
            "{\"type\":\"tool_call\",",
            "{\"type\":\"tool_call\",\"name\":\"a\",\"arguments\":{},\"next\":{}}",
        ] {
            assert!(parse(input).is_err(), "{input}");
        }
    }
}
