//! Deterministic generation recovery. Invalid output never becomes conversation evidence.
use crate::api::StreamReport;
use anyhow::{bail, Result};
use std::time::Duration;

#[derive(Debug)]
pub struct OutputFault;
impl std::fmt::Display for OutputFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("模型输出违反单调用协议或出现重复生成，已提前中断")
    }
}
impl std::error::Error for OutputFault {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Empty,
    ThinkingExhausted,
    Truncated,
    Anomalous,
    Deadline,
    Transport,
}
impl Failure {
    pub fn code(self)-> &'static str {match self {Self::Empty=>"empty",Self::ThinkingExhausted=>"thinking_exhausted",Self::Truncated=>"truncated",Self::Anomalous=>"anomalous",Self::Deadline=>"deadline",Self::Transport=>"transport"}}
    pub fn label(self) -> &'static str {
        match self {
            Self::Empty => "空正文",
            Self::ThinkingExhausted => "思考耗尽且无正文",
            Self::Truncated => "有效正文截断",
            Self::Anomalous => "异常生成",
            Self::Deadline => "生成达到总时限或有效内容停滞",
            Self::Transport => "模型流意外中断",
        }
    }
    pub fn needs_switch(self) -> bool {
        self != Self::Truncated
    }
    pub fn exhausted_output_budget(self) -> bool {
        matches!(self, Self::ThinkingExhausted | Self::Truncated)
    }
}

