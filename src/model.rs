//! Normalize gateway output before it reaches display, history or the tool parser.
use crate::parser::ToolCall;
use anyhow::{bail, Context, Result};
use serde_json::Value;

#[derive(Debug)]
pub enum Piece {
    Content(String),
    Reasoning(String),
}
#[derive(Clone, Copy, PartialEq)]
enum Channel {
    Undecided,
    Response,
    Think,
    Tools,
    Ignore,
}

#[derive(Clone, Copy, Default)]
struct LiteralState {
    started: bool,
    json: bool,
    quoted: bool,
    escaped: bool,
    code: bool,
}
impl LiteralState {
    fn feed(&mut self, text: &str) {
        for ch in text.chars() {
            if !self.started && !ch.is_whitespace() {
                self.started = true;
                self.json = matches!(ch, '{' | '[');
            }
            if self.json {
                if self.escaped {
                    self.escaped = false;
                } else if self.quoted && ch == '\\' {
                    self.escaped = true;
                } else if ch == '"' {
                    self.quoted = !self.quoted;
                }
            } else if ch == '`' {
                self.code = !self.code;
            }
        }
    }
    fn literal_after(mut self, text: &str) -> bool {
        self.feed(text);
        self.quoted || self.code
    }
}

pub struct Decoder {
    pending: String,
    channel: Channel,
    active: bool,
    seen_response: bool,
    literal: LiteralState,
    tool_text: String,
    pub tool: Option<ToolCall>,
    pub family: &'static str,
    defer_implicit_reasoning: bool,
}
impl Decoder {
    pub fn new(model: &str) -> Self {
        let profile = Protocol::for_model(model);
        let kimi = profile == Protocol::Kimi;
        let deepseek = profile == Protocol::DeepSeek;
        Self {
            pending: String::new(),
            channel: if kimi || deepseek {
                Channel::Undecided
            } else {
                Channel::Response
            },
            active: false,
            seen_response: false,
            literal: LiteralState::default(),
            tool_text: String::new(),
            tool: None,
            family: if kimi { "kimi-k3" } else { "chat-completions" },
            defer_implicit_reasoning: deepseek,
        }
    }
    pub fn explicit_reasoning(&mut self) {
        // Proper gateways already split reasoning_content and content.
        if !self.active && self.pending.is_empty() && self.channel == Channel::Undecided {
            self.channel = Channel::Response;
        }
    }
    pub fn push(&mut self, text: &str) -> Result<Vec<Piece>> {
        self.pending.push_str(text);
        if self.pending.len() + self.tool_text.len() > 1024 * 1024 {
            bail!("模型协议缓冲超过 1 MiB");
        }
        self.drain(false)
    }
    pub fn finish(&mut self) -> Result<Vec<Piece>> {
        let output = self.drain(true)?;
        if self.active && matches!(self.channel, Channel::Tools | Channel::Think) {
            bail!("模型通道未闭合，拒绝执行不完整调用");
        }
        Ok(output)
    }
    fn text(&mut self, text: String, out: &mut Vec<Piece>) {
        if text.is_empty() {
            return;
        }
        match self.channel {
            Channel::Think => out.push(Piece::Reasoning(text)),
            Channel::Response | Channel::Undecided => {
                if !text.trim().is_empty() {
                    self.seen_response = true;
                }
                self.literal.feed(&text);
                out.push(Piece::Content(text));
            }
            Channel::Tools => self.tool_text.push_str(&text),
            Channel::Ignore => {}
        }
    }
    fn drain(&mut self, eof: bool) -> Result<Vec<Piece>> {
        const MARKERS: [&str; 5] = [
            "<|open|>",
            "<|close|>",
            "<|end_of_msg|>",
            "<think>",
            "</think>",
        ];
        let mut out = Vec::new();
        loop {
            let next = MARKERS
                .iter()
                .filter_map(|m| self.pending.find(m).map(|i| (i, *m)))
                .min_by_key(|(i, _)| *i);
            let Some((index, marker)) = next else {
                if self.channel == Channel::Undecided && !eof {
                    let prose = self.pending.trim_start();
                    if !self.defer_implicit_reasoning || prose.is_empty()
                        || ["用户选择", "用户说", "我应该", "我需要", "好的，我已经掌握"]
                            .iter().any(|prefix| prefix.starts_with(prose) || prose.starts_with(prefix))
                    {
                        break;
                    }
                    self.channel = Channel::Response;
                }
                let keep = if eof {
                    0
                } else {
                    (1..=self.pending.len().min(32))
                        .rev()
                        .find(|n| {
                            self.pending.is_char_boundary(self.pending.len() - n)
                                && MARKERS
                                    .iter()
                                    .any(|m| m.starts_with(&self.pending[self.pending.len() - n..]))
                        })
                        .unwrap_or(0)
                };
                if eof && self.active && self.pending.contains("<|") {
                    bail!("模型通道控制标记不完整");
                }
                let end = self.pending.len() - keep;
                let text = self.pending.drain(..end).collect();
                self.text(text, &mut out);
                break;
            };
            // An inline code example can contain the first marker in a stream.
            if self.channel == Channel::Undecided && self.literal.literal_after(&self.pending[..index]) {
                self.channel = Channel::Response;
            }
            if self.channel == Channel::Response
                && (self.literal.literal_after(&self.pending[..index])
                    || (!self.active
                        && self.family != "kimi-k3"
                        && (self.seen_response || !self.pending[..index].trim().is_empty())))
            {
                let text = self.pending.drain(..index + marker.len()).collect();
                self.text(text, &mut out);
                continue;
            }
            let (tag, consume) = if marker == "<|open|>" || marker == "<|close|>" {
                let start = index + marker.len();
                let Some(end) = self.pending[start..].find("<|sep|>") else {
                    if eof || self.pending.len() - start > 4096 {
                        bail!("Kimi 通道头部未闭合");
                    }
                    break;
                };
                (
                    self.pending[start..start + end].to_owned(),
                    start + end + "<|sep|>".len(),
                )
            } else {
                (String::new(), index + marker.len())
            };
            let was_undecided = self.channel == Channel::Undecided;
            if was_undecided {
                self.channel = if marker == "</think>" || tag == "think" || tag == "response" {
                    Channel::Think
                } else {
                    Channel::Response
                };
            }
            // Ordinary text discussing XML tags must not change channel mid-answer.
            if matches!(marker, "<think>" | "</think>")
                && !self.active
                && !was_undecided
                && (self.seen_response || !self.pending[..index].trim().is_empty())
            {
                let text = self.pending.drain(..consume).collect();
                self.text(text, &mut out);
                continue;
            }
            let prefix = self.pending.drain(..index).collect();
            self.text(prefix, &mut out);
            let literal: String = self.pending.drain(..consume - index).collect();
            match marker {
                "<think>" => {
                    self.active = true;
                    self.channel = Channel::Think;
                }
                "</think>" => {
                    self.active = true;
                    self.channel = Channel::Response;
                }
                "<|end_of_msg|>" => {
                    self.active = true;
                    self.channel = Channel::Ignore;
                }
                _ => {
                    self.active = true;
                    let opening = marker == "<|open|>";
                    let name = tag.split_whitespace().next().unwrap_or("");
                    if self.channel == Channel::Tools && (name != "tools" || opening) {
                        self.tool_text.push_str(&literal);
                        continue;
                    }
                    match (opening, name) {
                        (true, "think") => self.channel = Channel::Think,
                        (true, "response") => {
                            self.channel = Channel::Response;
                            self.literal = LiteralState::default();
                        }
                        (true, "tools") => {
                            self.channel = Channel::Tools;
                            self.tool_text.clear();
                        }
                        (false, "tools") => {
                            if self.tool.is_some() {
                                bail!("每次仅允许一个 Kimi 工具调用");
                            }
                            self.tool = Some(parse_xtml_call(&self.tool_text)?);
                            self.channel = Channel::Ignore;
                        }
                        (true, "message") => {
                            if !tag.contains("role=\"assistant\"") {
                                bail!("模型输出了非 assistant 的消息控制头");
                            }
                            self.channel = Channel::Ignore;
                        }
                        (false, "think" | "response" | "message") => self.channel = Channel::Ignore,
                        _ => bail!("未知 Kimi 通道：{tag}"),
                    }
                }
            }
        }
        Ok(out)
    }
}

