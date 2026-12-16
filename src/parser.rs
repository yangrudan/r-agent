//! Tolerant framing, strict action validation. Nothing executes during parsing.
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Deserialize, Serialize)]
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
    Stop(crate::task::Status, String),
}

#[derive(Debug)]
pub struct PendingToolRepair;
impl std::fmt::Display for PendingToolRepair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("待执行工具尚未得到真实结果。请仅重发一个工具调用；不要把调用与最终答案混在一起，也不要跳过读取直接给结论")
    }
}
impl std::error::Error for PendingToolRepair {}

// An orphan closing tag can arrive after the streaming decoder has already
// emitted prose. Resolve it once the full candidate is available, before the
// prose-length shortcut. Never split a framed payload or a quoted example.
fn visible_candidate(response: &str) -> Result<&str> {
    let Some((prefix, tail)) = response.split_once("</think>") else { return Ok(response) };
    if response.trim_start().starts_with(['{', '[', '`', '"'])
        || prefix.contains("<think>") || prefix.matches('`').count() % 2 != 0
        || prefix.ends_with(['"', '\'', '“']) || explanatory(prefix)
        || prefix.contains("标签") || prefix.contains("标记") {
        return Ok(response);
    }
    if tail.contains("</think>") || prefix.contains("\"tool_call\"") || prefix.contains("<tool_call>") || prefix.contains("<｜DSML｜") {
        bail!("思考通道与工具协议混杂，请重新生成单一答案或调用");
    }
    Ok(tail.trim_start())
}

pub fn parse(response: &str) -> Result<Action> {
    let response = visible_candidate(response)?;
    let trimmed = response.trim();
    if trimmed.starts_with('{') && trimmed.lines().next().is_some_and(|line|
        line.contains("\"raw_block\"") && serde_json::from_str::<Value>(line)
            .is_ok_and(|v| v.get("raw_block").is_some())) {
        return file_block(trimmed);
    }
    if trimmed.is_empty() {
        bail!("回复为空，请返回最终回答或一个工具调用");
    }
    let framed =
        trimmed.starts_with('{') || trimmed.starts_with('[') || trimmed.starts_with("```json");
    if !framed {
        if let Some(start) = trimmed.find("<｜DSML｜") {
            let prefix = &trimmed[..start];
            if prefix.chars().count() <= 160 && !explanatory(prefix) {
                return parse_dsml(trimmed);
            }
        }
        if let Some(start) = trimmed.find("<tool_call>") {
            let prefix = &trimmed[..start];
            if !explanatory(prefix) {
                return parse_legacy_call(&trimmed[start..]);
            }
        }
    }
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
        if objects.iter().any(|object| {
            serde_json::from_str::<Value>(object).is_ok_and(|v| v["type"] == "tool_call")
        }) {
            bail!(PendingToolRepair);
        }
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
            let content = value.get("content").and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty()).context("final.content 必须是非空字符串")?;
            let fields = value.as_object().unwrap().len();
            if fields == 2 { return Ok(Action::Final(content.into())); }
            if fields != 3 { bail!("final 只允许 type、content 和非成功状态 status"); }
            use crate::task::Status;
            let stop = match value["status"].as_str() {
                Some("blocked") => Status::Blocked,
                Some("needs_input") => Status::NeedsInput,
                Some("partial") => Status::Partial,
                _ => bail!("final.status 只允许 blocked、needs_input、partial，成功交付时省略"),
            };
            Ok(Action::Stop(stop, content.into()))
        }
        _ => normalize_legacy_object(value).map(Action::Tool),
    }
}

