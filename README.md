# r-agent：内部 MaaS 模型 CLI / Agent

Rust 异步 TUI，支持流式回答、连续对话、单步串行工具循环及执行中 steer。
当前版本保持 `0.2.0`。开发约定见 [agent.md](agent.md)。

## 运行

```sh
cargo build --locked
cargo install --path . --locked
export MASS_API_KEY='你的密钥'
r-agent
```

默认 API 根地址为 `http://i-nhi.zhejianglab.org/maas/v1`，默认模型为 `DeepSeek-V4-Flash`。
可用 `MASS_BASE_URL`、`MASS_MODEL` 环境变量或 `--base-url`、`--model` 参数覆盖。`/model` 从同一根地址的 `/models` 获取模型清单。
监控页面不是推理地址。密钥不写入仓库或对话。

```sh
# 单次任务也走完整 Agent 循环；只有自然语言回答写入 stdout，进度与审批写入 stderr
r-agent '读取 src/config.rs，解释配置项，不修改文件'
r-agent --show-reasoning '分析当前工作区的目录结构'
r-agent --workspace /path/to/project --read-root /path/to/reference
r-agent --help
```

![show](docs/tui.png)
