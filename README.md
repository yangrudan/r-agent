# r-agent：内部 MaaS 模型 CLI / Agent

Rust 异步 TUI，支持流式回答、连续对话、单步串行工具循环及执行中 steer。
当前版本保持 `0.2.0`。开发约定见 [agent.md](agent.md)。

如果这个项目对你有帮助，欢迎点一个 ⭐ Star，你的支持是项目持续更新的动力！

## 运行

```sh
cargo build --locked
cargo install --path . --locked
export MASS_API_KEY='你的密钥'
R
```

默认 API 根地址为 `http://i-nhi.zhejianglab.org/maas/v1`，默认模型为 `DeepSeek-V4-Flash`。MaaS 请求遇到 429、5xx 或连接超时时，依次尝试默认备用模型 `Kimi-K3`、`GLM-5.3`（每个模型最多尝试一次）。切换时会显示原模型、新模型及原因，TUI 也会把切换记录保留在当前任务中。
可用 `MASS_BASE_URL`、`MASS_MODEL`、`MASS_FALLBACK_MODELS` 环境变量或 `--base-url`、`--model`、`--fallback-models` 参数覆盖；将 `MASS_FALLBACK_MODELS` 设为空可禁用默认备用模型。`/model` 从同一根地址的 `/models` 获取模型清单。
监控页面不是推理地址。密钥不写入仓库或对话。

```sh
# 单次任务也走完整 Agent 循环；只有自然语言回答写入 stdout，进度与审批写入 stderr
R '读取 src/config.rs，解释配置项，不修改文件'
R --show-reasoning '分析当前工作区的目录结构'
R --workspace /path/to/project --read-root /path/to/reference
R --help
```

## 会话

R 在每个工作区的 `.r-agent/sessions/` 保存对话历史和工具结果，退出后可继续：

```sh
R -c                         # 继续当前工作区最近一次会话
R -r                         # 从会话列表选择
R -r <session-id>             # 按 ID 恢复
R --sessions                 # 列出会话
R -c '继续上次的任务'          # 单次任务也可续接
```

TUI 中使用 `/session` 查看 ID，`/resume` 选择会话，`/resume <session-id>` 按 ID 恢复。`/clear` 开始新会话，旧会话仍可恢复。不同 `--workspace` 的会话互不混用。

![show](docs/tui.png)