/// Observed 021 template: `<tool_call>read_file: { ... }` (closing tag may
/// be consumed by the serving stop sequence). Full SSE completion is still required.
fn parse_legacy_call(source: &str) -> Result<Action> {
    if source.matches("<tool_call>").count() != 1 {
        bail!("每次仅允许一个 tool_call，禁止批量或嵌套");
    }
    let body = source.strip_prefix("<tool_call>").unwrap().trim();
    let body = if let Some((body, tail)) = body.split_once("</tool_call>") {
        if !tail.trim().is_empty() {
            bail!("tool_call 后存在额外输出");
        }
        body.trim()
    } else {
        body
    };
    if body.starts_with('{') {
        let value: Value =
            serde_json::from_str(body).context("tool_call JSON 无效或包含多个调用")?;
        if value["type"] == "tool_call" {
            return Ok(Action::Tool(serde_json::from_value(value)?));
        }
        return normalize_legacy_object(value).map(Action::Tool);
    }
    let json_start = body.find('{').context("tool_call 缺少 JSON 参数对象")?;
    let name = body[..json_start].trim().trim_end_matches([':', '>']).trim();
    let arguments = &body[json_start..];
    if name.is_empty()
        || name.len() > 128
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        bail!("tool_call 工具名无效");
    }
    let arguments: Value =
        serde_json::from_str(arguments).context("tool_call 参数 JSON 不完整或包含额外内容")?;
    if !arguments.is_object() {
        bail!("tool_call 参数必须是对象");
    }
    Ok(Action::Tool(ToolCall {
        kind: "tool_call".into(),
        name: name.into(),
        arguments,
    }))
}
fn normalize_legacy_object(value: Value) -> Result<ToolCall> {
    let object = value.as_object().context("工具调用必须为单个对象")?;
    // Observed long-context fallback shape: the model puts the tool name in
    // `type` and omits `name`. Normalize only the exact two-field call shape;
    // normal final/tool_call objects and objects with extra fields still take
    // their stricter paths. Tool schemas and authorization run afterwards.
    if object.len() == 2
        && object.contains_key("type")
        && (object.contains_key("arguments") || object.contains_key("parameters"))
    {
        let name = object["type"]
            .as_str()
            .context("工具类型必须是字符串")?;
        if !matches!(name, "tool_call" | "final" | "function")
            && !name.is_empty()
            && name.len() <= 128
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            let arguments = object
                .get("arguments")
                .or_else(|| object.get("parameters"))
                .unwrap();
            let arguments = if let Some(text) = arguments.as_str() {
                serde_json::from_str(text)?
            } else {
                arguments.clone()
            };
            if !arguments.is_object() {
                bail!("工具参数必须是对象");
            }
            return Ok(ToolCall {
                kind: "tool_call".into(),
                name: name.to_owned(),
                arguments,
            });
        }
    }
    let function = if let Some(function) = object.get("function") {
        if object
            .keys()
            .any(|k| !matches!(k.as_str(), "function" | "id" | "type"))
            || object.get("type").is_some_and(|v| v != "function")
        {
            bail!("不支持的 function 包裹字段");
        }
        function
    } else {
        &value
    };
    let args = function.as_object().context("function 必须为对象")?;
    if args.len() != 2
        || !args.contains_key("name")
        || !(args.contains_key("arguments") || args.contains_key("parameters"))
    {
        bail!("type 必须是 tool_call/final，或提供单个 name+arguments 调用");
    }
    let name = args["name"]
        .as_str()
        .context("工具名必须是字符串")?
        .to_owned();
    let arguments = args
        .get("arguments")
        .or_else(|| args.get("parameters"))
        .unwrap();
    let arguments = if let Some(text) = arguments.as_str() {
        serde_json::from_str(text)?
    } else {
        arguments.clone()
    };
    if !arguments.is_object() {
        bail!("工具参数必须是对象");
    }
    Ok(ToolCall {
        kind: "tool_call".into(),
        name,
        arguments,
    })
}

