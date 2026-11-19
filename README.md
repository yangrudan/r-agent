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

TUI 顶部常驻暖橙色小柯基形象，旁边显示当前模型与状态；小窗口自动缩为竖耳标识，切换模型、查看用量或等待审批时仍保持可见。


![TUI 截图](docs/tui.png)
## Plan 与 Autopilot

在 TUI 中输入 `/plan 任务描述`，r-agent 会生成并展示 DAG 计划，不会执行工具。计划保存到工作区 `.r-agent/plan.json`。检查计划后，输入 `/autopilot 模型1,模型2`，模型名称从 `/model` 列表选择；无依赖的节点最多并发运行所选模型数个。

Autopilot 自动批准一般工具调用。Shell 命令涉及 `rm`、`rmdir`、`unlink`、`shred`、`find -delete` 等删除操作时，仍需在 TUI 中输入 `y` 批准或 `n` 拒绝。Esc 可停止工作流。节点进度保存到 `.r-agent/autopilot.json`；中断后同一计划不会直接重跑，先核实节点结果与操作日志，再用 `/plan` 规划剩余工作。
