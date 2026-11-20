//! 类型化的对话历史。序列化到请求体时必须与旧的内联 JSON 字符串约定
//! 逐字节一致（含键序），模型侧协议不变（见 agent.md）。
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// 工具执行结果，结构化保存于历史，只在序列化边界变成 JSON 字符串。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ToolOutcome {
    Success(Value),
    Failure(String),
}

/// 一条对话消息。工具观察不再以预序列化字符串混在 content 里。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Message {
    System(String),
    User(String),
    Assistant(String),
    ToolResult { name: String, outcome: ToolOutcome },
}

impl ToolOutcome {
    pub fn wire(&self) -> Value {
        match self {
            ToolOutcome::Success(data) => json!({"ok": true, "data": data}),
            ToolOutcome::Failure(error) => json!({"ok": false, "error": error}),
        }
    }
}

impl Message {
    pub fn tool_result(name: impl Into<String>, outcome: ToolOutcome) -> Self {
        Message::ToolResult {
            name: name.into(),
            outcome,
        }
    }

    /// 工具结果永远以 user 角色回传，不得升格为 system 指令。
    pub fn role(&self) -> &'static str {
        match self {
            Message::System(_) => "system",
            Message::User(_) | Message::ToolResult { .. } => "user",
            Message::Assistant(_) => "assistant",
        }
    }

    /// 模型看到的 content 字符串。工具结果序列化为历史上的
    /// `{"tool_result":…,"result":…}` 字节，键序一并保持。
    pub fn content(&self) -> String {
        match self {
            Message::System(text) | Message::User(text) | Message::Assistant(text) => text.clone(),
            Message::ToolResult { name, outcome } => format!(
                "{{\"tool_result\":{},\"result\":{}}}",
                serde_json::to_string(name).expect("字符串序列化不会失败"),
                outcome.wire()
            ),
        }
    }

    pub fn to_wire(&self) -> Value {
        json!({"role": self.role(), "content": self.content()})
    }

    /// 从请求体消息还原类型化形式（测试与回放用；生产路径只构造不解析）。
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn from_wire(value: &Value) -> Message {
        let role = value["role"].as_str().unwrap_or("user");
        let content = value["content"].as_str().unwrap_or_default();
        if let Some(message) = parse_tool_result(content) {
            return message;
        }
        match role {
            "system" => Message::System(content.to_owned()),
            "assistant" => Message::Assistant(content.to_owned()),
            _ => Message::User(content.to_owned()),
        }
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn parse_tool_result(content: &str) -> Option<Message> {
    if !content.starts_with("{\"tool_result\"") {
        return None;
    }
    let value: Value = serde_json::from_str(content).ok()?;
    let name = value["tool_result"].as_str()?.to_owned();
    let result = &value["result"];
    let outcome = if result["ok"] == true {
        ToolOutcome::Success(result["data"].clone())
    } else {
        ToolOutcome::Failure(result["error"].as_str().unwrap_or_default().to_owned())
    };
    Some(Message::ToolResult { name, outcome })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 序列化字节必须与历史格式逐字节一致（含 serde_json 键序）。
    #[test]
    fn wire_content_matches_legacy_bytes() {
        let success = Message::tool_result(
            "read_file",
            ToolOutcome::Success(json!({"path": "a", "content": "1: x"})),
        );
        assert_eq!(success.role(), "user");
        assert_eq!(
            success.content(),
            "{\"tool_result\":\"read_file\",\"result\":{\"data\":{\"content\":\"1: x\",\"path\":\"a\"},\"ok\":true}}"
        );
        let failure = Message::tool_result("write_file", ToolOutcome::Failure("拒绝".into()));
        assert_eq!(
            failure.content(),
            "{\"tool_result\":\"write_file\",\"result\":{\"error\":\"拒绝\",\"ok\":false}}"
        );
    }

    #[test]
    fn round_trips_through_wire_form() {
        for message in [
            Message::System("规则".into()),
            Message::User("你好".into()),
            Message::Assistant("答复".into()),
            Message::tool_result("read_file", ToolOutcome::Success(json!({"path": "a"}))),
            Message::tool_result("execute_shell", ToolOutcome::Failure("超时".into())),
        ] {
            assert_eq!(Message::from_wire(&message.to_wire()), message);
        }
    }

    #[test]
    fn prose_that_mentions_tool_result_is_not_an_observation() {
        let message =
            Message::from_wire(&json!({"role":"user","content":"解释 {\"tool_result\" 的含义"}));
        assert!(matches!(message, Message::User(_)));
    }
}