/// Normalize one DeepSeek DSML call into the same validated ToolCall used by JSON.
/// No DSML path can bypass tool schemas, serial scheduling, permissions or approval.
fn parse_dsml(response: &str) -> Result<Action> {
    static TAG: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"<(/?)｜DSML｜\s*(calls|tool_calls|_call|invoke|parameter)\b").unwrap()
    });
    let normalized = TAG
        .replace_all(response, "<$1｜DSML｜$2")
        .replace("｜tool_calls>", "｜calls>")
        .replace("｜_call>", "｜calls>");
    // Some gateways omit the outer calls tag but still return one complete
    // invoke. Accept only that exact shape; partial or multiple calls remain errors.
    let normalized = if !normalized.contains("<｜DSML｜calls>") {
        let invoke = normalized.find("<｜DSML｜invoke ");
        let close = normalized.find("</｜DSML｜invoke>");
        match (invoke, close) {
            (Some(start), Some(end)) if normalized[..start].trim().is_empty()
                && normalized.matches("<｜DSML｜invoke ").count() == 1
                && normalized.matches("</｜DSML｜invoke>").count() == 1
                && matches!(normalized[end + "</｜DSML｜invoke>".len()..].trim(), "" | "</｜DSML｜calls>") => {
                format!("<｜DSML｜calls>{}</｜DSML｜calls>", &normalized[start..end + "</｜DSML｜invoke>".len()])
            }
            _ => normalized,
        }
    } else {
        normalized
    };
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
        // Some DeepSeek responses encode only the shell timeout as
        // name="timeout_secs":120 followed immediately by the closing tag.
        // Consume a complete numeric field, never repair the command body.
        if name == "execute_shell" {
            if let Some(raw) = parameter.strip_prefix(r#"name="timeout_secs":"#) {
                let (number, remaining) = raw.split_once("</｜DSML｜parameter>")
                    .context("DSML timeout_secs 缺少结束标签")?;
                let seconds = serde_json::from_str::<u64>(number)
                    .context("DSML timeout_secs 必须是非负整数")?;
                if arguments.insert("timeout_secs".into(), Value::from(seconds)).is_some() {
                    bail!("DSML 参数重复，拒绝执行");
                }
                rest = remaining.trim();
                continue;
            }
        }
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
    // DeepSeek sometimes emits a generic `tool_call` invoke and puts the real
    // tool name beside an `arguments` wrapper. This exact two-field envelope
    // is unambiguous; unwrap it and still run the ordinary tool validation.
    let (name, arguments) = if name == "tool_call" {
        if arguments.len() != 2
            || !arguments.contains_key("name")
            || !arguments.contains_key("arguments")
        {
            bail!("DSML tool_call 包裹必须且只能包含 name 和 arguments");
        }
        let tool_name = arguments.remove("name").unwrap();
        let Value::String(tool_name) = tool_name else {
            bail!("DSML tool_call name 必须是字符串");
        };
        if tool_name.is_empty()
            || !tool_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            bail!("DSML tool_call 工具名无效");
        }
        let value = arguments.remove("arguments").unwrap();
        let value = match value {
            Value::String(text) => serde_json::from_str(&text)
                .context("DSML arguments 字符串不是合法 JSON")?,
            value => value,
        };
        if !value.is_object() {
            bail!("DSML arguments 必须是 JSON 对象");
        }
        (tool_name, value)
    // Some gateways wrap all parameters in one `arguments` object (the reported case).
    } else if arguments.contains_key("arguments") {
        if arguments.len() != 1 {
            bail!("DSML arguments 包裹不能与其他参数混用");
        }
        let value = arguments.remove("arguments").unwrap();
        // Some DSML gateways mark the wrapper as a string even when its
        // contents are a JSON object. Decode only this reserved wrapper;
        // ordinary string parameters keep their declared string semantics.
        let value = match value {
            Value::String(text) => serde_json::from_str(&text)
                .context("DSML arguments 字符串不是合法 JSON")?,
            value => value,
        };
        if !value.is_object() {
            bail!("DSML arguments 必须是 JSON 对象");
        }
        (name.to_owned(), value)
    } else {
        (name.to_owned(), Value::Object(arguments))
    };
    Ok(Action::Tool(ToolCall {
        kind: "tool_call".into(),
        name,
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
            r#"<｜DSML｜ calls><｜DSML｜ invoke name="read_file"><｜DSML｜ parameter name="arguments" string="true">{"path":"src/main.rs"}</｜DSML｜ parameter></｜DSML｜ invoke></｜DSML｜ calls>"#,
            r#"<｜DSML｜tool_calls><｜DSML｜invoke name="read_file"><｜DSML｜parameter name="path" string="true">src/main.rs</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜tool_calls>"#,
            r#"<｜DSML｜_call><｜DSML｜invoke name="read_file"><｜DSML｜parameter name="path" string="true">src/main.rs</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜_call>"#,
            r#"<｜DSML｜invoke name="read_file"><｜DSML｜parameter name="path" string="true">src/main.rs</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜_call>"#,
            r#"<｜DSML｜calls><｜DSML｜invoke name="tool_call"><｜DSML｜parameter name="name" string="true">execute_shell</｜DSML｜parameter><｜DSML｜parameter name="arguments" string="false">{"command":"pwd","timeout_secs":60}</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜calls>"#,
        ] {
            let Action::Tool(call) = parse(source).unwrap() else {
                panic!()
            };
            crate::tools::validate(&call).unwrap();
        }
        let one = r#"<｜DSML｜ invoke name="read_file"><｜DSML｜ parameter name="path" string="true">a</｜DSML｜ parameter></｜DSML｜ invoke>"#;
        assert!(parse(&format!("<｜DSML｜ calls>{one}{one}</｜DSML｜ calls>")).is_err());
        assert!(parse(&format!("{one}{one}</｜DSML｜_call>")).is_err());
        assert!(parse("<｜DSML｜invoke name=\"read_file\"><｜DSML｜parameter name=\"path\" string=\"true\">a").is_err());
        assert!(parse("<｜DSML｜ calls>").is_err());
        assert!(parse(r#"<｜DSML｜calls><｜DSML｜invoke name="read_file"><｜DSML｜parameter name="arguments" string="true">not an object</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜calls>"#).is_err());
        assert!(matches!(
            parse(&format!(
                "这是调用示例：<｜DSML｜ calls>{one}</｜DSML｜ calls>"
            ))
            .unwrap(),
            Action::Final(_)
        ));
    }

    #[test]
    fn control_tags_inside_json_arguments_remain_literal_data() {
        let value = serde_json::json!({"type":"tool_call","name":"write_file","arguments":{"path":"a.txt","content":"<｜DSML｜ calls><tool_call> literal"}});
        let Action::Tool(call) = parse(&value.to_string()).unwrap() else {
            panic!()
        };
        assert_eq!(
            call.arguments["content"],
            "<｜DSML｜ calls><tool_call> literal"
        );
    }

    #[test]
    fn observed_021_tool_tag_is_a_call_not_a_final_answer() {
        for source in [
            r#"我会先读取文件。<tool_call>read_file: {"path":"src/main.rs","start_line":1,"end_line":100}"#,
            r#"<tool_call>{"function":{"name":"read_file","arguments":{"path":"a"}}}</tool_call>"#,
            r#"{"name":"read_file","arguments":{"path":"a"}}"#,
            r#"{"type":"read_file","arguments":{"path":"a"}}"#,
            r#"<tool_call>list_dir>{"path":"."}</tool_call>"#,
            r#"让我检查环境。<tool_call>execute_shell{"command":"python3 --version"}"#,
        ] {
            let Action::Tool(call) = parse(source).unwrap() else {
                panic!()
            };
            crate::tools::validate(&call).unwrap();
        }
        assert!(parse(r#"<tool_call>read_file: {"path":"a"}<tool_call>write_file: {}"#).is_err());
        assert!(parse(r#"<tool_call>read_file: {"path":"a"} trailing"#).is_err());
        let long_prefix = format!("{}<tool_call>execute_shell{{\"command\":\"python3 --version\"}}", "检查环境后继续。".repeat(30));
        assert!(matches!(parse(&long_prefix), Ok(Action::Tool(_))));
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

    /// Deterministic xorshift fuzz（零依赖、固定种子可重放）：
    /// parse 在任意文本上不得 panic，且返回的工具调用必须带对象型 arguments。
    #[test]
    fn fuzz_parse_never_panics_and_keeps_call_shape() {
        let seeds: [&str; 16] = [
            "",
            "{}",
            "```json\n{\"type\":\"tool_call\",\"name\":\"read_file\",\"arguments\":{\"path\":\"a\"}}\n```",
            "{\"type\":\"final\",\"content\":\"你好\"}",
            "{\"name\":\"read_file\",\"arguments\":{\"path\":\"a\"}}",
            "<tool_call>read_file: {\"path\":\"a\"}",
            "<tool_call>{\"function\":{\"name\":\"list_dir\",\"arguments\":{}}}</tool_call>",
            "<tool_call>list_dir>{\"path\":\".\"}</tool_call>",
            "<｜DSML｜ calls><｜DSML｜ invoke name=\"read_file\"><｜DSML｜ parameter name=\"path\" string=\"true\">a</｜DSML｜ parameter></｜DSML｜ invoke></｜DSML｜ calls>",
            "先说明。\n{\"type\":\"tool_call\",\"name\":\"list_dir\",\"arguments\":{}}\n再说一句。",
            "{\"a\":\"}\",\"b\":\"{\\\"\"}",
            "[{\"type\":\"tool_call\",\"name\":\"a\",\"arguments\":{}}]",
            "{\"type\":\"tool_call\",\"name\":\"a\",\"arguments\":{}}{\"type\":\"tool_call\"}",
            "思考 ``` 不闭合 {\"type\":",
            "emoji 🐕 和中文 {\"type\":\"tool_call\"",
            "<think>推理</think><｜DSML｜ calls>x",
        ];
        let pieces: [&str; 22] = [
            "{",
            "}",
            "[",
            "]",
            "\"",
            "\\",
            "`",
            "\n",
            "\t",
            " ",
            "{\"type\":\"tool_call\"",
            "{\"type\":\"final\"",
            "\"arguments\":",
            "<tool_call>",
            "</tool_call>",
            "<｜DSML｜",
            "calls>",
            "</｜DSML｜ parameter>",
            "example:",
            "示例：",
            "#",
            "中",
        ];
        let mut rng: u64 = 0x243F_6A88_85A3_08D3;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for round in 0..20_000u64 {
            let mut text = String::new();
            if next() % 2 == 0 {
                for _ in 0..(next() % 12) {
                    text.push_str(pieces[(next() as usize) % pieces.len()]);
                }
            } else {
                let mut chars: Vec<char> =
                    seeds[(next() as usize) % seeds.len()].chars().collect();
                for _ in 0..(next() % 4 + 1) {
                    let idx = if chars.is_empty() {
                        0
                    } else {
                        (next() as usize) % (chars.len() + 1)
                    };
                    match next() % 3 {
                        0 if !chars.is_empty() => {
                            let at = idx.min(chars.len() - 1);
                            chars.remove(at);
                        }
                        1 => {
                            let at = idx.min(chars.len());
                            for ch in pieces[(next() as usize) % pieces.len()].chars() {
                                chars.insert(at, ch);
                            }
                        }
                        _ if !chars.is_empty() => {
                            let at = idx.min(chars.len() - 1);
                            let other = (next() as usize) % chars.len();
                            chars.swap(at, other);
                        }
                        _ => {}
                    }
                }
                text = chars.into_iter().collect();
            }
            match parse(&text) {
                Ok(Action::Tool(call)) => assert!(
                    call.arguments.is_object(),
                    "round {round}: arguments 必须是对象，输入 {text:?}"
                ),
                Ok(Action::Final(_) | Action::Stop(..)) | Err(_) => {}
            }
        }
    }
}
// Only a complete, standalone frame becomes a normal, approval-gated tool call.
fn file_block(source: &str) -> Result<Action> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Header {
        #[serde(rename = "type")]
        kind: String,
        name: String,
        arguments: serde_json::Map<String, Value>,
        raw_block: bool,
    }
    let (line, body) = source.split_once('\n').context("缺少文件正文")?;
    let mut header: Header = serde_json::from_str(line)?;
    let field = match header.name.as_str() {
        "write_file" => "content",
        "edit_file" => "new_text",
        _ => bail!("原文块仅用于 write_file 或 edit_file"),
    };
    let body = body.strip_suffix("\n<<<END_FILE>>>").context("原文块缺少结束行，请缩短分段后重试")?;
    if !header.raw_block || header.kind != "tool_call" || header.arguments.contains_key(field)
        || body.contains("<<<END_FILE>>>") || body.is_empty()
    {
        bail!("原文块格式错误或包含多个结束标记");
    }
    header.arguments.insert(field.into(), Value::String(body.into()));
    Ok(Action::Tool(ToolCall {
        kind: header.kind,
        name: header.name,
        arguments: Value::Object(header.arguments),
    }))
}

#[test]
fn raw_edit_preserves_latex_and_rejects_truncated_or_multiple_frames() {
    let header = r#"{"type":"tool_call","name":"edit_file","arguments":{"path":"a","old_text":"TODO"},"raw_block":true}"#;
    let body = "\\sqrt{x}\n\"quoted\"\n";
    let frame = format!("{header}\n{body}\n<<<END_FILE>>>");
    let Action::Tool(call) = parse(&frame).unwrap() else { panic!() };
    assert_eq!(call.arguments["new_text"], body);
    assert!(parse(&format!("{header}\n{body}")).is_err());
    assert!(parse(&format!("{frame}\n{frame}")).is_err());
}

#[test]
fn only_executor_can_mark_success() {
    assert!(parse(r#"{"type":"final","status":"succeeded","content":"ok"}"#).is_err());
    assert!(parse(r#"{"type":"final","content":" "}"#).is_err());
    assert!(matches!(parse(r#"{"type":"final","status":"needs_input","content":"Which path?"}"#),
        Ok(Action::Stop(crate::task::Status::NeedsInput, _))));
}

#[test]
fn orphan_think_boundary_precedes_prose_shortcut() {
    let text = format!("{}。</think>DONE", "Z".repeat(200));
    assert!(matches!(parse(&text).unwrap(), Action::Final(s) if s == "DONE"));
    let doc = "说明 `</think>` 的用途";
    assert!(matches!(parse(doc).unwrap(), Action::Final(s) if s == doc));
    assert!(parse("a</think>b</think>c").is_err());
}

#[test]
fn dsml_shell_numeric_timeout_still_requires_schema_validation() {
    let sample = r#"<｜DSML｜ calls><｜DSML｜ invoke name="execute_shell"><｜DSML｜ parameter name="command" string="true">printf ok</｜DSML｜ parameter><｜DSML｜ parameter name="timeout_secs":120</｜DSML｜ parameter></｜DSML｜ invoke></｜DSML｜ calls>"#;
    let Action::Tool(call) = parse(sample).unwrap() else { panic!() };
    assert_eq!(call.arguments, serde_json::json!({"command":"printf ok","timeout_secs":120}));
    crate::tools::validate(&call).unwrap();
    for bad in ["-2", "1.5", "120 extra", "120</｜DSML｜ parameter><｜DSML｜ parameter name=\"timeout_secs\":3"] {
        assert!(parse(&sample.replace(":120", &format!(":{bad}"))).is_err());
    }
    if let Ok(Action::Tool(call)) = parse(&sample.replace(":120",":999999")) {
        assert!(crate::tools::validate(&call).is_err());
    }
}
