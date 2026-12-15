use anyhow::{bail, Context, Result};
use clap::{Parser, ValueEnum};
use reqwest::Url;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Provider {
    Maas,
    Mimo,
    /// 官方 api.deepseek.com；必须显式命名为 deepseek
    ///（clap 默认把 DeepSeek kebab-case 成 deep-seek，会破坏 CLI 与测试）
    #[value(name = "deepseek")]
    DeepSeek,
}

impl Provider {
    /// 选择器前缀与提示文案使用的提供方名称
    pub fn label(self) -> &'static str {
        match self {
            Provider::Maas => "MaaS",
            Provider::Mimo => "MiMo",
            Provider::DeepSeek => "DeepSeek",
        }
    }
}

/// 向内部模型发送一次 Prompt，并立即打印流式回复。
#[derive(Parser, Clone)]
#[command(name = "R", version, about)]
pub struct Config {
    #[command(subcommand)]
    pub command: Option<crate::diagnose::Command>,
    /// 模型服务提供方
    #[arg(long, env = "R_AGENT_PROVIDER", value_enum, default_value = "maas")]
    pub provider: Provider,
    /// MiMo 凭据，与内部 MaaS 密钥分离
    #[arg(long, env = "MIMO_API_KEY", hide_env_values = true)]
    pub mimo_api_key: Option<String>,
    /// DeepSeek 凭据，与内部 MaaS/MiMo 密钥分离
    #[arg(long, env = "DEEPSEEK_API_KEY", hide_env_values = true)]
    pub deepseek_api_key: Option<String>,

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
    pub discover_fallbacks: bool,
    #[arg(skip)]
    pub pool: std::sync::Arc<std::sync::OnceLock<std::sync::Arc<crate::pool::ModelPool>>>,
    /// 服务实际部署的 model ID
    #[arg(long, env = "MASS_MODEL", default_value = "auto")]
    pub model: String,
    /// 可选 Bearer 密钥（建议使用环境变量）
    #[arg(long, env = "MASS_API_KEY", hide_env_values = true)]
    pub api_key: Option<String>,
    #[arg(skip)]
    pub autopilot: bool,
    #[arg(skip)]
    pub node_checks: Vec<crate::verification::Check>,
    #[arg(skip)]
    pub node_outputs: std::collections::BTreeMap<String, crate::node_state::Output>,
    #[arg(skip)]
    pub review: Option<crate::review::Contract>,
    /// Frozen user-owned per-node acceptance rules; loaded before model execution.
    #[arg(long, value_name = "JSON")]
    pub acceptance_file: Option<std::path::PathBuf>,
    #[arg(skip)]
    pub required_node_checks: std::sync::Arc<std::collections::BTreeMap<String, Vec<crate::verification::Check>>>,
    /// Generated node input cannot grant filesystem permissions.
    #[arg(skip)]
    pub derived_input: bool,
    #[arg(skip)]
    pub auto_approve_tools: bool,
    /// 将 reasoning_content 实时显示在标准错误中
    #[arg(long)]
    pub show_reasoning: bool,
    #[arg(skip)]
    pub json_response: bool,
    /// 建连超时（秒）
    #[arg(long, default_value = "10", value_parser = clap::value_parser!(u64).range(1..))]
    pub connect_timeout: u64,
    /// 等待响应头或相邻数据块的最长间隔（秒），每次收到数据后重置
    #[arg(long, default_value = "120", value_parser = clap::value_parser!(u64).range(1..))]
    pub idle_timeout: u64,
    /// 单次生成总时限；持续有效输出仍受此硬上限约束（秒）
    #[arg(long, default_value = "120", value_parser = clap::value_parser!(u64).range(1..=3600))]
    pub generation_timeout: u64,
    /// 等待首个思考/正文或相邻有效内容的最长间隔（秒）
    #[arg(long, default_value = "120", value_parser = clap::value_parser!(u64).range(1..))]
    pub generation_idle_timeout: u64,
    /// JSONL trace 文件；未指定时默认使用工作区 r-agent-trace.jsonl
    #[arg(long)]
    pub trace_file: Option<std::path::PathBuf>,
    /// 离线生成执行摘要（Markdown），不调用模型或执行工具
    #[arg(long, conflicts_with_all=["prompt","replay","perf"])]
    pub trace_summary: Option<std::path::PathBuf>,
    /// 以结构化 JSON 输出执行摘要
    #[arg(long, requires="trace_summary")]
    pub trace_summary_json: bool,
    /// 将现有 JSONL trace 转为 Perfetto 可打开的 Chrome Trace JSON
    #[arg(long, num_args = 2, value_names = ["原文件", "目标文件"], conflicts_with = "prompt")]
    pub perf: Option<Vec<std::path::PathBuf>>,
    /// 兼容旧命令；现在默认记录完整内容
    #[arg(long)]
    pub trace_content: bool,
    #[arg(skip)]
    pub trace: Option<crate::trace::Trace>,
    #[arg(skip)]
    pub trace_execution: serde_json::Value,
    /// 离线回放详细 trace 中的一次响应（不联网、不执行工具）
    #[arg(long, conflicts_with_all=["prompt", "trace_file"])]
    pub replay: Option<std::path::PathBuf>,
    /// 指定回放 request_id；默认选择 trace 中最后一次模型请求
    #[arg(long, requires = "replay")]
    pub replay_request: Option<String>,
    /// 查看持久化工具操作状态并退出
    #[arg(long)]
    pub operations: bool,
    /// 列出已记录的文件写入、撤销状态和操作 ID
    #[arg(long)]
    pub changes: bool,
    /// 对账一个结果未知的 write_file 操作
    #[arg(long)]
    pub reconcile_operation: Option<String>,
    /// 人工确认操作结果：ID: succeeded 或 not_applied
    #[arg(long, num_args = 2, value_names = ["ID", "STATE"])]
    pub resolve_operation: Vec<String>,
    /// 补偿已成功的 write_file 操作（恢复原文件内容）
    #[arg(long)]
    #[arg(visible_alias = "undo")]
    pub compensate_operation: Option<String>,
    /// Agent 工作目录；写操作仅限该目录
    #[arg(long, default_value = ".")]
    pub workspace: std::path::PathBuf,
    /// MCP 配置文件，默认使用用户配置目录下的 r-agent/mcp.json
    #[arg(long, env = "R_AGENT_MCP_CONFIG", value_name = "FILE")]
    pub mcp_config: Option<std::path::PathBuf>,
    /// 连接已配置的 MCP 服务，列出工具后退出
    #[arg(long, conflicts_with = "prompt")]
    pub mcp_tools: bool,
    /// 续接当前工作区最近一次会话
    #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
    pub continue_session: bool,
    /// 恢复指定会话；省略 ID 时从列表选择
    #[arg(short = 'r', long, num_args = 0..=1, value_name = "SESSION_ID", conflicts_with = "continue_session")]
    pub resume: Option<Option<String>>,
    /// 列出当前工作区的会话
    #[arg(long)]
    pub sessions: bool,
    /// 列出当前工作区可用的 Agent Skills
    #[arg(long)]
    pub skills: bool,
    /// 从本地目录或 GitHub 仓库安装一个 SKILL.md 技能
    #[arg(long, value_name = "SOURCE")]
    pub install_skill: Option<String>,
    /// 将技能安装到 ~/.agents/skills（默认安装到工作区）
    #[arg(long, requires = "install_skill")]
    pub global_skill: bool,
    /// 本次任务使用指定技能
    #[arg(long, value_name = "NAME")]
    pub skill: Option<String>,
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
    /// SearXNG 实例根地址；设置后启用自动执行的 web_search 工具
    #[arg(long, env = "MASS_WEB_SEARCH_URL")]
    pub web_search: Option<String>,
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
    #[arg(long, default_value = "128", value_parser = clap::value_parser!(u64).range(1..=128))]
    pub max_steps: u64,
    /// 连续无进展的超时秒数（含等待模型、工具和人工审批）
    #[arg(long, default_value = "1800", value_parser = clap::value_parser!(u64).range(1..))]
    pub run_timeout: u64,
    /// Absolute task deadline, shared across workflow nodes (seconds).
    #[arg(long, default_value = "21600", value_parser = clap::value_parser!(u64).range(1..=86400))]
    pub task_timeout: u64,
    /// Server-reported token threshold; stops subsequent requests.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub max_total_tokens: Option<u64>,
    #[arg(skip)]
    pub budget: std::sync::Arc<crate::budget::Budget>,
    /// Prompt；包含空格时请加引号
    pub prompt: Option<String>,
}

