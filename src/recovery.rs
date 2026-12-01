//! Deterministic generation recovery. Invalid output never becomes conversation evidence.
use crate::api::StreamReport;
use anyhow::{bail, Result};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Empty,
    ThinkingExhausted,
    Truncated,
    Anomalous,
    Deadline,
}
impl Failure {
    pub fn code(self)-> &'static str {match self {Self::Empty=>"empty",Self::ThinkingExhausted=>"thinking_exhausted",Self::Truncated=>"truncated",Self::Anomalous=>"anomalous",Self::Deadline=>"deadline"}}
    pub fn label(self) -> &'static str {
        match self {
            Self::Empty => "空正文",
            Self::ThinkingExhausted => "思考耗尽且无正文",
            Self::Truncated => "有效正文截断",
            Self::Anomalous => "异常生成",
            Self::Deadline => "生成达到总时限或有效内容停滞",
        }
    }
    pub fn needs_switch(self) -> bool {
        self != Self::Truncated
    }
}
pub fn anomalous(text: &str) -> bool {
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
    pub attempts: usize,
    tokens: u64,
    continuation: bool,
}
impl Default for Budget {
    fn default() -> Self {
        Self {
            spent: Duration::ZERO,
            attempts: 0,
            tokens: 0,
            continuation: false,
        }
    }
}
impl Budget {
    pub fn remaining(&self) -> Duration {
        Duration::from_secs(240).saturating_sub(self.spent)
    }
    pub fn charge_time(&mut self, elapsed: Duration) {
        self.spent += elapsed;
    }
    pub fn observe(&mut self, tokens: Option<u64>) {
        self.tokens = self.tokens.saturating_add(tokens.unwrap_or(0));
    }
    pub fn recover(&mut self, failure: Failure) -> Result<()> {
        if self.attempts >= 2 || self.tokens >= 24576 || self.remaining().is_zero() {
            bail!(
                "恢复止损：{}；恢复 {}/2 次，已报告输出 {} tokens，累计 {} 秒；真实工具记录已保留",
                failure.label(),
                self.attempts,
                self.tokens,
                self.spent.as_secs()
            );
        }
        if failure == Failure::Truncated && self.continuation {
            bail!("恢复止损：正文连续截断，禁止无限续写");
        }
        self.continuation |= failure == Failure::Truncated;
        self.attempts += 1;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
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
    fn shared_limits_and_one_continuation() {
        let mut b = Budget::default();
        b.recover(Failure::Empty).unwrap();
        b.recover(Failure::Anomalous).unwrap();
        assert!(b.recover(Failure::Deadline).is_err());
        let mut b = Budget::default();
        b.observe(Some(24576));
        assert!(b.recover(Failure::Empty).is_err());
        let mut b = Budget::default();
        b.recover(Failure::Truncated).unwrap();
        assert!(b.recover(Failure::Truncated).is_err());
        b.spent = Duration::from_secs(241);
        assert!(b.recover(Failure::Empty).is_err());
    }
}

/// Terminal recovery decisions must survive conversion to user-facing text.
#[derive(Debug)]
pub struct Stop(pub String);
impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.0.fmt(f) }
}
impl std::error::Error for Stop {}
