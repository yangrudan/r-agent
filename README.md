# 高容错内部大模型 CLI / Agent 

基于 Rust 异步生态构建一款轻量级、高并发、强容错的命令行交互与 Agent 工具（简称 r-agent），实现：

1. 抗慢响应流式传输：采用帧间超时重置机制，彻底消除因长文本生成缓慢导致的请求中断。
2. 无感容错与故障转移：内置多推理节点（Endpoint）健康度管理、自动熔断与指数退避重试。
3. 模型友好型 Agent：通过单步受限 Prompt 策略与宽容型 JSON 提取器，提升内部模型调用本地工具的成功率。


## 使用

需要 Rust / Cargo。当前按 **OpenAI 兼容 Chat Completions SSE** 协议实现。
监控页面是模型管理入口，不是推理 API；请在内部平台取得实际调用地址和模型 ID。

```sh
cargo build
export MASS_BASE_URL='http://i-nhi.zhejianglab.org/maas/v1'
export MASS_MODEL='DeepSeek-V4-Flash'
# 如果服务需要鉴权，再设置 MASS_API_KEY（不要将真实密钥写入仓库）
export MASS_API_KEY='你的密钥'
cargo run -- '用中文解释什么是 Agent'
```

也可以通过参数指定；完整的 `/v1/chat/completions` 地址同样接受：

```sh
cargo run -- --base-url http://localhost:8000/v1 --model my-model '你好'
cargo run -- --help
```

`--connect-timeout` 默认为 10 秒；`--idle-timeout` 默认为 120 秒，分别覆盖等待响应头和相邻数据块的间隔，不设置整个请求的总时限。
收到每段 `delta.content` 就直接输出并刷新，不添加打字延迟；实际字词粒度和首字延迟取决于模型及代理是否缓冲。
标准输出仅包含回复，错误写入标准错误；必须收到 `[DONE]` 才视为正常结束，意外断流返回非零退出码。
SSE 支持网络任意拆包、UTF-8 跨块、LF/CRLF/CR 换行、多行 data 和心跳注释。
当前支持 TUI 连续对话和单次 CLI 调用；暂不包含 Agent 工具调用、自动重试或节点切换。

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

已将内部 MaaS 地址和 `DeepSeek-V4-Flash` 设为默认值，只需配置 `MASS_API_KEY` 即可运行。可通过 `MASS_MODEL` 切换其他模型，例如 `021SFM-236B-Instruct`。
推理模型可能先生成思考内容；使用 `cargo run -- --show-reasoning '你好'` 可将 `reasoning_content` 实时写到标准错误，正文仍写到标准输出。不限制 `max_tokens`，避免很小的预算耗尽在思考阶段。


## TUI 连续对话（v0.2）

```sh
cargo build
# 安装或更新全局命令
cargo install --path . --locked
export MASS_API_KEY='你的密钥'
r-agent
```

不带 Prompt 时进入 TUI，带 Prompt 时保留单次流式调用。默认连接内部 MaaS；API 地址和模型仍可通过参数或环境变量覆盖。
启动和打开 `/model` 时从同一 API 根地址的 `/models` 获取实际模型列表，沿用 Bearer 密钥，不硬编码模型清单。

| 操作 | 行为 |
| --- | --- |
| Enter | 发送输入，连续对话携带本会话已成功完成的历史 |
| `/model` | 刷新并打开模型列表，↑↓ 选择、Enter 确认、Esc 关闭 |
| `/clear` | 清空会话及上下文 |
| `/help` | 显示帮助 |
| `/quit`、`/exit`、Ctrl+D | 退出并恢复终端 |
| Ctrl+C | 生成时先停止；空闲时 2 秒内连按两次退出，其他按键取消退出确认 |
| Esc | 停止当前生成；部分输出保留在屏幕，本轮不加入上下文 |
| Ctrl+R | 显示或隐藏实时思考内容 |
| PgUp / PgDn / End | 上翻 / 下翻 / 回到最新内容 |
| Ctrl+U | 清空当前输入 |
| Ctrl+A / Home | 移到输入开头 |
| Ctrl+E / End | 移到输入末尾（End 同时将对话滚到底部） |
| Ctrl+K | 删除光标到输入末尾的内容 |
| ← / → | 移动输入光标 |
| ↑ / ↓ | 浏览已发送 Prompt；回到最新位置时恢复草稿 |

支持中文输入、退格及粘贴（多行粘贴合并为空格）。支持在输入行内移动光标编辑。
切换模型保留当前上下文；需要全新对话时使用 `/clear`。生成期间先停止或等待完成，再切换模型。
模型列表读取失败会显示错误，可再次 `/model` 重试，仍可用已配置的模型对话。
对话仅存于内存；退出即清空，不落盘存储密钥或聊天内容。历史尚未做 token 裁剪，超长对话可通过 `/clear` 重置。

验证 TUI 的模型切换、连续对话和终端恢复（Unix，Python 3，无额外包）：

```sh
cargo test
cargo build
python3 tests/tui_smoke.py
```

生成期间输入框边框变为黄色，并显示旋转指示和等待响应 / 正在思考 / 正在回复状态。输入历史仅保留在当前进程内，不包含斜杠命令；`/clear` 清空对话上下文时仍保留输入历史。当前迭代不变更版本号，协作约定见 [agent.md](agent.md)。


## 读取本地文件

在 TUI 中直接发送以下任一种输入，客户端会实际读取文件，再将 UTF-8 内容附加到模型请求：

```text
/home/yang/sinMmulCard.py读一下这个文件
你好，读一下 /home/yang/sinMmulCard.py
/read /home/yang/sinMmulCard.py
/read "/home/yang/path with spaces/example.py"
```

支持绝对路径、`./`、`../`、`~/`；带空格的路径请单独使用 `/read "路径"`。
文件内容会发送给当前配置的模型服务。只读取用户明确指定的普通文本文件，不执行代码、不递归读取目录。
当前限制：UTF-8，单文件 256 KiB，每次最多 8 个文件、合计 512 KiB；不存在、权限不足或不支持的格式会显示错误，本轮不发起模型请求。
成功读取的内容会保留在当前对话上下文中，后续追问不需要再次读文件；`/clear` 可清空上下文。
CLI 同样支持：`r-agent '读一下 /home/yang/sinMmulCard.py'`。
