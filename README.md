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

TUI 在宽终端采用青色标题栏、左侧像素柯基与运行状态、右侧终端输出的双栏布局；窄窗口自动收为单栏。像素柯基素材保存在 `assets/corgi-coder.png`，终端使用随项目内置的半格彩色版本。


## Plan 与 Autopilot

在 TUI 中输入 `/plan 任务描述`，r-agent 会生成并展示 DAG 计划，不会执行工具。计划保存到工作区 `.r-agent/plan.json`。计划生成后会建议两个可用的 MaaS 模型。按 Enter 或输入 `y` 接受并启动；按 Tab 或输入 `n` 打开多选列表，用 ↑↓ 移动、Space 勾选、Enter 启动。也可以手动输入 `/autopilot 模型1,模型2`；无依赖的节点最多并发运行所选模型数个。

Autopilot 自动批准一般工具调用。Shell 命令涉及 `rm`、`rmdir`、`unlink`、`shred`、`find -delete` 等删除操作时，仍需在 TUI 中输入 `y` 批准或 `n` 拒绝。Esc 会通知运行中的节点停止，并保存进度。没有副作用调用的失败节点等待 1 秒后最多自动重试一次；每个节点沿用 `--max-steps` 决策上限（默认 32），最多 8 次 Shell 调用；完全相同的工具调用连续重复超过 3 次会停止；写文件或 Shell 调用后失败的节点标为 `needs_review`，不会自动重跑。节点进度保存在 `.r-agent/autopilot.json`。停止后可用 `/autopilot resume 模型1,模型2` 恢复安全节点；如果存在 `needs_review` 或崩溃时仍为 `running` 的节点，先核实结果与操作日志，再用 `/plan` 规划剩余工作。

旧版 `autopilot.json` 没有记录节点是否存在副作用，新版不会从这类记录自动恢复。先核实工具操作和目标文件，再新建只包含剩余工作的计划。
