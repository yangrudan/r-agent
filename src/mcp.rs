//! MCP tool discovery and calls over newline-delimited JSON-RPC stdio.
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::timeout,
};

const VERSION: &str = "2025-06-18";
const FRAME_LIMIT: usize = 1024 * 1024;
const CATALOG_LIMIT: usize = 48 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConfigFile {
    mcp_servers: BTreeMap<String, ServerConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerConfig {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    server: String,
    tool: String,
    arguments: Map<String, Value>,
}

impl Call {
    pub fn target(&self) -> String {
        format!("{} / {}", self.server, self.tool)
    }
}

#[derive(Clone, Default)]
pub struct Client {
    servers: BTreeMap<String, Arc<Mutex<Option<Connection>>>>,
    catalog: BTreeMap<String, BTreeMap<String, Value>>,
}

impl Client {
    pub async fn discover(path: &Path, workspace: &Path) -> Result<(Self, Vec<String>)> {
        let config: ConfigFile = serde_json::from_slice(
            &std::fs::read(path).with_context(|| format!("读取 MCP 配置 {}", path.display()))?,
        )
        .context("MCP 配置无效")?;
        if config.mcp_servers.len() > 8 {
            bail!("每次最多配置 8 个 MCP 服务");
        }
        for name in config.mcp_servers.keys() {
            if name.is_empty()
                || name.len() > 64
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            {
                bail!("MCP 服务名只允许字母、数字、下划线和连字符");
            }
        }
        let mut client = Self::default();
        let mut failures = Vec::new();
        for (name, config) in config.mcp_servers {
            let result = timeout(Duration::from_secs(8), async {
                let mut connection = Connection::spawn(config, workspace)?;
                let tools = connection.discover().await?;
                Ok::<_, anyhow::Error>((connection, tools))
            })
            .await;
            match result {
                Ok(Ok((connection, tools))) if !tools.is_empty() => {
                    client.catalog.insert(name.clone(), tools);
                    if client
                        .catalog_json()
                        .is_some_and(|catalog| catalog.len() > CATALOG_LIMIT)
                    {
                        client.catalog.remove(&name);
                        failures.push(format!("MCP {name}：工具目录超出大小限制"));
                    } else {
                        client
                            .servers
                            .insert(name, Arc::new(Mutex::new(Some(connection))));
                    }
                }
                Ok(Ok(_)) => {}
                Ok(Err(error)) => failures.push(format!("MCP {name}：{error}")),
                Err(_) => failures.push(format!("MCP {name}：发现工具超时")),
            }
        }
        Ok((client, failures))
    }

    pub fn catalog_json(&self) -> Option<String> {
        (!self.catalog.is_empty()).then(|| json!(self.catalog).to_string())
    }

    pub fn validate(&self, call: &Call) -> Result<()> {
        if !self
            .catalog
            .get(&call.server)
            .is_some_and(|tools| tools.contains_key(&call.tool))
        {
            bail!("未发现指定的 MCP 服务或工具");
        }
        if serde_json::to_vec(&call.arguments)?.len() > crate::tools::OUTPUT_LIMIT {
            bail!("MCP 调用参数超出 32 KiB");
        }
        Ok(())
    }

    pub async fn call(&self, call: Call) -> Result<Value> {
        self.validate(&call)?;
        let mut slot = self.servers[&call.server].lock().await;
        // If the caller cancels or the transport fails, drop the process and
        // never replay a request whose outcome may be unknown.
        let mut connection = slot.take().context("MCP 连接已中断；请在新一轮重新连接")?;
        let result = timeout(
            Duration::from_secs(60),
            connection.request(
                "tools/call",
                json!({"name": call.tool, "arguments": call.arguments}),
            ),
        )
        .await
        .context("MCP 调用超时，结果待核实")??;
        *slot = Some(connection);
        if !result.is_object() {
            bail!("MCP 工具返回格式无效");
        }
        if serde_json::to_vec(&result)?.len() > crate::tools::OUTPUT_LIMIT {
            bail!("MCP 已返回，但结果超过 32 KiB，需核实实际执行结果");
        }
        if result["isError"] == true {
            bail!("MCP 工具报告错误：{result}");
        }
        Ok(result)
    }
}

struct Connection {
    _child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl Connection {
    fn spawn(config: ServerConfig, workspace: &Path) -> Result<Self> {
        let mut command = Command::new(config.command);
        command
            .args(config.args)
            .current_dir(workspace)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for key in [
            "PATH",
            "HOME",
            "LANG",
            "LC_ALL",
            "TMPDIR",
            "SystemRoot",
            "USERPROFILE",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command.envs(config.env);
        let mut child = command.spawn().context("启动 stdio 服务失败")?;
        let input = child.stdin.take().context("MCP 缺少 stdin")?;
        let output = BufReader::new(child.stdout.take().context("MCP 缺少 stdout")?);
        Ok(Self {
            _child: child,
            input,
            output,
            next_id: 0,
        })
    }

    async fn send(&mut self, message: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&message)?;
        bytes.push(b'\n');
        self.input
            .write_all(&bytes)
            .await
            .context("发送 MCP 消息失败")?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let mut line = Vec::new();
            loop {
                let available = self.output.fill_buf().await?;
                if available.is_empty() {
                    bail!("MCP 服务关闭连接");
                }
                let end = available.iter().position(|&b| b == b'\n');
                let take = end.map_or(available.len(), |end| end + 1);
                if line.len() + take > FRAME_LIMIT {
                    bail!("MCP 消息超过 1 MiB");
                }
                line.extend_from_slice(&available[..take]);
                self.output.consume(take);
                if end.is_some() {
                    break;
                }
            }
            let message: Value =
                serde_json::from_slice(&line).context("MCP stdout 不是 JSON-RPC 消息")?;
            if message["jsonrpc"] != "2.0" {
                bail!("MCP 消息缺少 JSON-RPC 2.0 版本");
            }
            if let Some(method) = message["method"].as_str() {
                if let Some(request_id) = message.get("id") {
                    let response = if method == "ping" {
                        json!({"jsonrpc":"2.0","id":request_id,"result":{}})
                    } else {
                        json!({"jsonrpc":"2.0","id":request_id,"error":{"code":-32601,"message":"Method not supported"}})
                    };
                    self.send(response).await?;
                }
                continue;
            }
            if message["id"] != id {
                bail!("MCP 响应 ID 与请求不匹配");
            }
            if let Some(error) = message.get("error") {
                bail!("MCP JSON-RPC 错误（代码 {}）", error["code"]);
            }
            return message
                .get("result")
                .cloned()
                .context("MCP 响应缺少 result");
        }
    }

    async fn discover(&mut self) -> Result<BTreeMap<String, Value>> {
        let initialized = self
            .request(
                "initialize",
                json!({
                    "protocolVersion":VERSION, "capabilities":{},
                    "clientInfo":{"name":"r-agent","version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        if !matches!(
            initialized["protocolVersion"].as_str(),
            Some(VERSION | "2025-03-26" | "2024-11-05" | "2025-11-25")
        ) {
            bail!("MCP 协议版本不兼容");
        }
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        let mut tools = BTreeMap::new();
        if !initialized["capabilities"]["tools"].is_object() {
            return Ok(tools);
        }
        let mut params = json!({});
        for _ in 0..16 {
            let page = self.request("tools/list", params).await?;
            for tool in page["tools"].as_array().context("MCP 响应缺少工具列表")? {
                let name = tool["name"]
                    .as_str()
                    .filter(|name| {
                        !name.is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)
                    })
                    .context("MCP 工具名无效")?;
                if !tool["inputSchema"].is_object() {
                    bail!("MCP 工具缺少参数 schema");
                }
                if tools
                    .insert(
                        name.to_owned(),
                        json!({
                            "description":tool["description"], "inputSchema":tool["inputSchema"]
                        }),
                    )
                    .is_some()
                {
                    bail!("MCP 服务返回了重复的工具名");
                }
                if tools.len() > 128 {
                    bail!("MCP 工具数量超过 128");
                }
            }
            match page["nextCursor"].as_str() {
                Some(cursor) => params = json!({"cursor":cursor}),
                None => return Ok(tools),
            }
        }
        bail!("MCP 工具列表分页超过上限")
    }
}
