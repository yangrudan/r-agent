# 用 Inspect 评估 r-agent

这个 bridge 运行真正的 `R` CLI。每个样本有独立 Docker 工作区；r-agent 的 OpenAI 兼容请求发往容器内的 Inspect Agent Bridge，由 Inspect 选择并记录模型调用。评分器读取最终文件，而不以 Agent 的「已完成」文字为准。

## 准备

需要 Python 3.10+、Docker Engine 24.0.6+、Docker Compose 2.21+、Rust/Cargo，以及可用的 Inspect 模型。第一次安装：

```sh
python3 -m venv .venv-inspect
. .venv-inspect/bin/activate
pip install inspect-ai openai
./evals/inspect/build-image.sh
```

`build-image.sh` 先执行 `cargo build --locked --release`，再把当前 `R` 二进制及容器启动器放进 `r-agent-inspect:local` 镜像。代码变动后重新构建。镜像按本机 CPU 架构构建，不依赖宿主目录挂载。每个样本的工作区在容器 `/workspace`，容器默认无外网；模型请求由 Inspect 的代理转发，不需要将真实 API 密钥放进容器。为了让容器内 Bubblewrap 再创建命名空间，Compose 关闭容器的 seccomp/AppArmor 配置，同时删除全部 Linux capabilities；不要给此容器增加宿主挂载、设备或 Docker socket。

## 跑通示例

在仓库根目录运行：

```sh
. .venv-inspect/bin/activate
export MAAS_API_KEY="$MASS_API_KEY"
export MAAS_BASE_URL="${MASS_BASE_URL:-http://i-nhi.zhejianglab.org/maas/v1}"
inspect eval evals/inspect/task.py@r_agent_smoke \
  --model openai-api/maas/DeepSeek-V4-Flash \
  --max-samples 1
inspect view
```

`MAAS_*` 是 Inspect 的 `openai-api/maas/...` 提供方配置，和 r-agent 平时使用的 `MASS_*` 不同。也可换用 Inspect 支持的其他模型提供方和模型名；CLI 内的模型名始终是 `inspect`，由桥接代理映射到 `--model` 选择的实际模型。不要把密钥写进数据集、Compose 文件或命令参数。

示例要求 Agent 创建 `/workspace/result.txt`，评分器只在文件内容精确等于 `ready\n` 时给分。单个样本可用来验证模型代理、CLI 工具循环、自动审批和最终文件评分。它不是通用能力分数。

## 接入自己的任务

在 `evals/inspect/task.py` 中复制 `@task`，为每个 `Sample` 写入任务描述、预期结果和必要的初始文件（`Sample.files`）。用 `sandbox().read_file()` 或 `sandbox().exec()` 检查容器中的最终产物；代码任务优先跑测试并检查退出码。一个样本对应一个独立容器，避免历史会话、trace 或文件污染下一题。

`solver=r_agent(max_steps=32, timeout=600)` 控制 r-agent 的决策上限和单题时间。除了 Inspect 的模型与样本限制，也要在任务中固定这些值。对比模型或版本时使用同一批样本、镜像构建、评分器和限制，保留 Inspect 的 `.eval` 日志。容器内的 r-agent JSONL trace 在样本容器销毁后不会自动保留。

## bridge 如何工作

1. `bridge.py` 调用 `sandbox_agent_bridge(state)`，在样本容器中启动 OpenAI 兼容代理。
2. `run_r_agent.py` 在伪终端中运行 `R --workspace /workspace ...`。`MASS_BASE_URL` 指向该代理，`MASS_MODEL=inspect`，真实模型由 Inspect 在容器外调用。
3. r-agent 原有审批规则不变。容器启动器识别真实的审批提示并输入 `y`；它只在隔离的评测容器中运行。Compose 禁止容器外网，也没有可写宿主挂载。
4. Inspect 记录桥接的模型调用、用量和评分；r-agent 的 `/workspace/r-agent-trace.jsonl` 在样本运行期间记录自己的工具与阶段事件。该 JSONL 可能含完整对话和文件内容，分享前检查。

## 已知边界

- 这个 bridge 对应 r-agent 的 `maas` OpenAI Chat Completions 通道。MiMo、DeepSeek 原生通道不由它转接；若要比较这些服务，应通过 Inspect 的模型提供方配置并先验证协议兼容性。
- 工具审批由评测容器自动接受，所以数据集及镜像内容应当是允许 Agent 修改和执行的测试材料。不要给容器挂载可写宿主目录或 Docker socket。
- r-agent 的 Shell 工具还要求容器内 Bubblewrap 可用。若任务出现「沙箱不可用」，先检查当前 Docker 环境的 user namespace/安全配置；bridge 不会让 Shell 回退到宿主执行。这个 Compose 安全配置适合受控评测主机；若组织政策不允许关闭 seccomp/AppArmor，可只运行不依赖 Shell 的题，或改用允许嵌套命名空间的专用评测环境。
- r-agent 的 `--run-timeout` 是无进展超时。启动器另有整题总时间限制；时间超限会终止该样本。

Inspect 文档：[Agent Bridge](https://inspect.aisi.org.uk/agent-bridge.html)、[Sandboxing](https://inspect.aisi.org.uk/sandboxing.html)、[OpenAI Compatible provider](https://inspect.aisi.org.uk/providers.html#openai-compatible)。