pub fn transient_stream_error(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}");
    [
        "读取模型流失败",
        "模型连接提前关闭",
        "等待模型后续数据超时",
        "未收到 [DONE]",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// Increase a generation budget after a token-limit failure. Two bounded
/// recoveries take the default 8K budget to 16K and then 32K. An explicitly
/// larger user budget is never reduced, and the CLI's 64K ceiling still wins.
pub fn next_output_budget(configured: u64, current: Option<u64>) -> u64 {
    let ceiling = configured.clamp(32_768, 65_536);
    current
        .unwrap_or(configured)
        .saturating_mul(2)
        .min(ceiling)
        .max(configured)
}
pub fn anomalous(text: &str) -> bool {
    // A completed protocol object permits only whitespace afterwards.
    // This also catches different objects and punctuation loops.
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') {
        let mut objects = serde_json::Deserializer::from_str(trimmed).into_iter::<serde_json::Value>();
        if let Some(Ok(value)) = objects.next() {
            if matches!(value["type"].as_str(), Some("final" | "tool_call"))
                && !(value["type"] == "tool_call" && value["raw_block"] == true
                    && matches!(value["name"].as_str(), Some("write_file" | "edit_file"))
                    && trimmed[objects.byte_offset()..].starts_with('\n'))
                && !trimmed[objects.byte_offset()..].trim().is_empty()
            {
                return true;
            }
        }
    }
    if [
        "<｜end▁of▁repo▁name｜>",
        "<｜begin▁of▁repo",
        "<|endoftext|>",
    ]
    .iter()
    .any(|tag| text.contains(tag))
    {
        return true;
    }
    // Only reject substantial, consecutive exact repetition; multilingual prose is valid.
    let lines: Vec<_> = text.lines().filter(|line| line.len() >= 40).collect();
    lines
        .windows(8)
        .any(|chunk| chunk.iter().all(|line| *line == chunk[0]))
        || (text.chars().count() >= 512
            && text.chars().filter(|c| *c == '\u{fffd}').count() * 20 > text.chars().count())
}
pub fn classify(text: &str, report: &StreamReport) -> Option<Failure> {
    if anomalous(text) {
        Some(Failure::Anomalous)
    } else if report.protocol_error.is_some() {
        None
    } else if text.trim().is_empty() && report.tool_call.is_none() {
        Some(if report.truncated() {
            Failure::ThinkingExhausted
        } else {
            Failure::Empty
        })
    } else if report.truncated() {
        Some(Failure::Truncated)
    } else {
        None
    }
}
#[derive(Debug)]
pub struct Budget {
    spent: Duration,
    limit: Duration,
    pub attempts: usize,
    tokens: u64,
    usage_known: bool,
    token_limit: u64,
}
impl Default for Budget {
    fn default() -> Self {
        Self::new(8192, Duration::from_secs(900))
    }
}
impl Budget {
    pub fn new(output_budget: u64, limit: Duration) -> Self {
        let second = next_output_budget(output_budget, None);
        let third = next_output_budget(output_budget, Some(second));
        Self {
            spent: Duration::ZERO,
            limit,
            attempts: 0,
            tokens: 0,
            usage_known: false,
            token_limit: output_budget.saturating_add(second).saturating_add(third),
        }
    }
    pub fn remaining(&self) -> Duration {
        self.limit.saturating_sub(self.spent)
    }
    pub fn charge_time(&mut self, elapsed: Duration) {
        self.spent += elapsed;
    }
    pub fn observe(&mut self, tokens: Option<u64>) {
        if let Some(count) = tokens {
            self.usage_known = true;
            self.tokens = self.tokens.saturating_add(count);
        }
    }
    /// Start a fresh recovery epoch after concrete tool progress. Limits are
    /// per uninterrupted generation failure streak, not per entire task.
    pub fn reset_epoch(&mut self) {
        self.spent = Duration::ZERO;
        self.attempts = 0;
        self.tokens = 0;
        self.usage_known = false;
    }
    pub fn recover(&mut self, failure: Failure) -> Result<()> {
        if self.attempts >= 2 || self.tokens >= self.token_limit || self.remaining().is_zero() {
            bail!(
                "恢复止损：{}；恢复 {}/2 次，已报告输出 {} tokens，累计 {} 秒；真实工具记录已保留",
                failure.label(),
                self.attempts,
                if self.usage_known { self.tokens.to_string() } else { "未知".to_owned() },
                self.spent.as_secs()
            );
        }
        self.attempts += 1;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_usage_is_distinct_from_zero_after_timeout() {
        let mut budget = Budget::default();
        for count in [Some(0), None] {
            budget.reset_epoch();
            budget.observe(count);
            budget.charge_time(Duration::from_secs(901));
            let error = budget.recover(Failure::Deadline).unwrap_err().to_string();
            assert!(error.contains(if count.is_some() { "输出 0 tokens" } else { "输出 未知 tokens" }));
        }
    }
    #[test]
    fn classifies_without_confusing_protocol_and_generation() {
        let mut r = StreamReport {
            finish_reason: Some("length".into()),
            ..Default::default()
        };
        assert_eq!(classify("", &r), Some(Failure::ThinkingExhausted));
        assert_eq!(
            classify("normal partial answer", &r),
            Some(Failure::Truncated)
        );
        assert_eq!(
            classify("<｜end▁of▁repo▁name｜>garbage", &r),
            Some(Failure::Anomalous)
        );
        r.protocol_error = Some("bad DSML".into());
        assert_eq!(classify("", &r), None);
        assert!(!anomalous(&"中文 English русский\n".repeat(20)));
    }
    #[test]
    fn detects_split_template_tokens_and_repetition_without_language_heuristics() {
        let mut chunks = String::from("text <｜end▁of▁repo");
        assert!(!anomalous(&chunks));
        chunks.push_str("▁name｜>garbage");
        assert!(anomalous(&chunks));
        assert!(anomalous(
            &"long invalid repeated output of at least forty bytes\n".repeat(8)
        ));
        assert!(anomalous(&"�".repeat(600)));
        assert!(!anomalous("中文解释 English API пример ответа"));
    }
    #[test]
    fn shared_limits_and_two_bounded_rewrites() {
        let mut b = Budget::default();
        b.recover(Failure::Empty).unwrap();
        b.recover(Failure::Anomalous).unwrap();
        assert!(b.recover(Failure::Deadline).is_err());
        let mut b = Budget::default();
        b.observe(Some(57344));
        assert!(b.recover(Failure::Empty).is_err());
        let mut b = Budget::default();
        b.recover(Failure::Truncated).unwrap();
        b.recover(Failure::Truncated).unwrap();
        assert!(b.recover(Failure::Truncated).is_err());
        b.spent = Duration::from_secs(901);
        assert!(b.recover(Failure::Empty).is_err());
    }

    #[test]
    fn truncated_output_budget_grows_without_lowering_explicit_values() {
        assert_eq!(next_output_budget(8192, None), 16384);
        assert_eq!(next_output_budget(8192, Some(16384)), 32768);
        assert_eq!(next_output_budget(40000, None), 40000);
        assert_eq!(next_output_budget(65536, None), 65536);
    }

    #[test]
    fn concrete_progress_starts_a_fresh_recovery_epoch() {
        let mut b = Budget::default();
        b.charge_time(Duration::from_secs(700));
        b.observe(Some(16_384));
        b.recover(Failure::Truncated).unwrap();
        b.reset_epoch();
        assert_eq!(b.attempts, 0);
        assert_eq!(b.remaining(), Duration::from_secs(900));
        b.recover(Failure::Truncated).unwrap();
    }

    #[test]
    fn recognizes_broken_streams_as_transient_generation_failures() {
        for message in [
            "读取模型流失败: unexpected EOF",
            "模型连接提前关闭，未收到 [DONE]",
            "等待模型后续数据超时",
        ] {
            assert!(transient_stream_error(&anyhow::anyhow!(message)));
        }
        assert!(!transient_stream_error(&anyhow::anyhow!("HTTP 401")));
    }
}

/// Terminal recovery decisions must survive conversion to user-facing text.
#[derive(Debug)]
pub struct Stop(pub String);
impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.0.fmt(f) }
}
impl std::error::Error for Stop {}

#[cfg(test)]
mod repeated_final_tests {
    #[test]
    fn streamed_final_loop_is_detected_before_truncation() {
        let answer = r#"{"type":"final","content":"你好"}"#;
        assert!(!super::anomalous(answer));
        assert!(super::anomalous(&[answer; 4].join(" ")));
        assert!(!super::anomalous(&format!("Example: {}", answer.repeat(4))));
    }
}

#[test]
fn streamed_literal_body_is_not_a_second_action() {
    let header = r#"{"type":"tool_call","name":"write_file","arguments":{"path":"a"},"raw_block":true}"#;
    let response = format!("{header}\n正文\n<<<END_FILE>>>");
    for (end, _) in response.char_indices() {
        assert!(!anomalous(&response[..end]));
    }
    assert!(!anomalous(&response));
    assert!(anomalous(&response.replace("write_file", "execute_shell")));
    assert!(anomalous(&format!("{header}{header}")));
}
