use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use reqwest::Url;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Provider {
    Maas,
    Mimo,
}

/// 向内部模型发送一次 Prompt，并立即打印流式回复。
#[derive(Parser, Clone)]
#[command(version, about)]
pub struct Config {
    /// 模型服务提供方
    #[arg(long, env = "R_AGENT_PROVIDER", value_enum, default_value = "maas")]
    pub provider: Provider,
    /// MiMo 凭据，与内部 MaaS 密钥分离
    #[arg(long, env = "MIMO_API_KEY", hide_env_values = true)]
    pub mimo_api_key: Option<String>,

    /// OpenAI 兼容 API 根地址，如 http://host:port/v1；也接受完整 completions 地址
    #[arg(
        long,
        env = "MASS_BASE_URL",
        default_value = "http://i-nhi.zhejianglab.org/maas/v1"
    )]
    pub base_url: String,
    /// 备用模型 ID，按优先级排列；可重复传入或用逗号分隔
    #[arg(long, env = "MASS_FALLBACK_MODELS", value_delimiter = ',')]
    pub fallback_models: Vec<String>,
    #[arg(skip)]
    pub pool: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<crate::pool::ModelPool>>>,
    /// 服务实际部署的 model ID
    #[arg(long, env = "MASS_MODEL", default_value = "DeepSeek-V4-Flash")]
    pub model: String,
    /// 可选 Bearer 密钥（建议使用环境变量）
    #[arg(long, env = "MASS_API_KEY", hide_env_values = true)]
    pub api_key: Option<String>,
    /// 将 reasoning_content 实时显示在标准错误中
    #[arg(long)]
    pub show_reasoning: bool,
    /// 建连超时（秒）
    #[arg(long, default_value = "10", value_parser = clap::value_parser!(u64).range(1..))]
    pub connect_timeout: u64,
    /// 等待响应头或相邻数据块的最长间隔（秒），每次收到数据后重置
    #[arg(long, default_value = "120", value_parser = clap::value_parser!(u64).range(1..))]
    pub idle_timeout: u64,
    /// JSONL 调试文件（默认只记录元数据，不记录正文）
    #[arg(long)]
    pub trace_file: Option<std::path::PathBuf>,
    /// 在 trace 中额外记录对话、模型输出和工具内容，仅排查时开启
    #[arg(long, requires = "trace_file")]
    pub trace_content: bool,
    #[arg(skip)]
    pub trace: Option<crate::trace::Trace>,
    /// 离线回放详细 trace 中的一次响应（不联网、不执行工具）
    #[arg(long, conflicts_with_all=["prompt", "trace_file"])]
    pub replay: Option<std::path::PathBuf>,
    /// 指定回放 request_id；默认选择 trace 中最后一次模型请求
    #[arg(long, requires = "replay")]
    pub replay_request: Option<String>,
    /// Agent 工作目录；写操作仅限该目录
    #[arg(long, default_value = ".")]
    pub workspace: std::path::PathBuf,
    /// 额外允许读取的目录（可重复指定）
    #[arg(long)]
    pub read_root: Vec<std::path::PathBuf>,
    /// HTTP 可访问的域名/IP 白名单，支持 *.example.org；始终仍需逐次审批
    #[arg(
        long,
        env = "MASS_HTTP_ALLOW_HOST",
        value_delimiter = ',',
        default_value = "*.zhejianglab.org,zhejianglab.org"
    )]
    pub http_allow_host: Vec<String>,
    /// 单次模型生成 token 预算（包含推理模型的思考，避免服务端默认预算过小）
    #[arg(long, default_value = "8192", value_parser = clap::value_parser!(u64).range(256..=65536))]
    pub max_tokens: u64,
    /// 已确认的当前模型上下文 token 上限，仅用于展示；未知时不估计
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub context_window_tokens: Option<u64>,
    /// 禁止请求 SSE usage 元数据（仅用于不兼容 stream_options 的服务）
    #[arg(long)]
    pub no_stream_usage: bool,
    /// 每轮最多模型决策次数（包括格式修正）
    #[arg(long, default_value = "32", value_parser = clap::value_parser!(u64).range(1..=128))]
    pub max_steps: u64,
    /// 每轮 Agent 总时间上限（含等待审批）
    #[arg(long, default_value = "600", value_parser = clap::value_parser!(u64).range(1..))]
    pub run_timeout: u64,
    /// Prompt；包含空格时请加引号
    pub prompt: Option<String>,
}

