use anyhow::{bail, Context, Result};
use clap::Parser;
use reqwest::Url;
use std::time::Duration;

/// 向内部模型发送一次 Prompt，并立即打印流式回复。
#[derive(Parser)]
#[command(version, about)]
pub struct Config {
    /// OpenAI 兼容 API 根地址，如 http://host:port/v1；也接受完整 completions 地址
    #[arg(
        long,
        env = "MASS_BASE_URL",
        default_value = "http://i-nhi.zhejianglab.org/maas/v1"
    )]
    pub base_url: String,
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
    /// Prompt；包含空格时请加引号
    pub prompt: String,
}

impl Config {
    pub fn endpoint(&self) -> Result<Url> {
        if self.model.trim().is_empty() || self.prompt.trim().is_empty() {
            bail!("model 和 Prompt 不能为空");
        }
        let mut url = Url::parse(&self.base_url).context("API 地址无效")?;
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
        if !path.ends_with("/chat/completions") {
            url.set_path(&format!("{path}/chat/completions"));
        }
        Ok(url)
    }

    pub fn idle_duration(&self) -> Duration {
        Duration::from_secs(self.idle_timeout)
    }
}