impl Config {
    pub fn load_acceptance_policy(&mut self) -> Result<()> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Policy {
            #[serde(default)]
            nodes: std::collections::BTreeMap<String, Vec<crate::verification::Check>>,
            #[serde(default)]
            task: Vec<crate::verification::Check>,
        }
        if let Some(path) = &self.acceptance_file {
            use std::{io::Read, os::unix::fs::OpenOptionsExt};
            let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
            if !file.metadata()?.is_file() { bail!("用户验收规则必须是普通 JSON 文件"); }
            let mut bytes = Vec::new(); file.take(65537).read_to_end(&mut bytes)?;
            if bytes.len() > 65536 { bail!("用户验收规则不能超过 64 KiB"); }
            let policy: Policy = serde_json::from_slice(&bytes)?;
            if (policy.nodes.is_empty() && policy.task.is_empty()) || policy.nodes.len() > 20 {
                bail!("验收规则须包含非空 task 或 1-20 个 nodes");
            }
            if policy.task.len() > 16 { bail!("普通任务最多支持 16 项验收规则"); }
            for check in &policy.task { check.validate()?; }
            self.node_checks = policy.task;
            for checks in policy.nodes.values() {
                if checks.is_empty() || checks.len() > 16 { bail!("每个用户节点必须有 1-16 项验收规则"); }
                for check in checks { check.validate()?; }
            }
            self.required_node_checks = std::sync::Arc::new(policy.nodes);
        }
        Ok(())
    }
    pub fn initialize(&mut self, matches: &clap::ArgMatches) {
        use clap::parser::ValueSource;
        if self.provider == Provider::Maas {
            self.discover_fallbacks = matches.value_source("fallback_models").is_none();
        } else if self.provider == Provider::Mimo {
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
        } else if self.provider == Provider::DeepSeek {
            // 固定官方端点，不提供 DEEPSEEK_BASE_URL；--base-url 仍可指向测试 mock。
            // 非命令行来源一律覆盖，阻断 MASS_*/MIMO_* 泄漏。
            if matches.value_source("base_url") != Some(ValueSource::CommandLine) {
                self.base_url = "https://api.deepseek.com".into();
            }
            if matches.value_source("model") != Some(ValueSource::CommandLine) {
                self.model = "deepseek-chat".into();
            }
            if matches.value_source("api_key") != Some(ValueSource::CommandLine) {
                self.api_key = self.deepseek_api_key.clone();
            }
            if matches.value_source("fallback_models") != Some(ValueSource::CommandLine) {
                self.fallback_models.clear();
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
    use clap::{CommandFactory, FromArgMatches};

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

    #[test]
    fn provider_cli_token_is_deepseek() {
        // 钉死 CLI token：DeepSeek 变体必须能被 --provider deepseek 识别，
        // 且 kebab-case 产物 deep-seek 不得泄漏（会直接终止测试进程）。
        for token in ["maas", "mimo", "deepseek"] {
            assert!(
                Config::command()
                    .try_get_matches_from(["r-agent", "--provider", token])
                    .is_ok(),
                "--provider {token} 必须可解析"
            );
        }
        assert!(Config::command()
            .try_get_matches_from(["r-agent", "--provider", "deep-seek"])
            .is_err());
    }

    #[test]
    fn deepseek_initialize_applies_official_defaults_and_isolates_mass_env() {
        // 即使测试进程环境里存在 MASS_BASE_URL/MASS_MODEL/MASS_FALLBACK_MODELS，
        // 非命令行来源也会被官方默认覆盖——此断言即环境隔离本身。
        let matches = Config::command()
            .try_get_matches_from(["r-agent", "--provider", "deepseek"])
            .unwrap();
        let mut config = Config::from_arg_matches(&matches).unwrap();
        config.initialize(&matches);
        assert_eq!(config.base_url, "https://api.deepseek.com");
        assert_eq!(config.model, "deepseek-chat");
        assert!(config.fallback_models.is_empty());
        assert_eq!(config.api_key, config.deepseek_api_key);
    }

    #[test]
    fn maas_discovers_defaults_and_preserves_explicit_fallbacks() {
        let matches = Config::command().try_get_matches_from(["r-agent"]).unwrap();
        let mut config = Config::from_arg_matches(&matches).unwrap();
        config.initialize(&matches);
        if matches.value_source("fallback_models").is_none() {
            assert_eq!(config.models_in_priority().unwrap(), ["auto"]);
        }

        let matches = Config::command().try_get_matches_from(["r-agent", "--fallback-models", "GLM-5.3,Kimi-K3"]).unwrap();
        let mut config = Config::from_arg_matches(&matches).unwrap();
        config.initialize(&matches);
        assert_eq!(config.models_in_priority().unwrap(), ["auto", "GLM-5.3", "Kimi-K3"]);
    }

    #[test]
    fn deepseek_cli_overrides_win() {
        let matches = Config::command()
            .try_get_matches_from([
                "r-agent",
                "--provider",
                "deepseek",
                "--base-url",
                "http://127.0.0.1:9/v1",
                "--model",
                "deepseek-reasoner",
                "--fallback-models",
                "deepseek-chat",
            ])
            .unwrap();
        let mut config = Config::from_arg_matches(&matches).unwrap();
        config.initialize(&matches);
        assert_eq!(config.base_url, "http://127.0.0.1:9/v1");
        assert_eq!(config.model, "deepseek-reasoner");
        assert_eq!(config.fallback_models, vec!["deepseek-chat".to_owned()]);
    }

    #[test]
    fn deepseek_api_key_maps_into_api_key() {
        let matches = Config::command()
            .try_get_matches_from([
                "r-agent",
                "--provider",
                "deepseek",
                "--deepseek-api-key",
                "ds-test",
            ])
            .unwrap();
        let mut config = Config::from_arg_matches(&matches).unwrap();
        config.initialize(&matches);
        assert_eq!(config.api_key.as_deref(), Some("ds-test"));
    }

    #[test]
    fn deepseek_auth_uses_bearer_and_mimo_stays_api_key_header() {
        let auth_headers = |args: &[&str]| {
            let matches = Config::command().try_get_matches_from(args).unwrap();
            let mut config = Config::from_arg_matches(&matches).unwrap();
            config.initialize(&matches);
            let request = config
                .authenticate(reqwest::Client::new().get("http://localhost/"))
                .build()
                .unwrap();
            let header = |name: &str| {
                request
                    .headers()
                    .get(name)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned)
            };
            (header("authorization"), header("api-key"))
        };
        let (authorization, api_key) = auth_headers(&[
            "r-agent",
            "--provider",
            "deepseek",
            "--deepseek-api-key",
            "ds-test",
        ]);
        assert_eq!(authorization.as_deref(), Some("Bearer ds-test"));
        assert!(api_key.is_none());
        let (authorization, api_key) = auth_headers(&[
            "r-agent",
            "--provider",
            "mimo",
            "--mimo-api-key",
            "mimo-test",
        ]);
        assert_eq!(api_key.as_deref(), Some("mimo-test"));
        assert!(authorization.is_none());
    }
}