impl Config {
    pub fn initialize(&mut self, matches: &clap::ArgMatches) {
        if self.provider == Provider::Mimo {
            use clap::parser::ValueSource;
            if matches.value_source("base_url") != Some(ValueSource::CommandLine) {
                self.base_url = std::env::var("MIMO_BASE_URL")
                    .unwrap_or_else(|_| "https://api.xiaomimimo.com/v1".into());
            }
            if matches.value_source("model") != Some(ValueSource::CommandLine) {
                self.model = std::env::var("MIMO_MODEL").unwrap_or_else(|_| "mimo-v2.6-pro".into());
            }
            if matches.value_source("api_key") != Some(ValueSource::CommandLine) {
                self.api_key = self.mimo_api_key.clone();
            }
            if matches.value_source("fallback_models") != Some(ValueSource::CommandLine) {
                self.fallback_models = std::env::var("MIMO_FALLBACK_MODELS")
                    .ok()
                    .map(|s| s.split(',').map(str::to_owned).collect())
                    .unwrap_or_default();
            }
        }
    }

    pub fn authenticate(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.api_key {
            Some(key) if self.provider == Provider::Mimo => request.header("api-key", key),
            Some(key) => request.bearer_auth(key),
            None => request,
        }
    }

    pub fn endpoint(&self) -> Result<Url> {
        if self.model.trim().is_empty() || self.prompt.as_ref().is_some_and(|p| p.trim().is_empty())
        {
            bail!("model 和 Prompt 不能为空");
        }
        Self::completion_endpoint(&self.base_url)
    }

    pub fn models_in_priority(&self) -> Result<Vec<String>> {
        if self.model.trim().is_empty() {
            bail!("model 不能为空");
        }
        let mut models = vec![self.model.clone()];
        for model in &self.fallback_models {
            if model.trim().is_empty() {
                bail!("备用模型不能为空");
            }
            if !models.contains(model) {
                models.push(model.clone());
            }
        }
        Ok(models)
    }

    pub fn model_pool(&self) -> Result<std::sync::Arc<crate::pool::ModelPool>> {
        if let Some(pool) = self.pool.get() {
            return Ok(pool.clone());
        }
        let pool = std::sync::Arc::new(crate::pool::ModelPool::new(self)?);
        let _ = self.pool.set(pool);
        Ok(self.pool.get().unwrap().clone())
    }

    fn completion_endpoint(base: &str) -> Result<Url> {
        let mut url = Url::parse(base).context("API 地址无效")?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            bail!("API 地址必须是 http 或 https URL");
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!("API 地址不能包含用户信息、查询参数或 fragment；密钥请使用 MASS_API_KEY");
        }
        let path = url.path().trim_end_matches('/');
        let path = if path.ends_with("/chat/completions") {
            path.to_owned()
        } else {
            format!("{path}/chat/completions")
        };
        url.set_path(&path);
        Ok(url)
    }

    pub fn models_endpoint(&self) -> Result<Url> {
        let mut url = self.endpoint()?;
        let path = url.path().trim_end_matches("/chat/completions");
        url.set_path(&format!("{path}/models"));
        Ok(url)
    }

    pub fn idle_duration(&self) -> Duration {
        Duration::from_secs(self.idle_timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_url_supports_base_and_full_completion_url() {
        for base in [
            "http://localhost/maas/v1",
            "http://localhost/maas/v1/chat/completions/",
        ] {
            let config = Config::parse_from(["r-agent", "--base-url", base]);
            assert!(config.prompt.is_none());
            assert_eq!(
                config.endpoint().unwrap().as_str(),
                "http://localhost/maas/v1/chat/completions"
            );
            assert_eq!(
                config.models_endpoint().unwrap().as_str(),
                "http://localhost/maas/v1/models"
            );
        }
    }
}
