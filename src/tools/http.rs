//! HTTP 目标校验（白名单/凭据/DNS 钉扎）与宿主网络 GET 执行。
use super::OUTPUT_LIMIT;
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

pub(super) fn basic_http_url(raw: &str) -> Result<reqwest::Url> {
    if raw.len() > 8192 {
        bail!("URL 过长");
    }
    let mut url = reqwest::Url::parse(raw)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("只允许无用户凭据的 HTTP(S) URL");
    }
    if url.host_str() == Some("localhost") {
        url.set_host(Some("127.0.0.1"))?;
    }
    url.set_fragment(None);
    Ok(url)
}
pub(super) fn validate_host_pattern(pattern: &str) -> Result<()> {
    if pattern.parse::<std::net::IpAddr>().is_ok() {
        return Ok(());
    }
    let domain = pattern.strip_prefix("*.").unwrap_or(pattern);
    if domain.is_empty()
        || domain.contains(['/', ':', '@', '?', '#', '*'])
        || domain.starts_with('.')
        || domain.ends_with('.')
        || !domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    {
        bail!("HTTP 白名单必须为准确域名/IP或 *.域名：{pattern}");
    }
    Ok(())
}
pub(super) fn allowed_http_url(raw: &str, hosts: &[String]) -> Result<reqwest::Url> {
    let url = basic_http_url(raw)?;
    let host = url.host_str().unwrap().trim_matches(['[', ']']);
    let loopback = host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    let allowed = loopback
        || hosts.iter().any(|pattern| {
            let pattern = pattern.to_ascii_lowercase();
            if let Some(suffix) = pattern.strip_prefix("*.") {
                host.ends_with(&format!(".{suffix}")) && host.len() > suffix.len() + 1
            } else {
                host == pattern
                    || host
                        .parse::<std::net::IpAddr>()
                        .ok()
                        .zip(pattern.parse::<std::net::IpAddr>().ok())
                        .is_some_and(|(a, b)| a == b)
            }
        });
    if !allowed {
        bail!("HTTP 目标 {host} 不在白名单。允许回环地址与配置的域名；其他目标请用 --http-allow-host 明确配置。不能根据域名推断它是公网或内网。此域名限制仅适用于 http_get；Shell 仍按独立网络策略、沙箱和用户授权处理，不代表已尝试 Shell 命令或其已失败");
    }
    Ok(url)
}

pub(super) fn safe_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            !ip.is_unspecified() && !ip.is_multicast() && !ip.is_broadcast() && !ip.is_link_local()
        }
        std::net::IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                safe_ip(v4.into())
            } else {
                !ip.is_unspecified() && !ip.is_multicast() && ip.segments()[0] & 0xffc0 != 0xfe80
            }
        }
    }
}

pub(super) async fn http_get(
    url: reqwest::Url,
    addresses: Vec<std::net::SocketAddr>,
    allowed_hosts: &[String],
) -> Result<Value> {
    http_get_limited(url, addresses, allowed_hosts, OUTPUT_LIMIT).await
}

pub(super) async fn http_get_limited(
    url: reqwest::Url,
    addresses: Vec<std::net::SocketAddr>,
    allowed_hosts: &[String],
    body_limit: usize,
) -> Result<Value> {
    use futures_util::StreamExt;
    if addresses.is_empty() {
        bail!("HTTP 操作未完成 DNS 预检，拒绝执行");
    }
    let host = url.host_str().context("HTTP 缺少主机名")?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .resolve_to_addrs(host, &addresses)
        .connect_timeout(std::time::Duration::from_secs(3))
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let response = client.get(url.clone()).send().await.with_context(|| {
        format!(
            "GET {}://{}:{} 失败（宿主网络、无代理；未自动切换 HTTP/HTTPS）",
            url.scheme(),
            host,
            url.port_or_known_default().unwrap_or(0)
        )
    })?;
    let status = response.status().as_u16();
    let remote = response.remote_addr();
    if remote.is_some_and(|address| !addresses.contains(&address)) {
        bail!("HTTP 实际连接地址与审批时的 DNS/IP 不一致，拒绝处理响应");
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let location = response
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let redirect = location.as_ref().and_then(|value| url.join(value).ok());
    let redirect_allowed = redirect
        .as_ref()
        .is_some_and(|u| allowed_http_url(u.as_str(), allowed_hosts).is_ok());
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let remaining = body_limit.saturating_sub(bytes.len());
        bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if chunk.len() >= remaining {
            truncated = true;
            break;
        }
    }
    let body = String::from_utf8_lossy(&bytes).into_owned();
    let mut scripts = Vec::new();
    if content_type.contains("html") {
        static SCRIPT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r#"(?i)<script\b[^>]*\bsrc\s*=\s*["']([^"']+)["']"#).unwrap()
        });
        for captures in SCRIPT.captures_iter(&body).take(16) {
            if let Ok(script) = url.join(&captures[1]) {
                scripts.push(json!({"url":script.as_str(),"allowed":allowed_http_url(script.as_str(),allowed_hosts).is_ok()}));
            }
        }
    }
    Ok(
        json!({"url":url.as_str(),"status":status,"content_type":content_type,"body":body,"truncated":truncated,"remote_addr":remote.map(|a|a.to_string()),"resolved_addresses":addresses.iter().map(|a|a.to_string()).collect::<Vec<_>>(),"location":location,"redirect_url":redirect.map(|u|u.to_string()),"redirect_allowed":redirect_allowed,"redirect_followed":false,"script_urls":scripts}),
    )
}