fn parse_xtml_call(source: &str) -> Result<ToolCall> {
    fn take_tag(source: &mut &str, opening: bool) -> Result<String> {
        *source = source.trim_start();
        let marker = if opening { "<|open|>" } else { "<|close|>" };
        let rest = source
            .strip_prefix(marker)
            .context("Kimi 工具标签顺序无效")?;
        let (header, remaining) = rest.split_once("<|sep|>").context("Kimi 工具标签未闭合")?;
        *source = remaining;
        Ok(header.to_owned())
    }
    fn attr(header: &str, key: &str) -> Result<String> {
        let prefix = format!("{key}=\"");
        let rest = header.split_once(&prefix).context("Kimi 工具属性缺失")?.1;
        let value = rest.split_once('"').context("Kimi 工具属性未闭合")?.0;
        Ok(value.replace("&quot;", "\"").replace("&amp;", "&"))
    }
    let mut rest = source;
    let call = take_tag(&mut rest, true)?;
    if !call.starts_with("call ") {
        bail!("Kimi tools 必须包含一个 call");
    }
    let name = attr(&call, "tool")?;
    if attr(&call, "index")? != "1" {
        bail!("Kimi 每次只允许索引为 1 的单个 call");
    }
    let mut args = serde_json::Map::new();
    let mut json_seen = false;
    loop {
        rest = rest.trim_start();
        if rest.starts_with("<|close|>") {
            if take_tag(&mut rest, false)? != "call" || !rest.trim().is_empty() {
                bail!("Kimi 每次仅允许一个完整 call，禁止并行或嵌套");
            }
            break;
        }
        let header = take_tag(&mut rest, true)?;
        let tag = header.split_whitespace().next().unwrap_or("");
        if tag != "argument" && tag != "json" {
            bail!("Kimi call 只允许 argument/json 参数");
        }
        let close = format!("<|close|>{tag}<|sep|>");
        let (text, remaining) = rest.split_once(&close).context("Kimi 工具参数未闭合")?;
        if text.contains("<|open|>") {
            bail!("Kimi 参数不允许嵌套调用标签");
        }
        let kind = attr(&header, "type")?;
        let value = if kind == "string" {
            Value::String(text.to_owned())
        } else {
            serde_json::from_str(text).context("Kimi 参数 JSON 无效")?
        };
        let correct = match kind.as_str() {
            "string" => value.is_string(),
            "object" => value.is_object(),
            "array" => value.is_array(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => false,
        };
        if !correct {
            bail!("Kimi 参数声明类型与实际内容不一致");
        }
        if tag == "json" {
            if !args.is_empty() || json_seen {
                bail!("Kimi json 与其他参数不能混用");
            }
            args = value.as_object().context("Kimi json 必须是对象")?.clone();
            json_seen = true;
        } else if json_seen {
            bail!("Kimi json 与其他参数不能混用");
        } else if args.insert(attr(&header, "key")?, value).is_some() {
            bail!("Kimi 参数重复");
        }
        rest = remaining;
    }
    Ok(ToolCall {
        kind: "tool_call".into(),
        name,
        arguments: Value::Object(args),
    })
}

#[derive(Default)]
pub struct NativeCall {
    name: String,
    arguments: String,
    id: Option<String>,
    seen: bool,
}
impl NativeCall {
    pub fn push(&mut self, calls: &Value) -> Result<()> {
        let calls = calls.as_array().context("tool_calls 必须是数组")?;
        if calls.len() > 1 {
            bail!("禁止原生并行工具调用，每次最多一个");
        }
        for call in calls {
            if call["index"].as_u64().unwrap_or(0) != 0 {
                bail!("禁止原生并行工具调用，每次最多一个");
            }
            if let Some(id) = call["id"].as_str() {
                if self.id.as_deref().is_some_and(|old| old != id) {
                    bail!("原生调用 id 改变，拒绝混合调用");
                }
                self.id = Some(id.to_owned());
            }
            if call["type"].as_str().is_some_and(|kind| kind != "function") {
                bail!("不支持的原生调用类型");
            }
            if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                self.name.push_str(name);
            }
            if let Some(args) = call.pointer("/function/arguments").and_then(Value::as_str) {
                self.arguments.push_str(args);
            }
            self.seen = true;
            if self.name.len() > 128 || self.arguments.len() > 256 * 1024 {
                bail!("原生工具调用超过大小限制");
            }
        }
        Ok(())
    }
    pub fn finish(&self) -> Result<Option<ToolCall>> {
        if !self.seen {
            return Ok(None);
        }
        if self.name.is_empty() {
            bail!("原生工具调用缺少 name");
        }
        let arguments: Value =
            serde_json::from_str(&self.arguments).context("原生工具参数 JSON 不完整")?;
        if !arguments.is_object() {
            bail!("原生工具参数必须为对象");
        }
        Ok(Some(ToolCall {
            kind: "tool_call".into(),
            name: self.name.clone(),
            arguments,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn decode(source: &str) -> (String, String) {
        let mut decoder = Decoder::new("Kimi-K3");
        let mut content = String::new();
        let mut thought = String::new();
        for ch in source.chars() {
            for part in decoder.push(&ch.to_string()).unwrap() {
                match part {
                    Piece::Content(s) => content.push_str(&s),
                    Piece::Reasoning(s) => thought.push_str(&s),
                }
            }
        }
        for part in decoder.finish().unwrap() {
            match part {
                Piece::Content(s) => content.push_str(&s),
                Piece::Reasoning(s) => thought.push_str(&s),
            }
        }
        (content, thought)
    }
    #[test]
    fn kimi_prefill_and_split_control_tokens_never_leak() {
        let (answer,thought)=decode("内部思考<|close|>think<|sep|><|open|>response<|sep|>最终回答<|close|>response<|sep|><|close|>message<|sep|><|end_of_msg|>");
        assert_eq!(answer, "最终回答");
        assert_eq!(thought, "内部思考");
        assert_eq!(decode("普通的回答").0, "普通的回答");
        let body = r#"{"type":"tool_call","name":"write_file","arguments":{"path":"a","content":"<|open|>response<|sep|>literal"}}"#;
        let framed = format!("<|open|>response<|sep|>{body}<|close|>response<|sep|>");
        assert_eq!(decode(&framed).0, body);
    }
    #[test]
    fn ordinary_tag_examples_remain_text_and_incomplete_tools_are_rejected() {
        let source = "解释标签 <think> 和 </think> 的作用";
        let mut decoder = Decoder::new("GLM-5.3");
        let mut output = String::new();
        for ch in source.chars() {
            for part in decoder.push(&ch.to_string()).unwrap() {
                if let Piece::Content(text) = part {
                    output.push_str(&text);
                }
            }
        }
        for part in decoder.finish().unwrap() {
            if let Piece::Content(text) = part {
                output.push_str(&text);
            }
        }
        assert_eq!(output, source);
        for body in [
            "<|open|>call tool=\"read_file\" index=\"2\"<|sep|><|close|>call<|sep|>",
            "<|open|>call tool=\"read_file\" index=\"1\"<|sep|><|open|>argument key=\"path\" type=\"number\"<|sep|>\"a\"<|close|>argument<|sep|><|close|>call<|sep|>",
        ] {assert!(parse_xtml_call(body).is_err());}
    }

    #[test]
    fn native_fragments_and_batches_are_validated() {
        let mut call = NativeCall::default();
        call.push(
            &json!([{"index":0,"id":"a","function":{"name":"read_","arguments":"{\"path\":"}}]),
        )
        .unwrap();
        call.push(&json!([{"index":0,"function":{"name":"file","arguments":"\"a\"}"}}]))
            .unwrap();
        assert_eq!(call.finish().unwrap().unwrap().name, "read_file");
        assert!(call
            .push(&json!([{"index":1,"function":{"name":"write_file"}}]))
            .is_err());
    }
    #[test]
    fn kimi_tool_channels_normalize_to_single_call() {
        let mut decoder = Decoder::new("Kimi-K3");
        decoder.push("<|open|>tools<|sep|><|open|>call tool=\"read_file\" index=\"1\"<|sep|><|open|>argument key=\"path\" type=\"string\"<|sep|>src/main.rs<|close|>argument<|sep|><|close|>call<|sep|><|close|>tools<|sep|>").unwrap();
        decoder.finish().unwrap();
        assert_eq!(decoder.tool.unwrap().arguments["path"], "src/main.rs");
    }

    fn feed(decoder: &mut Decoder, text: &str, content: &mut String, thought: &mut String) {
        for part in decoder.push(text).unwrap() {
            match part {
                Piece::Content(s) => content.push_str(&s),
                Piece::Reasoning(s) => thought.push_str(&s),
            }
        }
    }

    fn decode_parts(model: &str, parts: &[&str]) -> (String, String, String) {
        let mut decoder = Decoder::new(model);
        let mut content = String::new();
        let mut thought = String::new();
        for part in parts {
            feed(&mut decoder, part, &mut content, &mut thought);
        }
        for part in decoder.finish().unwrap() {
            match part {
                Piece::Content(s) => content.push_str(&s),
                Piece::Reasoning(s) => thought.push_str(&s),
            }
        }
        let tool = serde_json::to_string(&decoder.tool).unwrap();
        (content, thought, tool)
    }

    #[test]
    fn deepseek_orphan_think_close_keeps_analysis_out_of_content() {
        let source = "用户选择了像素风，需要先创建样帧。让我整理需求。</think>我会继续制作。";
        let (content, thought, _) = decode_parts("DeepSeek-V4-Flash", &[source]);
        assert_eq!(content, "我会继续制作。");
        assert_eq!(thought, "用户选择了像素风，需要先创建样帧。让我整理需求。");
        let chunks: Vec<String> = source.chars().map(|ch| ch.to_string()).collect();
        let chunks: Vec<&str> = chunks.iter().map(String::as_str).collect();
        assert_eq!(decode_parts("DeepSeek-V4-Flash", &chunks).0, content);
    }

    /// 同一条流无论怎么切分网络块，归一化输出必须一致（分块不变量）。
    #[test]
    fn chunking_never_changes_decoder_output() {
        let sources = [
            "内部思考<|close|>think<|sep|><|open|>response<|sep|>最终回答<|close|>response<|sep|><|close|>message<|sep|><|end_of_msg|>",
            "解释 <think> 标签 </think> 混排",
            "<|open|>response<|sep|>{\"type\":\"tool_call\",\"name\":\"write_file\",\"arguments\":{\"path\":\"a\",\"content\":\"<|open|>response<|sep|>literal\"}}<|close|>response<|sep|>",
            "<|open|>tools<|sep|><|open|>call tool=\"read_file\" index=\"1\"<|sep|><|open|>argument key=\"path\" type=\"string\"<|sep|>src/中 文件.rs<|close|>argument<|sep|><|close|>call<|sep|><|close|>tools<|sep|>",
            "普通回答与字面量 {\"a\":\"<|open|>response<|sep|>\"} 混排",
        ];
        for source in sources {
            let whole = decode_parts("Kimi-K3", &[source]);
            let per_char: Vec<String> = source.chars().map(|c| c.to_string()).collect();
            let per_char: Vec<&str> = per_char.iter().map(String::as_str).collect();
            assert_eq!(
                whole,
                decode_parts("Kimi-K3", &per_char),
                "per-char 切分不一致：{source:?}"
            );
            let mut rng: u64 = 0x1234_5678_9ABC_DEF0;
            for _ in 0..4 {
                let mut parts: Vec<&str> = Vec::new();
                let mut rest = source;
                while !rest.is_empty() {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    let mut end = ((rng as usize) % 7 + 1).min(rest.len());
                    while !rest.is_char_boundary(end) {
                        end += 1;
                    }
                    parts.push(&rest[..end]);
                    rest = &rest[end..];
                }
                assert_eq!(
                    whole,
                    decode_parts("Kimi-K3", &parts),
                    "随机切分不一致：{source:?}"
                );
            }
        }
    }

    /// 通道未闭合意味着调用/思考不完整，finish 必须拒绝而不是放行。
    #[test]
    fn unclosed_tool_or_think_channel_is_rejected() {
        for source in [
            "<|open|>tools<|sep|><|open|>call tool=\"read_file\" index=\"1\"<|sep|>",
            "内部思考<|close|>think<|sep|><|open|>think<|sep|>又开了一段没闭合",
        ] {
            let mut decoder = Decoder::new("Kimi-K3");
            decoder.push(source).unwrap();
            assert!(decoder.finish().is_err(), "{source:?}");
        }
    }

    #[test]
    fn native_rejects_id_changes_and_invalid_finish() {
        let mut call = NativeCall::default();
        call.push(&json!([{"index":0,"id":"a","function":{"name":"read_file","arguments":"{}"}}]))
            .unwrap();
        assert!(call
            .push(&json!([{"index":0,"id":"b","function":{"arguments":"{}"}}]))
            .is_err());

        let mut missing_name = NativeCall::default();
        missing_name
            .push(&json!([{"index":0,"function":{"arguments":"{}"}}]))
            .unwrap();
        assert!(missing_name.finish().is_err());

        let mut non_object = NativeCall::default();
        non_object
            .push(&json!([{"index":0,"function":{"name":"read_file","arguments":"[1,2]"}}]))
            .unwrap();
        assert!(non_object.finish().is_err());

        let mut broken = NativeCall::default();
        broken
            .push(&json!([{"index":0,"function":{"name":"read_file","arguments":"{\"path\":"}}]))
            .unwrap();
        assert!(broken.finish().is_err());

        assert!(NativeCall::default().finish().unwrap().is_none());
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Protocol {
    Kimi,
    DeepSeek,
    Chat,
}

impl Protocol {
    fn for_model(model: &str) -> Self {
        let id = model.to_ascii_lowercase();
        if id.contains("kimi-k3") {
            Self::Kimi
        } else if id.contains("deepseek") {
            Self::DeepSeek
        } else {
            Self::Chat
        }
    }
}

// Adapt each attempt separately, including HTTP failover. Leave planning and
// structured responses alone and never mutate user messages or stored history.
pub fn adapt_request(model: &str, payload: &mut Value) {
    if payload.get("response_format").is_some() { return; }
    let hint = match Protocol::for_model(model) {
        Protocol::Kimi => "工具调用只输出单个 JSON，不混入思考标签或解释。续接结束时使用 JSON final。",
        Protocol::DeepSeek => "工具调用优先用单个 JSON，避免 DSML 嵌套参数。长文分段使用原文块。",
        Protocol::Chat => return,
    };
    let Some(first) = payload.pointer_mut("/messages/0") else { return };
    if first["role"] != "system" { return; }
    if let Some(text) = first["content"].as_str() {
        first["content"] = Value::String(text.replacen(
            "优先使用 JSON 协议，不要把 DSML 控制标签当作最终回答", hint, 1,
        ));
    }
}

#[test]
fn failover_uses_destination_protocol() {
    let original = serde_json::json!({"messages":[{"role":"system","content":
        "优先使用 JSON 协议，不要把 DSML 控制标签当作最终回答"}]});
    for (id, expected) in [("Kimi-K3.1", "JSON final"), ("DeepSeek-V4", "原文块")] {
        let mut attempt = original.clone();
        adapt_request(id, &mut attempt);
        assert!(attempt["messages"][0]["content"].as_str().unwrap().contains(expected));
    }
    let mut generic = original.clone();
    adapt_request("unknown", &mut generic);
    assert_eq!(generic, original);
}
