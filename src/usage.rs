//! Server-reported tokens only. Request JSON bytes are a separate client budget.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const CONTEXT_BYTES: usize = 512 * 1024;
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub reasoning: Option<u64>,
    pub cached: Option<u64>,
    pub total: Option<u64>,
}
impl TokenUsage {
    pub fn parse(value: &Value) -> Self {
        let first = |paths: &[&str]| {
            paths
                .iter()
                .find_map(|p| value.pointer(p).and_then(Value::as_u64))
        };
        Self {
            input: first(&["/prompt_tokens", "/input_tokens"]),
            output: first(&["/completion_tokens", "/output_tokens"]),
            reasoning: first(&[
                "/completion_tokens_details/reasoning_tokens",
                "/output_tokens_details/reasoning_tokens",
            ]),
            cached: first(&[
                "/prompt_tokens_details/cached_tokens",
                "/input_tokens_details/cached_tokens",
                "/prompt_cache_hit_tokens",
            ]),
            total: first(&["/total_tokens"]),
        }
    }
    pub fn merge(&mut self, new: &Self) {
        macro_rules! update {($($field:ident),*)=>{$(if new.$field.is_some(){self.$field=new.$field;})*};}
        update!(input, output, reasoning, cached, total);
    }
    pub fn reported(&self) -> bool {
        self.input.is_some()
            || self.output.is_some()
            || self.reasoning.is_some()
            || self.cached.is_some()
            || self.total.is_some()
    }
    pub fn line(&self) -> String {
        let f = |v: Option<u64>| v.map_or("未知".into(), |n| n.to_string());
        format!(
            "入 {} · 出 {} · 思考 {} · 缓存 {} · 总 {}",
            f(self.input),
            f(self.output),
            f(self.reasoning),
            f(self.cached),
            f(self.total)
        )
    }
}
#[derive(Debug, Clone)]
pub struct ContextInfo {
    pub step: u64,
    pub bytes: usize,
    pub messages: usize,
    pub max_output: u64,
    pub window: Option<u64>,
    pub excerpted: bool,
}
impl ContextInfo {
    pub fn line(&self) -> String {
        format!(
            "上下文JSON {:.1}/512 KiB（{:.1}% 客户端预算）· {}条 · 输出预算{}t{}",
            self.bytes as f64 / 1024.,
            self.bytes as f64 * 100. / CONTEXT_BYTES as f64,
            self.messages,
            self.max_output,
            if self.excerpted {
                " · 节选重试"
            } else {
                ""
            }
        )
    }
}
#[derive(Debug, Default)]
struct Entry {
    usage: TokenUsage,
    finished: bool,
    complete: bool,
}
#[derive(Default)]
pub struct Ledger {
    entries: BTreeMap<(u64, u64), Entry>,
}
#[derive(Default)]
pub struct Summary {
    pub requests: usize,
    pub reported: usize,
    pub finished: usize,
    pub complete: usize,
    pub known: TokenUsage,
    coverage: [usize; 5],
}
impl Ledger {
    pub fn start(&mut self, run: u64, step: u64) {
        self.entries.entry((run, step)).or_default();
    }
    pub fn update(
        &mut self,
        run: u64,
        step: u64,
        usage: &TokenUsage,
        finished: bool,
        complete: bool,
    ) {
        let entry = self.entries.entry((run, step)).or_default();
        entry.usage.merge(usage);
        entry.finished |= finished;
        entry.complete |= complete;
    }
    pub fn last(&self, run: u64, step: u64) -> TokenUsage {
        self.entries
            .get(&(run, step))
            .map(|e| e.usage.clone())
            .unwrap_or_default()
    }
    pub fn summary(&self, run: Option<u64>) -> Summary {
        let mut s = Summary::default();
        for ((id, _), e) in &self.entries {
            if run.is_some_and(|r| r != *id) {
                continue;
            }
            s.requests += 1;
            s.reported += usize::from(e.usage.reported());
            s.finished += usize::from(e.finished);
            s.complete += usize::from(e.complete);
            macro_rules! add {
                ($field:ident,$index:expr) => {
                    if let Some(value) = e.usage.$field {
                        s.known.$field = Some(s.known.$field.unwrap_or(0).saturating_add(value));
                        if e.complete {
                            s.coverage[$index] += 1;
                        }
                    }
                };
            }
            add!(input, 0);
            add!(output, 1);
            add!(reasoning, 2);
            add!(cached, 3);
            add!(total, 4);
        }
        s
    }
}
impl Summary {
    fn value(&self, value: Option<u64>, index: usize) -> String {
        value.map_or("未知".into(), |n| {
            if self.coverage[index] < self.requests {
                format!("≥{n}")
            } else {
                n.to_string()
            }
        })
    }
    pub fn brief(&self) -> String {
        format!(
            "入{} 出{} · usage {}/{}",
            self.value(self.known.input, 0),
            self.value(self.known.output, 1),
            self.reported,
            self.requests
        )
    }
    pub fn line(&self) -> String {
        let f = |v: Option<u64>, index: usize| {
            v.map_or("未知".into(), |n| {
                if self.coverage[index] < self.requests {
                    format!("≥{n}")
                } else {
                    n.to_string()
                }
            })
        };
        format!(
            "入 {} 出 {} 思考 {} 缓存 {} 总 {} · usage {}/{}次",
            f(self.known.input, 0),
            f(self.known.output, 1),
            f(self.known.reasoning, 2),
            f(self.known.cached, 3),
            f(self.known.total, 4),
            self.reported,
            self.requests
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn repeated_snapshots_replace_and_missing_fields_stay_unknown() {
        let usage = TokenUsage::parse(
            &json!({"prompt_tokens":100,"completion_tokens":20,"total_tokens":120,"completion_tokens_details":{"reasoning_tokens":5},"prompt_tokens_details":{"cached_tokens":40}}),
        );
        let mut ledger = Ledger::default();
        ledger.start(1, 1);
        ledger.update(1, 1, &usage, false, false);
        ledger.update(1, 1, &usage, true, true);
        assert_eq!(ledger.summary(None).known.input, Some(100));
        assert_eq!(ledger.summary(None).known.total, Some(120)); // Reasoning/cache are subsets, not added again.
        ledger.start(1, 2);
        assert!(ledger.summary(None).line().contains("≥100"));
        assert_eq!(ledger.last(1, 2).input, None);
        assert!(ledger.summary(Some(2)).line().contains("未知"));
    }
    #[test]
    fn zero_usage_is_real_and_alternative_names_are_supported() {
        let usage =
            TokenUsage::parse(&json!({"input_tokens":0,"output_tokens":0,"total_tokens":0}));
        assert!(usage.reported());
        assert_eq!(usage.input, Some(0));
        assert_eq!(usage.reasoning, None);
    }
}
