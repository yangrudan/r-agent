# 高容错内部大模型 CLI / Agent 

基于 Rust 异步生态构建一款轻量级、高并发、强容错的命令行交互与 Agent 工具（简称 r-agent），实现：

1. 抗慢响应流式传输：采用帧间超时重置机制，彻底消除因长文本生成缓慢导致的请求中断。
2. 无感容错与故障转移：内置多推理节点（Endpoint）健康度管理、自动熔断与指数退避重试。
3. 模型友好型 Agent：通过单步受限 Prompt 策略与宽容型 JSON 提取器，提升内部模型调用本地工具的成功率。


## 第一天：单次流式调用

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
本阶段不包含交互会话、Agent 工具调用、重试或节点切换。

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

已将内部 MaaS 地址和 `DeepSeek-V4-Flash` 设为默认值，只需配置 `MASS_API_KEY` 即可运行。可通过 `MASS_MODEL` 切换其他模型，例如 `021SFM-236B-Instruct`。
推理模型可能先生成思考内容；使用 `cargo run -- --show-reasoning '你好'` 可将 `reasoning_content` 实时写到标准错误，正文仍写到标准输出。不限制 `max_tokens`，避免很小的预算耗尽在思考阶段。
