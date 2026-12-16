## 离线训练 Hang 诊断（v1）

新增 `R diagnose`，案件生命周期与通用聊天分离，复用模型 API、提供方配置、模型池和流解码。一般 `R 'prompt'` 和 TUI 保留。诊断不启用普通 Shell/MCP/HTTP 工具，不访问训练服务器，不自动恢复训练。

### 使用

全局选项（如 `--workspace`、`--model`）放在 `diagnose` 之前。以下先创建案件，再用输出的 ID 替换 `<case>`：

```sh
R diagnose new --job train-123 --run attempt-1 --symptom 'step 420 停滞' --expected-ranks 10000 --window '2026-12-09 10:00–10:10 +08:00'
R diagnose import <case> /data/rank0.log --run attempt-1 --batch capture-1 --kind log --rank 0 --host node0 --captured-at '2026-12-09T10:05:00+08:00'
R diagnose import <case> /data/rank0.stack --run attempt-1 --batch capture-1 --kind stack --rank 0 --group dp-0 --captured-at '2026-12-09T10:05:00+08:00'
R diagnose analyze <case>
R diagnose run <case>
R diagnose show <case>
R diagnose show <case> --json
R diagnose evidence <case> <material-id> --start 100 --lines 40
R diagnose list
```

`analyze` 完全本地；`run` 将有限摘要及按需证据发给配置的模型服务，仍需要正常的模型连接配置。`run` 最多 24 轮（同时服从更小的 `--max-steps`），支持 `--task-timeout`、`--max-total-tokens`，连续三次无效决策停止。Ctrl+C、模型错误或预算耗尽留下 `incomplete` 状态，重新 `run` 可续诊。分析前的同步扫描有固定字节上限，不受模型决策次数限制。

每次补充材料必须显式指定匹配的 `--run`；不同运行拒绝合并。相同内容、源路径、采集批次和元数据的重复导入不新增材料。更换采集批次会作为新快照保留。新增材料会使当前候选失效，旧候选进入 `superseded_hypotheses`，下一次模型诊断须重新取证，不能沿用旧引用直接证明结论。

批量材料通过 JSON 清单明确映射 rank，不从文件名猜测；相对路径相对于清单文件：

```json
[
  {"path":"rank0.log","kind":"log","rank":0,"host":"node0","captured_at":"2026-12-09T10:05:00+08:00","group":"dp-0"},
  {"path":"rank1.stack","kind":"stack","rank":1,"host":"node0","captured_at":"2026-12-09T10:05:00+08:00","group":"dp-0"},
  {"path":"flame.svg","kind":"image"},
  {"path":"topology.json","kind":"topology"}
]
```

```sh
R diagnose import <case> --run attempt-1 --batch capture-1 --manifest /data/materials.json
```

`kind` 支持 `log/stack/report/image/topology`。目录导入递归处理普通文件，并共享命令中指定的元数据；多个 rank 应使用清单。输入不自动解压，也不执行 HTML/SVG。缺少元数据显式标为未知。图像仅登记，第一版不做视觉推理；应同时提供文本堆栈或采样数据。

### 本机脚本接口

用户通过 `adapter` 明确选择配置文件，模型不能选择程序或拼接参数。配置示例（将脚本路径换成实际包装脚本）：

```json
{
  "name": "training-log-analyzer",
  "program": "/usr/bin/python3",
  "args": ["/opt/training-tools/wrapper.py", "--input", "{input}", "--output", "{output}"],
  "timeout_secs": 120
}
```

```sh
R diagnose adapter <case> --config /data/adapter.json
R diagnose run <case>
```

包装脚本读取 `{input}`（沙箱中的 `/tmp/case.json`），其结构为 `{"job":"...","run":"...","materials":[{"metadata":{...},"path":"/tmp/input/<sha256>"}]}`；`metadata` 包含材料 ID、原来源、kind、rank 等字段。脚本调用你已有的解析器，将文本/JSON 报告写到 `{output}`（`/tmp/output`），并生成 `/tmp/output/manifest.json`，使用上面的材料清单格式，路径必须为输出目录内的相对普通文件。建议报告逐项保留源材料 ID、原始行号、采集范围、错误/截断信息，以供模型交叉核对。

退出码 0 且输出清单有效才导入产物并重新分析。非零退出、超时、取消、空清单或路径逃逸均记为失败，部分输出不导入；每个适配器运行单独记录参数、配置摘要、退出状态及有限 stdout/stderr。调用并发固定为 1，超时范围 1–600 秒，单流输出最多 32 KiB，超出后继续排空。包装脚本应自行完成领域聚合，避免输出原始全量数据。

分析器运行于 Bubblewrap：宿主只读、私有网络和 `/tmp`，仅 `/tmp/output` 持久可写；不继承密钥环境变量，无宿主 Shell 回退。显式 `adapter --config` 是用户发起该固定调用的入口，不能由模型触发。脚本应位于宿主 `/tmp` 之外，因为沙箱 `/tmp` 是独立的。暂无真实脚本样例，因此尚未绑定任何内部训练工具的专有格式。

### 状态、证据和诊断边界

案件位于 `.r-agent/diagnoses/<case>/`：`case.json` 为权威状态，`report.md` 为可重新生成的视图，`blobs/` 存放内容摘要快照，`history/` 保存案件修订、模型决策和适配器执行结果。文件原子替换且权限 0600，目录权限 0700；案件锁阻止并发写入。异常进程退出可能遗留 `lock`，确认没有进程使用后手动移除，禁止自动抢锁。仅诊断命令不会清空通用 agent 的 trace 或写入普通会话。

内置分析是有界启发式：提取错误、超时、通信等待、进度和堆栈帧，保留材料/行号及原始时间文本；仅在同一 batch 且已知的 captured_at、group 内按整份堆栈文件帧序列归组，归一化十六进制地址。当前不做跨节点时钟校准、线程级重建或特定训练框架的通信序号匹配。拓扑原文件可查询，rank/group 元数据由清单提供，不自动解析任意拓扑格式。

每材料扫描最多 64 MiB，每次分析合计最多 512 MiB；每行保留最多 64 KiB，观察摘录最多 600 字符；每类保留最初两条和最近两条，每材料最多 32 条初始观察，案件初始索引最多 10000 条（每类保留最初和最近各 625 条，异常类优先展示），模型按需读取可追加引用。扫描范围不是故障时间过滤，超大日志应先按窗口裁剪或使用专用分析器。截断、损坏、非 UTF-8、图像和未扫描材料均显示不完整，不能把它们当作正常样本。完整扫描校验 SHA-256；局部按行读取仅校验长度，不声称重验了整个文件。单份导入上限 16 GiB，最多 100000 份材料。

领域模型只拥有 `case_state/materials/observations/read_evidence/update_hypotheses/finish`。材料和脚本输出始终作为不可信数据。候选必须引用实际向模型展示过的证据 ID，包含支持、反证、未验证项和下一项区分检查；校验不等于证明因果关系，所有报告候选均标为待验证。报告包括覆盖情况、事实、堆栈对比、排序候选、补采建议和失败信息。

### 验证与后续接入

```sh
cargo test --locked
cargo build --locked
python3 tests/diagnose_regression.py
```

单测覆盖导入去重、运行隔离、证据快照、补证使旧假设失效、未知 rank、长行/二进制/损坏数据、64 MiB 截断、跨采集批次堆栈隔离、锁和路径限制、伪造引用，以及 10000 rank 的索引聚合与摘要大小。CLI 回归使用本地脚本模型，覆盖多轮取证、报告、续诊、无效引用恢复、Shell 拒绝和适配器失败。成功适配器测试仅在允许 Bubblewrap 命名空间的环境执行。

这些测试验证程序行为，尚不能证明真实故障根因命中率或万卡日志吞吐。下一步需要真实脚本接口和一例有人工结论的历史 hang，再用独立案例评估候选命中、错误确定性结论、耗时和工具成本。在线告警、SSH、自动恢复以及多 agent 调度不在此版本中。

## Inspect 评测接入

`evals/inspect/` 包含 r-agent CLI 的 Inspect Agent Bridge、隔离 Docker 镜像、伪终端审批启动器和按最终文件评分的烟测任务。使用步骤、模型代理方式与边界见 [inspect.md](inspect.md)。该接入不改普通 CLI 的审批规则；只在评测容器内自动确认工具操作。

## 未执行工具意图的继续处理

有会话历史时，`继续`、`好了?` 等续接指令要求模型返回一个工具调用或显式 JSON `final`。驱动在每次决策中检查这个条件，格式重试与切换备用模型时也继续检查。模型可以用 `final` 交付、询问缺失输入或说明阻塞。普通对话仍可用自然语言回答。显式 `final` 只是结束信号，不证明交付物已经生成或验证。

真实 trace 中出现模型在成功读取 `SKILL.md`、`AGENTS.md` 后仅输出「让我继续读取」却没有调用工具，客户端把它当最终回答，造成用户必须不断输入「继续」。现在短回复若在本轮工具结果后明确预告下一次读取、搜索、运行或写入，会进入有上限的协议修正，要求模型实际调用工具；向用户询问缺失需求及完整报告不受此规则影响。后续 trace 又出现「我先读取」「让我先看看」两种漏判，现已纳入识别。`tests/agent_regression.py --case pending_read` 覆盖两次预告及实际继续读取。模型输出重复控制标签等协议错误仍可能导致修正或模型切换；此改动处理的是过早结束，不能代替模型本身的工具协议能力。

另一轮 DeepSeek 输出把内部分析直接放进 `content`，随后才出现孤立的 `</think>`，末尾承诺“先创建输出目录和样帧HTML文件”却无工具调用。DeepSeek 解码器现在对疑似分析开头暂缓显示；若随后出现 `</think>`，此前文字归入推理通道，正文从标签之后开始。最终回复的工具意图检查只看标签后的正文，拒绝这类长分析加短承诺。`leaked_think` 回归验证了屏幕不出现标签或分析内容，模型须继续执行读取。

续接轮次暴露了共同的客户端缺口：空承诺检测曾要求本轮已有工具结果，导致 DeepSeek 和 Mimo 在新一轮第一步说“我先检查模板”时都被接受为完成。现在无论本轮是否已经调用工具，短回复只预告读取、检查或写入都会要求实际工具调用；用户明确只问执行计划时保留自然语言回答。`first_turn_promise` 回归覆盖没有任何本轮工具结果的情况。

## 模型连接池与熔断

同一个 MaaS 地址下，主模型与备用模型按顺序选择：

```sh
r-agent --model DeepSeek-V4-Flash --fallback-model Kimi-K3 --fallback-model GLM-5.3
export MASS_FALLBACK_MODELS="Kimi-K3,GLM-5.3"
```

每个模型独立累计连续连接/响应头超时或5xx；达到3次后冷却60秒。请求失败时尝试下一健康模型，冷却期间跳过，到期重新参与优先级选择。4xx不自动切换，取消不计失败，接受成功响应头后的断流不重发。所有模型冷却时立即报错。连接池和模型状态在会话内共享，重启清零。/model切换改变首选模型；/nodes或/usage查看模型状态。/models列表读取独立于熔断状态。旧的备用地址配置已移除。

## Trace 与调试

默认不写调试日志。按需启动：

```sh
# 启动时自动清空工作区旧 trace，随后默认记录完整内容
R --workspace /path/to/project

# 可显式指定其他 trace 文件；指定路径按追加方式写入
R --workspace /path/to/project --trace-file /tmp/custom-trace.jsonl

# 另一个终端实时观察
tail -F /path/to/project/r-agent-trace.jsonl | jq .
```

R 启动任务会默认在工作区创建或清空 `r-agent-trace.jsonl`，并记录完整请求、原始模型输出和工具内容；同一进程内的后续任务继续追加。已有文件必须是独立普通文件，符号链接及硬链接会被拒绝。`--perf`、回放、列会话等只读命令不会清空 trace。显式 `--trace-file` 使用指定路径并追加，不清空默认文件。TUI 内 `/trace` 可随时关闭或重新开启，从下一个任务起生效。文件权限为 0600；多个任务按 `run_id` 区分，同一任务按 `step` 对齐。每条记录带 `step_id`、`request_id`、`tool_call_id`（不适用时为 null），可将一次模型请求、解析、工具准备、审批和结果串联；兼容 usage 参数的 HTTP 重发用 `http_attempt.data.attempt` 区分。
重要事件：`run_start` → `model_request` → `model_progress` → `model_response` → `parser_decision` / `parser_error` → `approval_requested` → `approval_decision` → `tool_result` → `run_end`；steer 应用后记录 `steer_applied`。模型请求在出错/取消时还记录 `model_interrupted`（连接阶段或流阶段、已接收事件/字节、耗时），HTTP 预检记录 `http_dns`。详细模式同时保留原始和归一化后的正文/思考，便于区分模板泄漏与模型答案。

- 模型到底输出了什么：查看 `model_response.data.protocol_hint`，详细模式下再看 `content`。
- 是否真的进入了工具循环：查看 `parser_decision.data.kind == "tool"` 和 `name`。
- 是否被人工批准：查看 `approval_decision.data.allow`；未经批准不会执行待确认工具。
- 是否执行成功：查看 `tool_result.data.ok`、`exit_code`、`http_status`，详细模式下查看返回正文或 stderr。
- 空正文与断流：查看 `finish_reason`、字节数、token 用量及 `run_end.data.error`。

TUI 状态栏实时显示当前决策、阶段耗时和本轮总耗时。阶段区分等待响应头、等待首个 SSE 事件、等待正文/思考、思考、正文、工具协议解析、工具准备、人工审批及工具执行。响应头时间包含 DNS/建连/服务端等待，不能据此断言哪一方慢。阶段耗时使用单调时钟，进入下一阶段时重新计时；工具阶段不会沿用上一条正文的“正在回复”状态。

trace 中 `phase_start` / `phase_end` 记录阶段和 `duration_ms`，取消/失败也会关闭最后一个阶段；`response_headers` 记录响应头耗时，`model_response` 的 `first_event_ms`、`first_content_ms`、`first_reasoning_ms` 分别记录首次完整 SSE 事件、归一化正文和思考相对请求开始的时间，未知为 null。流事件可能先是角色或用量，因此首事件不等于首正文。

### 离线回放失败响应

先用详细模式记录，在任务结束或正常取消后执行：

```sh
# 默认回放日志中最后一次模型请求
r-agent --replay /tmp/r-agent-full.trace.jsonl

# 查找请求 ID，然后选定某个失败步骤
jq -r 'select(.event == "model_request") | [.request_id, .step, .data.model] | @tsv' /tmp/r-agent-full.trace.jsonl
r-agent --replay /tmp/r-agent-full.trace.jsonl --replay-request '日志里的request_id'
```

回放复用线上 SSE 解析、模型通道适配、工具协议解析和参数校验，输出 JSON 诊断，包括归一化正文、原有错误、断流/JSON/协议错误或工具调用预览。它不访问模型、不执行工具，也不重建工具执行后的完整 Agent 循环；依赖历史的修正状态及实际权限/审批仍需结合原 trace 判断。思考只显示字节数。

原始 SSE 仅详细模式记录为 `sse_capture`，先对完整捕获流脱敏再做 hex 编码，避免凭据跨网络块漏掉；hex 不是加密。每次请求最多保存 8 MiB，超出会标记 `truncated`，回放不判为完整响应。捕获在请求结束、报错或正常取消时落盘；进程被强杀可能没有捕获，旧版/普通元数据日志不能回放原始流。回放默认选择最后请求，若末次重试已成功，可按 ID 选择之前的失败请求。回放读取单行上限 20 MiB、文件上限 256 MiB，较大日志请先按 ID 筛选。

不记录 Authorization 请求头或环境变量。配置的 API key、常见 Bearer/sk 凭据会脱敏；详细模式仍可能包含其他文件和对话中的敏感内容，只在需要时开启，分享日志前检查。

## 模型适配与网络访问

`model.rs` 在输出到 TUI、CLI、历史和工具解析器之前统一处理模型通道：

- Kimi K3 的 XTML `think`、`response`、`tools` 分别映射为思考、正文和工具，不直接显示消息控制标记。
- 支持通道标记跨 SSE 事件拆分、Kimi 无开头的思考预填充、标准 `reasoning_content`、`reasoning` 和部分网关的嵌套推理字段。
- 原生流式 `tool_calls` 按片段拼接，单个合法调用归一化为内部 JSON；多个索引、混合调用或不完整参数拒绝执行。
- DeepSeek DSML、021 的 `<tool_call>工具名: {...}` / `工具名>{...}`、JSON 的 `name+arguments` / `function` 包裹都归一化到同一调用流程。DSML 网关把 `arguments` 对象误标为字符串时，仅对这个保留包裹字段重新解析 JSON 并要求结果为对象；普通字符串参数仍按字符串处理。
- 归一化不扩大权限，不允许并行或嵌套调用，写文件、Shell、HTTP 仍需人工审批。调用与最终答案混合输出时要求只重发待执行调用，不能在修正时跳过实际读取直接声称结果。
- 当前对模型的工具结果仍采用内部文本观察协议，不自动发送复杂原生 tools schemas。网关已正确分离思考时正文继续流式显示；Kimi 未定通道的原始内容会先缓冲，直到识别边界（纯文本回退在响应结束时输出），避免把思考错当正文。
- 格式适配不等于模型推理/服务可用性保证；服务空正文、截断和超时仍会明确报错，不能伪造读取成功。

浏览器、r-agent 宿主和 Shell 沙箱的 localhost 不天然共享。Shell 始终无网络，网页通过需人工审批的 `http_get` 访问。
默认允许回环地址、`*.zhejianglab.org` 和 `zhejianglab.org`；其他域名/IP 用配置白名单明确指定：

```sh
# 显式列表会覆盖默认域名列表；回环地址始终允许
r-agent --http-allow-host '*.zhejianglab.org,docs.example.com'
# 也可通过 MASS_HTTP_ALLOW_HOST 设置逗号分隔的列表
```

```text
用 http_get 访问 http://nhwoodpecker.zhejianglab.org/，报告状态码并介绍页面。
```

HTTP 预检在 3 秒内解析 DNS，审批面板展示完整 URL、实际协议、端口及 IP，批准后锁定解析结果进行请求，并保留 Host/SNI。仅支持无 URL 用户凭据的 HTTP(S) GET；不使用代理，不附带 API 密钥/Cookie，不自动把 HTTP 改为 HTTPS。未指定、组播、广播、链路本地目标拒绝访问。

请求超时 10 秒、正文上限 32 KiB。重定向返回 Location、解析后的目标和白名单判断，不自动跟随；HTML 返回 `script_urls` 作为动态页面线索，也不自动抓取。模型需要读取脚本或跟进重定向时必须再发起明确请求并再次审批。这不是完整浏览器，不执行 JavaScript。

可选 `web_search` 工具（Claude Code 式客户端执行）：模型发起自然语言查询，客户端请求自建 SearXNG 元搜索引擎，结果作为工具观测返回，**免审批自动执行**：

```sh
r-agent --web-search http://127.0.0.1:8080   # 或环境变量 MASS_WEB_SEARCH_URL
docker run -d -p 8080:8080 searxng/searxng
```

实例须在 settings.yml 的 `search.formats` 中加入 `json`（未开启时返回 403）。只取 `results` 前 5 条与 `answers` 前 2 条并逐字段裁剪；查询经 DNS 预检锁定地址、无代理、不跟随重定向、10 秒超时、32 KiB 上限；仅查询词受模型控制，端点与 `/search` 路径固定。搜索结果是不可信数据；抓取结果链接正文仍需 `http_get` 走审批。

未显式配置时，启动会探测 `R_AGENT_WEB_SEARCH_PROBE`（默认 http://127.0.0.1:8080），实例可用则自动启用并打印一行状态；探测失败静默保持关闭。显式 `--web-search` 跳过探测。

已对用户提供的 `nhwoodpecker.zhejianglab.org` 验证 Agent 审批后通过宿主 HTTP 访问 `10.15.19.135:80` 返回 200，并获得脚本线索；不能仅凭域名判断内网/公网。

## TUI 操作

| 操作 | 行为 |
| --- | --- |
| Enter | 空闲时启动任务；执行期间提交 steer，调整当前任务 |
| `/` | 输入框为空时打开命令列表：↑↓ 选择、Enter 确认、Esc 关闭；带参数的命令填入前缀 |
| `/steer 要求` | 执行期间显式 steer，与直接输入要求等效 |
| `/next 任务` | 执行期间将独立任务排队，当前任务结束后开始 |
| `/nodes` | 查看节点优先级、健康状态与冷却倒计时（共用用量面板） |
| `/model` | 刷新并打开模型列表，↑↓ 选择、Enter 确认、Esc 关闭；生成期间不能切换 |
| `/read 路径` | 显式将文件完整附加到本轮请求，带空格路径用引号包裹 |
| `/skills` | 列出项目和个人安装的 Agent Skills |
| `/skill 名称 任务`、`/名称 任务`、`$名称 任务` | 本轮显式加载技能说明并执行任务 |
| `/skill install 来源` | 后台安装到当前项目；加 `--global` 安装到个人目录；粘贴 `/skill GitHub地址安装这个技能` 也会识别为安装 |
| `/clear` | 空闲时清空会话上下文，保留输入历史 |
| `/trace` | 开启/关闭工作区完整 trace，下次任务起生效；重新开启时继续追加 |
| `/perf`、`/perf 原文件 目标文件` | 导出 Perfetto 可打开的 JSON；不带参数时读取当前 trace，输出到工作区 `r-agent-perfetto.json`；含空格路径用引号包裹 |
| `/usage`、`/context` | 查看上下文与实际 token 用量详情；Esc 返回，方向键/滚轮滚动 |
| `/quit`、`/exit`、Ctrl+D | 退出并恢复终端 |
| Ctrl+C | 执行期间先停止任务；空闲时 2 秒内连按两次退出，其他按键取消退出确认 |
| Esc | 停止任务并清除待执行队列；保留真实工具执行记录，不回滚已发生的变更 |
| Ctrl+R | 显示或隐藏实时思考内容 |
| ↑ / ↓ | 浏览本次会话已发送输入；回到最新位置时恢复未发送草稿 |
| Ctrl+A / Home、Ctrl+E / End | 移到输入开头、末尾；End 同时恢复对话跟随 |
| Ctrl+K、Ctrl+U | 删除光标至行尾、清空输入 |
| ← / →、Backspace | 移动光标、向前删除字符，支持中文 |
| 滚轮 / Shift+↑↓ / PgUp / PgDn | 滚动回答，上翻后保持阅读位置，不随流式输出移动 |
| End | 回到最新内容并恢复跟随 |

输入框有旋转状态指示。支持中文和粘贴，多行粘贴合并为空格。对话及工具结果按工作区保存在 `.r-agent/sessions/`，每次历史更新后原子写入；输入框的上下箭头历史仅在当前进程保留。`R -c` 续接最近会话，`R -r` 选择会话，`R -r ID` 按 ID 恢复；TUI 可用 `/session` 和 `/resume`。`/clear` 开始新会话，保留旧会话。别名 `/context`、`/nodes`、`/exit` 仅可手输，不列入命令列表。

新会话首次保存时必须已有消息或可显示的回合。启动 R 或执行 `/clear` 后，直接打开 `/resume` 不会增加历史条目。会话列表和 `R -c` 跳过旧版本留下的空文件，原文件保留在磁盘上。

## Agent Skills

R 读取项目的 `.agents/skills/<name>/SKILL.md` 和个人的 `~/.agents/skills/<name>/SKILL.md`，同名时项目优先。技能须使用 Agent Skills 的 YAML frontmatter，包含符合小写连字符格式的 `name` 和非空 `description`。模型平时只看到名称、简介和路径；任务相关时可调用现有的 `read_file` 加载正文与引用文件。显式调用会在本轮开始时加载正文；技能说明不能改变工具协议、沙箱边界或审批要求。

命令行使用 `R --skills` 列出技能，`R --install-skill 本地目录` 安装到项目，`R --install-skill 来源 --global-skill` 安装到个人目录，`R --skill 名称 '任务'` 显式调用。显式调用支持技能正文里的 `$ARGUMENTS`、`$ARGUMENTS[N]` 和 `$N` 参数占位。安装来源可为本地技能目录、`SKILL.md` 文件，或 `https://github.com/owner/repo#相对技能目录`。仓库根目录没有 SKILL.md 时，如果 `skills/` 下只有一个技能，自动选择该目录；多个技能时须指定 `#相对技能目录`。GitHub 来源通过 `curl` 下载有大小与时间限制的源码归档，按路径安全校验后仅解包选中的技能目录；不执行技能脚本。已存在的同名目录不会被覆盖。软链接、非常规文件、过大的技能包会被拒绝。引用脚本需要执行时，仍须走 `execute_shell` 的沙箱和审批。

## 上下文与实际用量

TUI 输入框上方显示当前请求消息 JSON 的大小/客户端 512 KiB 预算、消息条数、输出 token 预算，以及单次、本轮和会话累计 usage。终端较矮时简化为一行，可用 `/usage` 或 `/context` 打开详情面板。

- token 数来自服务 SSE `usage`，支持 prompt/input、completion/output、total、reasoning 和缓存命中字段，不使用字符数估计。
- 思考通常包含在输出内，缓存命中包含在输入内，累计时不会重复相加。同一次请求的重复/分段 usage 更新只替换快照，不重复累加。
- 未提供的字段显示“未知”；真实 0 显示 0。缺失或未完成的累计显示 `≥`，表示目前已知下界；不会把中断请求当成零消耗。
- 当前上下文的消息 JSON 字节数不是模型 token 窗口，512 KiB 百分比仅为客户端消息预算。服务的单次 prompt tokens 是实际处理的输入量，累计输入则包含多轮重复发送的历史。
- 模型窗口默认未知。可用 `--context-window-tokens` 配置已确认的当前模型上限，详情面板标记为“配置上限”；切换模型后清除该配置，避免沿用其他模型的窗口。
- `/clear` 清空上下文但保留当前进程的会话用量；重启后归零。审批弹出会关闭用量详情，确保操作预览不被遮挡。
- 默认请求 `stream_options.include_usage=true`。若服务明确报错不支持该字段，会仅移除此选项重试一次；其他错误不触发此兼容重试。也可用 `--no-stream-usage` 禁止请求用量，不影响已有字段的接收。
- 服务只在结束时提供 usage 的场景，用量会在结束时更新，不会用输出字符数伪造实时 token 计数。CLI 同样在 stderr 输出请求上下文与实际 usage。

内部 MaaS 已实测返回输入 619、输出 12（其中思考 7）、总计 631；缓存未报告时明确显示未知。用量数值不等于计费金额，当前未配置价格或货币估算。

## 外层调度与内层 Agent 循环

外层 TUI 始终处理输入、steer、取消和审批。内层依次执行：模型决策 → 解析/参数校验 → 权限检查 → 工具执行 → 回传真实结果 → 再次决策。

- 每次最多 1 个工具调用；允许不调用工具直接结束。当前优先使用文本 JSON 工具协议，接收端兼容单调用 DSML、Kimi XTML、021 标签及原生流式调用，统一经过校验。
- `parser.rs` 支持 Markdown JSON 代码块、少量外围解释，以及识别字符串/转义的括号匹配。普通讲解中提及 `tool_call`、`type:final` 或括号，不会被当成工具调用；文档标题、较长说明及明确标为示例的对象按最终说明处理。多个调用、调用数组、额外字段、错误参数和未知工具均拒绝执行。
- 协议或参数错误会把具体报错作为系统提示回传，最多 3 次自我修正（初次尝试 + 三次修正）。文件不存在等真实工具错误作为工具观察回传，不伪装成功。
- 工具请求必须完整接收并校验后才可能执行；SSE 断流、`length`/`content_filter` 截断不会触发工具。空正文与生成截断不会消耗 JSON 修正次数，也不会作为空 assistant 记录写回模型。
- 生成恢复会在请求副本中节选较早的大文件观察，明确标记省略内容，并保留最近一次工具观察和完整原始会话；不会凭节选伪造代码事实。请求仅包含一个开头 system 消息，客户端格式反馈合入其中并用 user 消息续接，兼容对消息顺序较严格的内部模型。
- 进度显示具体文件与读取行范围，每次工具完成只留一条记录。恢复失败时显示正文/思考字节数、finish_reason、服务提供的 token 用量和请求大小；未提供的数据明确标注未知。
- steer 会丢弃未完成的生成，废弃尚未执行的调用和待确认操作，带新指令重新决策。工具执行期间的中断会记录结果不确定、可能已有部分变更，后续需核实。
- 工具调用和真实返回以独立历史消息保存，不能用最终回答替代工具历史。用户取消后仍保留已经完成的观察。任务结束瞬间接受到的输入交接给外层队列，不静默丢弃。
- 模型流、状态、审批按 `run_id` 隔离；审批令牌仅对当前运行、当前操作生效。

工具请求格式（由模型生成，用户不必手写）：

```json
{"type":"tool_call","name":"read_file","arguments":{"path":"src/main.rs","start_line":1,"end_line":100}}
```

最终回答通常直接流式输出自然语言；需要展示 JSON 示例时可用 `{"type":"final","content":"回答内容"}`，客户端解包展示。工具 JSON 会缓冲至校验完成；模型若违反协议先输出解释，这些解释可能短暂显示，TUI 在确定为工具调用时会清除预览。

## 工具与权限

| 工具 | 参数与行为 |
| --- | --- |
| `read_file` | `path`、`start_line`（默认 1）、`end_line`（默认再读 200 行）；返回行号和 `next_line` |
| `list_dir` | `path`（默认 `.`）；返回名称和类型，不递归展开所有内容 |
| `grep_search` | `pattern`、`path`（默认 `.`）；Rust 正则搜索，返回路径、行号、匹配行 |
| `web_search` | `query`；经 `--web-search` 配置的 SearXNG 查询公开网页，免审批，返回至多 5 条标题/URL/摘要与至多 2 条即时答案 |
| `write_file` | `path`、完整 `content`；先展示全部旧/新内容的 Diff，等待 `[y/N]` |
| `http_get` | `url`；白名单内 HTTP(S) GET，DNS 预检后审批，返回 HTTP 状态、IP、类型、正文、重定向和脚本线索 |
| `execute_shell` | `command`；先展示准确命令、工作目录、隔离范围，等待 `[y/N]` |

只读工具无需逐次确认，进度在界面显示。默认读写范围为 `--workspace`（默认当前目录）；`--read-root` 可重复增加只读范围。用户明确输入的、存在的外部文件路径仅授予该文件只读权限；明确输入的目录路径授予该目录及其子路径只读权限，不授予兄弟目录权限。普通自然语言中的路径由模型主动调用只读工具，不再自动读取整份文件。

文件路径经规范化和范围校验，写入仅限工作区，禁止通过工具修改 `.git` 元数据。`write_file` 创建或替换整份文件；`edit_file` 用唯一的 `old_text` 替换已有文件中的一段原文，适合将长文件分步完成。两者都展示完整 Diff，使用目录文件描述符和 `O_NOFOLLOW` 防止符号链接将操作导向外部路径；审批后重新检查原文件快照，变化时拒绝覆盖；通过同目录临时文件原子替换。成功结果中的 `content_verified=true` 表示落盘字节已回读核对，`runtime_verified=false` 表示程序尚未运行验证。

TUI 审批使用独立深色底白字双线面板，明确展示工具、目标、尚未执行状态，以及完整命令/HTTP 请求或红绿 Diff。详情从顶部开始，↑↓、PgUp/PgDn、滚轮独立滚动，Home/End 到详情开头/末尾；批准/默认拒绝提示固定在面板底部，不随详情滚走。

TUI 审批时输入 `y` 后 Enter 才执行；`N` 或空 Enter 拒绝；其他文字视为 steer，旧预览失效。CLI 在非交互输入下自动拒绝高危操作；交互终端可以输入 `[y/N]`。模型的“用户已同意”不构成授权。

Shell 使用 Linux `/usr/bin/bwrap` 隔离：仅工作区可写，`.git` 只读，不挂载宿主 home，清空环境变量，无网络，设置执行时间及资源限制。Shell 的变更无法提前准确生成 Diff，审批展示命令和可影响范围，而不伪造预执行 Diff。缺少 Bubblewrap 或内核禁止命名空间时，工具报告失败，**不会退回无沙箱宿主 Shell**。当前开发环境的命名空间创建受到限制，已验证该拒绝路径。

## 预算与限制

- `--connect-timeout` 默认 10 秒；`--idle-timeout` 默认 120 秒，等待响应头或相邻网络块的间隔，每次收到数据重置。
- `--max-tokens` 默认 8192，显式给出每次生成预算（包含思考），避免依赖服务端未知默认值。token 上限导致的空正文或 `length` 截断最多独立恢复 2 次，预算按 8192→16384→32768 有界提升（不降低用户指定的更高预算）；恢复请求压缩较早的大段工具输出并携带截断草稿的覆盖范围，要求完整紧凑重写。
- `--max-steps` 默认 32，包含格式修正和生成恢复；`--run-timeout` 默认 600 秒，包含思考、工具和等待审批。
- 连续相同工具/参数最多执行 3 次；下一次会停止。每次 steer 重置该检测，整个任务仍受总步骤/时间约束。
- 上下文按序列化 JSON 字节粗略限制为 512 KiB，尚无 token 计数或自动压缩。超限请缩小读取范围或 `/clear`。
- `read_file` 当前只支持 UTF-8 普通文件，每次最多 1000 行、32 KiB 文本，文件扫描预算 16 MiB；不是无限制文件加载器。
- `grep_search` 每次扫描最多约 2000 个条目、16 MiB 文件总量，跳过符号链接、`.git`、`target`、`node_modules`，单文件最多 1 MiB，最多 200 条匹配；截断会标记。
- `write_file` 原/新文件各最多 256 KiB，保证预览完整。显式 `/read` 附件仍限制单文件 256 KiB、总计 512 KiB、最多 8 个文件。
- Shell 最多 30 秒，输出各最多 32 KiB。不支持交互命令；取消或超时不代表副作用被撤销。
- 暂不包含多节点熔断/故障转移、持久会话、自动上下文摘要或跨进程会话隔离。

## 验证

```sh
cargo test --locked
cargo clippy --all-targets -- -D warnings
cargo build --locked
python3 tests/tui_smoke.py
python3 tests/agent_smoke.py
python3 tests/mimo_smoke.py
python3 tests/deepseek_smoke.py
```

Python 测试使用本地模拟 SSE 服务，无需真实模型或密钥。TUI 测试若安装 `pyte`，额外校验滚动后的屏幕内容。Agent 测试覆盖串行只读调用、宽容解析、三次修正上限、多调用拒绝、审批/默认拒绝、审批后文件变化、steer、后续队列、取消记录、超时和沙箱失败时不回退。内部 `DeepSeek-V4-Flash` 已实测通过“主动 read_file → 工具结果 → 再次决策回答”。

### 本次内部模型实测范围（2026-11-18）

六个模型均完成过基础回答测试，未出现已知控制标记泄漏。这不代表所有工具任务已稳定：

| 模型 | 单文件工具闭环实测 |
| --- | --- |
| DeepSeek-V4-Flash / DeepSeek-V4.1-Flash | 实际 read_file 后回答，通过 |
| GLM-5.3 | 实际 read_file 后回答，通过 |
| 021SFM-236B-Thinking | 补上已观察到的工具标签格式后，实际 read_file 并回答 cli::run，通过 |
| Kimi-K3 | 基础回答及工具调用已验证；部分工具任务在等待服务响应头时超时，尚不能认定端到端稳定 |
| 021SFM-236B-Instruct | 仍出现调用与最终答案混杂、跳过读取的倾向；客户端会阻断而不是假称执行成功，尚不能认定工具遵循稳定 |

测试中的 60/90/120 秒上限用于暴露失败；正常运行仍默认 `--run-timeout 600`。协议兼容不能消除模型能力或 MaaS 服务延迟。详细 trace 能区分连接/等待响应头、已开始流式接收、通道解析、实际工具执行等阶段；不要把所有失败都归为 JSON 解析错误。

鼠标默认由 TUI 处理：从左侧输出区拖选，选区会被限制在左侧；右键打开应用内“复制选中内容”菜单，点击菜单项或按 Enter 复制。优先调用本机系统剪贴板工具（Wayland `wl-copy`、X11 `xclip`/`xsel`），不可用时才发送 OSC52，并明确提示终端可能禁用该协议。即使拖动到右侧栏才松开，也不会把柯基侧栏复制进去。

可用 /mouse 切换到终端原生鼠标模式，但终端原生跨行复制可能包含右侧栏。不使用 F2 切换。


## Xiaomi MiMo

官方文档：https://mimo.mi.com/docs/zh-CN/quick-start/summary/first-api-call

```sh
export MIMO_API_KEY="你的 MiMo API Key"
r-agent --provider mimo
r-agent --provider mimo --model mimo-v2.6-flash '介绍一下这个项目'
```

默认按量 API 地址为 https://api.xiaomimimo.com/v1，模型 mimo-v2.6-pro。采用 api-key 请求头与 max_completion_tokens，沿用 SSE、用量统计、单步工具协议、审批及模型熔断。/model 优先查询 /models；该接口返回404/405时展示配置模型及文档列出的 pro/flash 文本模型，不代表账号已获授权。

可通过 MIMO_MODEL、MIMO_BASE_URL、MIMO_FALLBACK_MODELS 配置默认值；--model、--base-url、--fallback-model 参数优先。MIMO_API_KEY 或 --mimo-api-key 提供密钥，也支持显式 --api-key。选择 mimo 时忽略 MASS_* 环境变量，防止跨服务沿用内部密钥和模型配置。保持默认 maas 则使用原 MASS_* 配置。

Token Plan 用户按官方文档使用专属地址和凭据，例如 MIMO_BASE_URL=https://token-plan-cn.xiaomimimo.com/v1。当前接入文本 Chat Completions，不包括语音和图片上传。

/model 菜单同时展示 MaaS、MiMo、DeepSeek 三个服务的模型（MiMo · / DeepSeek · 前缀区分来源）；选中后切换服务地址、独立凭据及连接池。切到 MiMo 需预先设置 MIMO_API_KEY，切到 DeepSeek 需 DEEPSEEK_API_KEY；可随时切回缓存的其他服务模型。

## DeepSeek

官方文档：https://api-docs.deepseek.com/

```sh
export DEEPSEEK_API_KEY="你的 DeepSeek API Key"
r-agent --provider deepseek
r-agent --provider deepseek --model deepseek-reasoner --show-reasoning '介绍一下这个项目'
```

默认 API 地址为 https://api.deepseek.com，不提供 DEEPSEEK_BASE_URL（指向其他兼容服务请显式 --base-url）；默认模型 deepseek-chat，可选 deepseek-reasoner。采用 Bearer 鉴权与 max_tokens，沿用 SSE、用量统计、单步工具协议、审批及模型熔断。

DEEPSEEK_API_KEY 或 --deepseek-api-key 提供密钥。选择 deepseek 时忽略 MASS_* 与 MIMO_* 环境变量，防止跨服务沿用内部密钥和模型配置。deepseek-reasoner 的思考经 delta.reasoning_content 流式接收，配 --show-reasoning 显示在标准错误；其严格 JSON 遵循偏弱，工具调用格式由客户端宽容解析与三次修正兜底，接入后建议先跑只读工具任务验证。

### 工具操作恢复与补偿

副作用工具执行前，r-agent 会在工作区 `.r-agent/operations.jsonl` 持久化操作意图；执行结束后持久化结果。启动时对未完成的 `write_file`、`edit_file` 按文件内容对账，其他工具的结果保持未知，不会自动重试。该日志包含写入文件的前后完整内容，权限为 `0600`，请按敏感数据保管。工作区 `.r-agent/` 已加入 `.gitignore`。

- `r-agent --workspace DIR --operations`：列出操作 ID、状态、工具和目标。
- `r-agent --workspace DIR --reconcile-operation ID`：按文件内容确认未知的 `write_file` 或 `edit_file` 操作结果。
- `r-agent --workspace DIR --resolve-operation ID succeeded`：人工确认外部操作已经成功；也可用 `not_applied` 确认没有产生副作用。仅用于无法自动对账的操作。
- `r-agent --workspace DIR --compensate-operation ID`：补偿一个已经成功的文件写入或编辑，恢复原文件内容，或删除该操作新建的文件。补偿有固定 ID `compensate:ID`，崩溃后先对账同一个补偿操作，再决定是否重放。

Shell 命令可能修改多个文件或执行任意程序，无法从引擎通用地推断结果或自动补偿。对此类操作，先对账并人工确认结果。HTTP 工具当前只有 GET；它也不具备远端幂等协议。不能把本地操作日志解释成外部服务的 exactly-once 保证。

## Plan 与 Autopilot

在 TUI 中输入 `/plan 任务描述`，r-agent 会生成并展示 DAG 计划，不会执行工具；计划节点和依赖需通过 DAG 校验，计划保存到工作区 `.r-agent/plan.json`，下次启动仍可使用。计划生成后会建议两个可用的 MaaS 模型。按 Enter 或输入 `y` 接受并启动；按 Tab 或输入 `n` 打开多选列表，用 ↑↓ 移动、Space 勾选、Enter 启动。也可以手动输入 `/autopilot 模型1,模型2`，跨提供方使用 `/model` 显示的完整名称，例如 `MiMo · mimo-v2.6-pro,DeepSeek · deepseek-chat`。每个节点使用独立对话并接收已完成依赖的结果；无依赖的节点最多并发运行所选模型数个，前置节点失败时后续节点不会启动。并发节点共享工作区，文件写入按原文件状态检查，拒绝覆盖并发变化。

Autopilot 自动批准一般工具调用。Shell 命令涉及 `rm`、`rmdir`、`unlink`、`shred`、`find -delete` 等删除操作时，仍需在 TUI 中输入 `y` 批准或 `n` 拒绝。Esc 会通知运行中的节点停止，并保存进度。没有副作用调用的失败节点等待 1 秒后最多自动重试一次；每个节点沿用 `--max-steps` 决策上限（默认 32），最多 8 次 Shell 调用；完全相同的工具调用连续重复超过 3 次会停止；写文件或 Shell 调用后失败的节点标为 `needs_review`，不会自动重跑。节点进度保存在 `.r-agent/autopilot.json`。停止后可用 `/autopilot resume 模型1,模型2` 恢复安全节点；如果存在 `needs_review` 或崩溃时仍为 `running` 的节点，先核实结果与操作日志，再用 `/plan` 规划剩余工作。

旧版 `autopilot.json` 没有记录节点是否存在副作用，新版不会从这类记录自动恢复。先核实工具操作和目标文件，再新建只包含剩余工作的计划。

## TUI 视觉布局

宽终端采用青色标题栏、左侧大幅彩色像素柯基和运行状态、右侧终端输出的双栏布局；窄窗口自动收为单栏。柯基素材保存在 `assets/corgi-coder.png`，终端绘制使用项目内置的半格彩色版本。模型选择、审批和用量面板应保持文字可读、操作可见。

## 任务级回归集（2026-11-24）

新增 `tests/agent_regression.py`：本地脚本模型、隔离工作区、trace/文件终态断言与 JSON 报告。首批覆盖假保存、假运行成功、DSML 修正、路径恢复、未确认操作、批量调用拒绝和会话续接。使用方法及评分边界见 [regression.md](regression.md)。

TUI 新增 `/perf` 导出当前 trace，或 `/perf 原文件 目标文件` 导出指定 JSONL；后台转换后显示结果路径。输出仅含阶段、时间、请求/工具关联元数据，省略对话正文与原始 SSE，可由 ui.perfetto.dev 打开。命令行 `R --perf 原文件 目标文件` 继续可用。

## 编排引擎分离
DAG 调度、重试、取消和结果检查移至独立 engine 模块，通过类型化事件对接 TUI。审批风险判定归入工具模块。Trace 行为保持现状。

## 派生任务权限
Autopilot 生成的节点输入与依赖输出不能扩大文件读取授权；历史 Autopilot 汇总也不作为授权来源。真实用户 steer 仍可授权。

## 元数据保护
文件工具禁止直接访问 .git 和 .r-agent；Shell 在可写工作区挂载后将这两个现存目录额外挂为只读。保留宿主只读和网络能力。

## 工作区变更锁
文件提交和 Shell 执行共享跨进程 flock，持锁期间重新核对文件快照；等待锁可通过丢弃 future 取消。只读和推理保持并发。该锁协调 R 管理的变更。

## 恢复日志校验
读取操作日志时完整坏行立即报错，仅忽略未完成的末尾残行并告警。文件对账仅将 NotFound 视为不存在，其他读取错误保持未知。日志禁止跟随符号链接。
## 接入 MCP 工具

R 支持通过 stdio 启动 MCP 服务并调用其工具。配置文件使用 `mcpServers` 对象，每个服务接受 `command`、可选的 `args` 和 `env`。以下配置使用仓库自带的测试服务，可以先验证接入链路，再换成实际服务的启动命令。

```json
{
  "mcpServers": {
    "fixture": {
      "command": "python3",
      "args": ["/home/yang/worksapce/r-agent/tests/mcp_fixture.py"]
    }
  }
}
```

将配置保存到 `~/.config/r-agent/mcp.json`（若设置了绝对路径 `XDG_CONFIG_HOME`，则使用其下的 `r-agent/mcp.json`）。执行 `R --mcp-tools` 确认列出 `fixture_echo`，然后直接启动 `R`，输入「用 fixture 的 fixture_echo 工具回显 hello」，检查参数后批准。`R -c` 续接已有会话时也会加载配置。路径按 `--mcp-config`、`R_AGENT_MCP_CONFIG`、用户默认配置的顺序选择。

每轮开始时握手并分页发现工具，模型通过 `mcp_call` 指定服务、工具和参数。R 将服务名和工具名限制在发现的目录内，并把服务返回的 JSON 交回模型。TUI 的 AUTO 模式和 Autopilot 自动批准 MCP 调用。CLI 和 TUI 的 MANUAL 模式逐次确认。调用中断或连接失败时会记录可能产生的外部变更，避免自动重放。

stdio 服务是以用户权限运行的本地程序，工作目录为 R 的工作区。自动发现仅使用用户配置目录。子进程继承少量运行环境变量，其余环境变量可在 `env` 中显式设置。当前接入范围为本地 stdio 工具，远程 Streamable HTTP、OAuth、资源和提示模板尚未实现。协议参考 [MCP stdio 规范](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports) 和 [工具规范](https://modelcontextprotocol.io/specification/2025-06-18/server/tools)。

Autopilot 的调研节点优先使用可用的资料查询工具。线上来源受限时，应报告来源和阻塞，按节点范围决定是否需要本机验证。每节点累计最多八次 Shell 请求，第九次作为未执行的工具结果回传，节点根据已有证据汇报，或以 `AUTOPILOT_BLOCKED` 标注未完成的目标。此后不再批准该节点的工具调用。

## 任务总预算
--task-timeout 默认 21600 秒，包含审批并由 DAG 节点共享；原无进展超时继续有效，且两类超时分别报告。--max-total-tokens 为可选服务 usage 阈值，达到阈值或结束请求缺少 usage 时停止后续请求；已发出的并发请求可能超过阈值，不代表严格计费上限。steer 不重置预算。

### 根目录搜索回归修复
实际模型多文件测试发现 grep_search 遍历 .r-agent 时导致整个根目录搜索失败。递归搜索现在跳过受保护运行时目录，显式搜索该目录仍拒绝；回归同时检查普通文件命中和内部数据不泄漏。

## 节点独立验收

新 `/plan` 节点包含 `kind`（`observe`、`artifact`、`run`）与冻结的 `acceptance` 数组。计划面板显示验收条件；文件交付必须有文件断言，运行任务必须有命令断言，不能仅用读取观察替代交付。

- `read`：指定工作区相对 `path`；必须有本节点实际 `read_file` 结果，展示的行段仍与磁盘一致。
- `file`：指定 `path` 和非空 `contains` 字符串数组；实际文件必须包含全部断言。
- `command`：指定准确 `command`、非空 `inputs` 文件/目录列表和 `output_contains`；Python unittest 可用 `min_tests`，必须大于零。只接受客户端记录的最近一次对应命令成功结果，不能用其他命令、旧成功结果或模型自述代替。测试计数必须达到下限且输出 OK。

例如运行验收：`{"type":"command","command":"python3 -m unittest discover -s tests -v","inputs":["app","tests","data"],"output_contains":["OK"],"min_tests":1}`。工具自动在共享变更锁内记录命令前后输入 SHA-256；执行期间或执行后的输入变更会使该证据失效。输出被截断时不作为完整运行证据。

模型最终回复先经过验收；缺少交付时进入有界修正，在同一节点继续实际操作。调度器在成功落盘前独立复核并保存验收凭据，复核失败不能放行下游。依赖启动、恢复与流程结束时再次检查凭据；失效结果标记 `needs_review`，后续节点阻塞。文件内容断言可对当前文件重新核实，读取/运行结果要求输入指纹保持有效。

进度格式升级为 3。旧计划仍可查看，但没有类型和验收条件的计划不能执行；旧进度不能按原 `succeeded` 自动恢复，需核实并重新 `/plan`。验收只读核查不执行额外命令；需要运行的命令继续经过现有工具审批、沙箱、日志与预算。单次验收最多 512 个输入条目、16 MiB 文件总量，不跟随符号链接，拒绝受保护目录。

验收范围由冻结条件定义，业务语义依赖具体断言与测试覆盖。本改动不调整 Trace 默认行为。

### 执行器固定规则与用户业务规则

执行器对 Python unittest 固定要求实际测试数至少为 1，即使规划模型省略 min_tests 也不能以零测试退出码 0 过关。用户可提高数量下限。对应命令最新一次失败、截断输出、输入指纹变化、缺失交付物均由客户端拒绝，修改最终回答措辞不能改变判定。

`--acceptance-file /path/to/rules.json` 在启动时加载一次用户规则，随后冻结在客户端配置中。格式为 `{"nodes":{"verify":[{"type":"command","command":"python3 -m unittest discover -s tests -v","inputs":["app","tests"],"min_tests":3}]}}`。指定节点 ID 必须存在，客户端合并规则，模型不能删除、降低或改写这些要求。规则文件应放在工作区外便于维护；运行中修改原文件不改变已加载规则。

`json` 验收提供确定性的业务值核对，例如 `{"type":"json","path":"report.json","pointer":"/total","equals":"203.53"}`，会解析实际 JSON 并按类型比较，数字 203.53 与字符串 "203.53" 不相等。用户可据此固定有效条数、金额、状态或数组内容，避免仅依赖模型生成的内容片段断言。

## TUI Markdown 显示

助手正文默认通过 pulldown-cmark 解析为 ratatui 样式行，支持标题、粗体、斜体、删除线、行内代码、围栏/缩进代码块、引用、有序/无序列表、任务复选框、链接和 GFM 表格。代码块显示语言标签并保留缩进，内容不再解析行内 Markdown。链接同时显示目标地址，图像只展示替代文字和地址，不加载远程资源；HTML 作为文字展示，终端控制字符继续过滤。

中文表格按 Unicode 显示宽度对齐；表格超出窗口宽度时改为逐字段显示，保留全部值。流式未闭合代码围栏可即时显示，正文软换行保持为终端换行。按正文内容和输出区宽度缓存渲染结果，窗口改变时重新排版。

会话和模型历史保留原始 Markdown，仅 TUI 显示层应用样式；已有会话恢复后也可渲染。鼠标选取复制显示后的文字。单次 CLI 的 stdout 继续输出原始 Markdown，便于重定向保存。审批 Diff、命令预览和思考通道继续使用各自的显示格式。

## 工具网络策略作用域与日志搜索

HTTP 域名白名单只适用于 `http_get`，不能推导为 Shell 的全局网络限制。系统提示与拒绝结果明确区分这两者：在用户已要求获取源码时，模型可请求沙箱内的 Git 命令，客户端仍按当前模式审批。用户明确禁止联网、拒绝具体操作以及沙箱失败，仍禁止通过改用其他工具规避。

`grep_search` 的目录搜索跳过工作区默认 `r-agent-trace.jsonl`、默认 `r-agent-perfetto.json` 和本次配置的 Trace 文件，返回 `skipped_runtime_files` 数量。普通项目 JSONL 不按扩展名排除。显式指定日志文件的搜索以及 `read_file` 仍可用于诊断；路径权限照常校验。自定义 Trace 的相对路径按进程工作目录解析，与实际 Trace 写入位置一致。本改动不调整 Trace 开关、内容记录或启动清空行为。

### 按失败类型恢复（2026-11-27）

生成失败独立区分空正文、思考耗尽、正文截断、异常输出和请求超时。空正文/异常输出切换未失败的备用模型；token 上限导致的思考耗尽或正文截断同时提升输出预算。协议先修复一次，第二次错误切换。切换不清空本轮恢复计数，不回到已失败模型。有效截断最多保留16384字符草稿，下一请求结合权威工具历史重写完整紧凑回答，不执行截断调用。

生成恢复共用两次，失败请求累计时间按单次生成上限的两倍计算并限制在240-1200秒；已报告输出上限按本轮8K→16K→32K的实际预算求和。工具协议修正和模型切换使用独立计数，不再耗尽截断恢复额度；每次生成恢复也清零旧的协议修正次数。模型输出 `{"type":"read_file","arguments":...}` 这类精确双字段简写时，解析器归一化后仍进入同一工具白名单、参数校验、权限及审批链。每次成功解析出合法调用或最终回答都开启新的协议健康周期，清除更早阶段的临时模型拒绝；后续备用模型再次失败时，已进入新健康周期的主模型可作为最后一个回环候选，避免长任务在取得大量有效进展后耗尽模型池。正常工具工作的耗时不计入失败时间。流式异常检测提前取消，异常正文不进入权威历史。网络状态码/服务故障继续由现有端点池退避处理，工具失败保留真实结果供下一步修正。

恢复请求也节选较早助手长文及 Shell 长输出，保留用户要求和工具结果元数据，不改权威记录。异常判定仅使用高置信度控制标记、连续八行相同长文本、长文本中超过5%的替换字符；多语言不判异常。客户端在流式正文进入预览前检查，命中取消请求，避免异常正文回灌。

### 源码阅读完成门槛（2026-11-27）

明确的“阅读代码/读源码/代码审查/read source/code review”等用户要求触发本任务源码门槛，steer 同样生效；工具文本与模型输出不能触发或撤销要求。“只看文档”等任务不自动强加。目标取用户显式现存绝对路径，无路径则延用最近用户目标或当前工作区。初版使用保守的源码后缀列表，排除构建、vendor、日志和文档；不声称覆盖所有自然语言表达和语言类型。

read_file 结果记录行段内容 SHA256。完成时执行器经同一只读路径策略重新读取原行段，比较哈希，拒绝失效证据。只接受本任务目标源码的实际读取，Shell/grep 不作为阅读证明。回答至少包含一个有效路径:行号，所有此格式的源码引用必须被有效读取覆盖；不能据此证明结论语义正确。未满足门槛的正文在验收前不展示。真实目标源码读取失败后才允许 SOURCE_REVIEW_BLOCKED:，它表示阻塞而非完成凭据。验收不通过与协议错误分开，最多四次修正，不因缺证据换模型。

p9 真实审查验证发现 basename 引用误拦截，现允许在本任务已读目标中唯一解析的路径后缀；同名歧义必须补全路径，失效文件不从歧义集合移除，避免把过期证据误指向另一文件。行号及行号范围都要被有效读取覆盖。模型池实际选中的模型通过类型化事件传给恢复策略，避免将端点故障转移后的生成错误归因给原请求模型。

### 流式工具输出（2026-11-30）

增加独立的 ToolOutput 事件，首个接入工具是 execute_shell。执行器并发排空 stdout/stderr，读取到字节即发出显示事件，不等待换行或进程结束；跨块 UTF-8 字符保留到完整后解码。每个通道保持原32 KiB保存上限，超限明确提示并继续排空，避免因提前关管道导致子进程 SIGPIPE 或阻塞。原有 Bubblewrap、审批、超时、取消及命令输入快照不变。

Agent 在执行等待中同时处理控制输入和日志事件，结束时排空已产生事件；流式日志刷新 idle 进度。CLI 向 stderr 实时刷新工具日志，stdout 保留模型回答；TUI 用独立的纯文本区域显示，并覆盖 Autopilot 节点。显示日志与最终工具结果分离，不因模型 Reset 清空，不将增量日志作为完成证据或重复写入模型历史。取消/超时保留已显示部分，但仍记录失败或结果不确定。会话保存 tool_output，旧会话缺字段时默认空；每轮显示日志最多128 KiB，超限提示一次。

Trace tool_output 遵循现有 content_enabled 开关：元数据模式仅记录工具名、通道和字节数，正文模式才记录日志。当前启动入口沿用既有完整 Trace 默认行为，本次不调整。运行程序若自行缓冲仍需 flush，例如 Python -u；客户端不擅自修改命令或借助宿主执行绕过沙箱。

验证：171个单元测试与严格clippy通过。p9 使用安装后的 R + DeepSeek-V4.1-Flash 实际运行8秒Shell测试，三个日志事件间隔约4秒，首条stdout早于最终结果8006ms；stdout/stderr分开展示，退出码0，run_end.error=null。证据见 /tmp/r-agent-p9-streaming-result.json。

### DAG 结构化状态（2026-11-30）

节点最终回答继续作为 UI 总结，不能再作为下游输入。Plan.Node 新增 outputs 和 inputs：outputs 将具名输出绑定到工作区 JSON 文件的 JSON Pointer，并声明 string/number/integer/boolean/object/array/null 类型；inputs 将本地输入名绑定到直接依赖的具名输出，规划阶段检查边存在、输出存在及类型一致。字段缺失和数字字符串不做类型补全或隐式转换。

示例：生产节点声明 `"outputs":{"total":{"path":"report.json","pointer":"/total","value_type":"integer"}}`；消费节点声明 `"depends_on":["producer"],"inputs":{"amount":{"node":"producer","output":"total","value_type":"integer"}}`。执行器从实际文件提取42，下游收到 JSON 数字42，而非从总结猜测。业务语义仍由原有 acceptance 校验；类型正确本身不等于业务正确。

Agent 在最终回答前检查输出文件、Pointer 和类型，允许本节点修正实际文件。调度器独立复验后写入 NodeProgress.data：节点ID、结构化输入/输出、冻结输出合同、源文件指纹和上游版本摘要。下游使用客户端注入的 dag_inputs 工具结果（不可调用、视为环境数据），用户任务与上游数据分离，防止把输出字符串当作授权指令。没有具名输出的旧计划仍传递空 outputs 和验收文件元数据，不退回自然语言。

源文件最多1 MiB、每节点输出最多64 KiB、单次依赖输入最多256 KiB；超限明确失败，不截断业务值。JSON Pointer 支持 RFC6901 的 ~0/~1 转义。写入及验收的既有路径、沙箱、审批与快照规则保持有效。调度前、节点完成、恢复和整图结束时检查上游版本和输出指纹；祖先变更会使下游状态失效，即使下游文件本身未变。

进度 schema 升至4，不升级程序版本。旧计划中未声明 inputs/outputs 的字段默认空对象；旧进度缺少结构化来源，拒绝直接恢复，不把旧总结迁移成可信数据。新进度保留可恢复的原始 JSON 类型及依赖版本。

验证：四节点 fan-out/fan-in 集成测试先故意写入字符串"42"，验证类型门槛会要求修正为数字42；下游分别计算43、44，汇总87。模型总结故意写入999也不进入下游。测试覆盖有效恢复不调用模型、祖先结构化值变更使整条消费链失效、未知/运行中/旧版状态在任何模型调用或进度覆写前拒绝。p9 使用真实 /plan 和双MaaS模型执行相同DAG，四节点全部 succeeded，输入快照及最终输出{"total":87,"ok":true}通过核对；证据位于 /tmp/r-agent-p9-structured-result.json。规划提示也改为 JSON 数据优先使用语义验收，避免把序列化空白误当业务值。

最终检查：177个单元测试、13条工具回归、5条恢复回归和严格clippy通过。p9 重启新版本 R 后执行 /autopilot resume，四节点结构化状态复验成功，未产生新的推理请求。

### Trace 改进1：执行层级（2026-11-30）

Trace v3 增加 workflow_id、node_id、attempt_id、span_id 和 parent_span_id。DAG共享写入器，各节点尝试拥有独立作用域与请求计数，phase snapshot仍冻结原关联。普通单轮保留run/request/tool标识，无DAG字段为null。四节点并行集成检查不依赖Prompt反推身份。w3:pA执行层级隔离测试及真实执行器的四节点集成测试通过。

### Trace 改进2：独立验收（2026-11-30）

验收批次独立span和verification_id；逐项记录检查开始/通过/失败、check_index、类别、路径、Pointer和耗时，批次结果记录指纹。捕获源文件失败也关联到具体检查。Agent final门槛和调度器独立验收分别以agent_final/executor标识，结构化输出提取另记outputs_verification事件。元数据模式不记录预期业务值。w3:pA验证JSON字段失败→修正→通过及元数据裁剪。

### Trace 改进3：结构化数据因果（2026-11-30）

inputs_bound记录输入绑定、上游版本和数据摘要；outputs_committed仅在验收及进度保存成功后记录输出合同与指纹。业务值仅正文模式记录，元数据模式保留SHA256。恢复、调度和最终复验记录dependency_invalidated及影响节点。w3:pA四节点验证得到4次绑定、4次提交及祖先变更后的4次失效；保留 /tmp/r-agent-trace-step3/structured.trace.jsonl。

### Trace 改进4：整图生命周期（2026-11-30）

记录planning_started/finished、plan_created、workflow_started/finished、node_ready/waiting/started/finished、重试和resume_skipped；取消或scope异常退出由RAII结束事件标记interrupted。Perfetto按Workflow分组、节点分泳道，保留层级关联。w3:pA验证整图结束、四节点生命周期、恢复和取消作用域；证据 /tmp/r-agent-trace-step4/structured.trace.jsonl。

### Trace 改进5：存储边界与跨启动留存（2026-11-30）

写队列同时限制256项与32 MiB，入队不阻塞；过载明确标记记录不完整并由现有检查报错，不静默丢弃后宣称完整。单文件128 MiB上限，flock等待250ms、刷新等待2s；异步路径使用spawn_blocking同步，不占tokio工作线程。关闭写线程等待有界，异常I/O不能无限挂住退出。整图最终诊断失败单独向UI报告，不改写已持久化节点结果。

默认新启动先将旧文件归档到工作区.r-agent/traces/，新文件独立inode，已有写入者不会被截断。保留0600、拒绝路径链接和归档目录链接；不修改完整内容默认开关。归档保留，不自动删除，尚未设置全局历史磁盘配额。w3:pA验证字节队列压力、单文件限额、锁超时期间事件循环仍可响应及旧日志留存。

### Trace 改进6：回放判定边界（2026-11-30）

请求记录恢复计数和执行合同；协议/生成恢复记录机器可读动作及止损原因。离线回放复用线上生成分类，不完整、空正文、异常生成、预算截断不能产生可用动作。回放保留关联的线上解析/验收/恢复判定，区分离线候选动作和线上接受结果；execution_allowed始终false，既不执行工具也不重跑文件验收。缺失上下文保持null，不伪造完整工作流复现。w3:pA通过异常/不完整/缺证据测试及真实旧Trace的CLI回放。

### Trace 改进7：执行摘要（2026-11-30）

R --trace-summary 文件.jsonl离线输出Markdown，追加--trace-summary-json输出结构化JSON。摘要按Workflow/Node汇总状态、模型、尝试、耗时、验收通过/失败、恢复原因及阻塞根因。服务用量按request_id去重，保留已报告小计和覆盖率；未知不填0。业务失败与日志完整性分开，缺生命周期或截断明确标记不完整。读取上限单行20 MiB、文件256 MiB，排除对话与SSE正文。

调度结束会自动原子导出同目录*.summary.json和*.summary.md（0600），TUI保留路径；导出失败独立报告，不改写节点结果。计划生成和执行使用plan摘要关联。w3:pA验证用量去重、阻塞根因、正文排除、半截日志及四节点实际执行器摘要。

最终端到端验证：w3:pA的新R实际生成两节点计划并用DeepSeek执行seed=42→consume=43；计划/整图各1对开始结束、2对节点开始结束、4次验收通过、2次输入绑定与输出提交。自动摘要完整，planning与execution的plan_digest一致；证据 /tmp/r-agent-trace-live-proof.json，摘要 /tmp/r-agent-trace-live.summary.md。生命周期span额外冻结，避免规划请求改变结束事件的父作用域；w3:pA专门测试通过。全套183个单元测试、13条工具回归、5条恢复回归和严格clippy通过。

摘要导出额外核对当前文件中存在预期workflow_id；并发新启动切换默认路径时不会误导出另一任务的摘要，而是明确提示读取归档。该保护与生命周期冻结均在w3:pA补充验证。

### 命令前缀补全修复（2026-11-30）

原菜单在输入/后的第一个字符就关闭，导致/m没有提示。现在命令菜单按输入前缀持续筛选，/m显示/model与/mouse；退格重新筛选，粘贴同样触发，空白参数或无匹配时关闭。Tab只填入选中命令，不执行；Enter复用原命令分发与审批守卫。菜单长度、绘制与选择共用同一匹配列表，避免筛选后索引错位。

w3:pA恢复原会话后实际输入/m，确认两个候选可见并保留该输入供查看。184个单元测试、完整TUI PTY冒烟和严格clippy通过，已安装新R。

### /review：独立节点审查 DAG（2026-11-30）

`/review`审查当前工作区，`/review src`、绝对路径或带引号的路径可审查任意现存目录/文件。审查 DAG 固定目标所在目录为只读源码根，报告默认写入 `/tmp/r-agent-review/<run>/`，不污染被审查仓库。客户端确定性构建四个Review节点：review_performance、review_functional、review_architecture互无依赖且默认用当前模型的三个独立worker并行；review_synthesis必须等待三者验收成功，通过具名Object输入绑定取得完整报告，随后交叉核实、去重和排序。每个worker独立历史、节点身份、输出合同、审批及Trace；不是同一模型回合内的角色模拟。命令直接启动，不增加模型确认步骤，支持原有停止及/autopilot resume。

维度使用不同报告合同：性能需resource/mechanism/validation_plan，功能需scenario/expected_behavior/observed_behavior，架构需boundary/coupling/consequence。所有发现必须有严重性、置信类别、影响、建议及实际read_file覆盖的证据行；所有reviewed_files也须有真实读取。汇总source_ids引用真实上游维度:id，每条上游发现必须且只能保留/合并一次或有理由驳回，不能静默丢弃或伪造来源。

每个worker启动前，执行器独立预读最多6个冻结文件的前200行，真实read_file结果进入该节点历史并留下review_source_prefetched事件；超出部分仍需worker继续读取。专用submit_review接收结构化report对象，由执行器固定落盘路径，复用Diff、原子写入及操作日志，减少嵌套JSON字符串造成的协议错误。提交前拒绝错误维度、伪运行状态及普通节点伪造上游来源；普通节点不适用的source_ids可省略并按空数组处理，汇总仍强制有效非空来源；嵌套字段错误定位到report.findings[index]，避免修正时把finding字段错放到根对象。

Review执行器只允许冻结范围的读取与当前节点JSON报告写入，禁止Shell/MCP/网页工具、源码写入和其他节点报告写入；AUTO/Autopilot不绕过。目录grep仅扫描冻结清单。输出在review-reports/独立运行目录/下；报告最多24KiB，每维最多12项发现。开始时冻结最多128个文件/8MiB，跳过构建产物、隐藏目录和旧审查报告；报告记录范围计数、截断、实际读取清单及保守的行覆盖标志。节点完成、调度依赖、恢复和整图完成重查源码指纹，源码变化则旧结论失效。

汇总指令要求合并重叠发现、短句和紧凑报告，避免重复上游全文耗尽生成预算；原有生成超时止损和来源完整性检查继续生效。

初版为静态审查：analysis_mode=static、runtime_verified=false，必须保留限制说明，不把推断说成已运行的测试或性能测量。类型/证据/来源校验不保证分析语义正确；缺陷置信区分code_evidence与needs_runtime_validation。最终UI保留规范JSON报告路径与覆盖信息，Trace记录review_verification以及模式，旧普通Plan的review字段默认None。

DAG运行时Enter或/steer补充要求会发送给当前活动节点；节点切换时无可用控制通道则保留输入并明确提示，不再静默丢弃。不会改变冻结的工具边界与验收规则。

验证：191项Rust测试、严格Clippy、13项Agent回归、5项恢复回归和PTY TUI冒烟通过；并发mock使用三方Barrier证明3个独立请求同时就绪。Herdr w3:pA使用MiMo在双文件Python缓存服务上完成4/4节点，10条上游发现逐条核对后合并为6条，源码SHA256保持一致；断点恢复重新核验并跳过3个已成功节点。实测也覆盖了错误报告拒绝、长报告120秒止损及紧凑汇总恢复；本轮MaaS DeepSeek复杂JSON协议输出仍不稳定，不能宣称所有模型均通过。

### 恢复止损跨调度层传递（2026-12-01）
生成恢复耗尽或无健康模型返回类型化Stop错误，Outcome携带retryable=false；DAG不再因无副作用而重启已终止的生成恢复。普通可重试失败仍保留原有有界重试。

### 生成超时分层（2026-12-01）
增加generation-timeout（默认600秒）和generation-idle-timeout（默认120秒）：前者限制单次总生成，后者只由非空思考/正文刷新，心跳或usage不算进展。网络响应头/数据块超时及任务总时限继续生效。持续输出不再在120秒固定截断。

### 副作用与报告恢复（2026-12-01）
Outcome记录执行器实际开始的写入/Shell/MCP操作，审批拒绝或准备阶段失败不再被工具名称误判为副作用；开始后失败仍保守视为可能变更。审查节点最终生成失败时，调度器尝试完整独立验收已有报告；只有源码、来源、输出与依赖版本全部通过才复用，不覆盖用户取消。

### 工作流补充要求持久化（2026-12-01）
steer在广播前按冻结计划摘要持久化，后续节点和恢复执行会注入完整补充要求。保存失败保留输入；明确提示已完成节点没有按新要求重新审查，避免虚假覆盖。最多64条、每条16KiB。

### 审查范围相关性（2026-12-01）
枚举和预读优先Git未暂存、已暂存及未跟踪源码，然后优先变更所在模块的相邻文件。Git使用NUL分隔路径，禁用外部diff；非Git工作区回退确定性目录顺序。现有128文件/8MiB预算和截断标志保留。此阶段尚不是调用图分析或自动多批全仓覆盖，相关模块选择是目录启发式。

### /review补全交互（2026-12-01）
命令列表选择/review或Tab补全只填入`/review `，不会直接启动审查，用户可继续填写路径。再次Enter提交；未填写路径时审查当前工作区。

### 故障原因保留与冷却调度（2026-12-08）

针对三审查节点遭遇 HTTP 429、随后被“报告未提交”覆盖的实际故障，执行器保留最初的执行错误。已有报告仍可通过完整独立验收恢复成功；恢复验收不通过时只记录次级错误，不替换原始失败，取消不触发成功恢复。

模型池用类型化 Unavailable 将最早重试时间传给 Agent Outcome 和 DAG。HTTP 429/5xx 的 Retry-After 支持秒数和 HTTP 日期；服务端等待时间进入共享模型冷却状态，缺少该头时继续使用原有三次失败/60 秒熔断。调度器用每节点唤醒时间代替主循环 sleep，冷却等待不占 worker、不消耗新的节点尝试，也不阻塞其他节点完成。启动前重查共享池，避免另一个 worker 刚触发熔断时浪费最后一次尝试；多个已选配置中优先使用当前可用配置。等待支持取消并受任务总时限约束；副作用未确认的节点仍禁止自动重试。

摘要区分逻辑模型请求、实际 HTTP 尝试和冷却跳过，按 attempt 累计耗时，兼容旧 trace 的 run_end。HTTP 状态、模型和 request_id 保留为最初观测错误，后续冷却单独展示；原有 blocked_by 继续标明受影响的依赖节点。最初观测错误是证据入口，不证明服务端限流的具体原因，不将不同模型的 429 自动判为同一账户额度故障。正文与密钥不进入新的摘要字段。

这对应训练 HANG/collective 诊断中的“最初异常与受影响 rank 分离、等待与执行分离、恢复后验证”的方法。后续训练诊断接入可复用现有堆栈/通信采集器提供只读证据；本轮仅改进 r-agent 自身诊断与恢复，没有接入或操作训练集群。

新增本地脚本服务故障注入：三个节点同时 429 后恢复、持续 429 保留原因并阻塞 synthesis、冷却期间取消、等待超过任务期限；另覆盖 Retry-After 两种格式、模型冷却范围及旧 trace 的次数/耗时归因。

验证：217 项 Rust 测试、严格 Clippy 和 13 项客户端回归通过。Shell 流式案例在外层受限沙箱中无法创建 Bubblewrap 命名空间，改在允许命名空间的环境单独重跑后通过，未放宽产品沙箱策略。重新分析原故障 trace：DeepSeek 为 7 个逻辑请求/4 次 HTTP 尝试/3 次冷却跳过，Kimi 为 6/3/3；原性能节点遗漏首轮尝试的 63ms 修正为约 6.9s。验证只调用本地脚本模型。

MaaS 默认使用 auto，在推理前读取同一端点的 /models，按返回顺序选择主模型和备用模型。进程内共享清单缓存，请求时超过 60 秒即刷新；/model 强制刷新。刷新失败时可沿用上次成功的清单。显式模型和备用列表分别覆盖自动选择。遇到模型级 401、403、404 或限流时，当前请求尝试下一候选，按 Retry-After 或默认 60 秒冷却。

MaaS 自动选模优先非 thinking/reasoner 的 Flash 候选，同等级保留服务清单顺序，显式模型继续优先。单次生成默认绝对时限由 600 秒改为 120 秒，仍可显式设置 --generation-timeout。

2026-12-10 的 trace 显示，021SFM-236B-Instruct 在一个完整工具调用后持续拼接不同 final JSON，达到 8192 tokens 后客户端将无效响应复制为草稿，并扩大到 16384 tokens。流式阶段只有相同短 final 的重复检测，正式协议校验依赖流结束；HTTP 成功后生成失败也未进入共享健康状态。

修复在共用 API 的正文适配之后检查单对象边界。完整 final/tool_call 对象后出现非空白内容即提前中断，禁止执行其中工具或把异常响应用于草稿重写。生成异常、断流和绝对超时将实际模型冷却 60 秒，自动选模考虑此状态。共用 API 包含生成绝对时限，覆盖普通对话、计划生成和诊断入口。撤销问候及能力问句的固定回复，产品内置诊断能力说明加入系统上下文，普通问题继续由真实模型回答。

验证：230 项 Rust 测试通过。13 项客户端脚本回归全部通过（Shell 流式用例在支持 Bubblewrap 命名空间的环境单独重跑）。故障注入在多对象响应后保持连接，客户端约 0.05 秒内切换备用模型，没有执行混合响应中的写入，也没有复制异常草稿。真实 MASS 测得问候约 4.7 秒，普通技术问题约 5.8 秒，诊断能力查询约 21.3 秒，均由实际模型回答。严格 Clippy 仍被已有火焰图解析处的 regex_creation_in_loops 和 uninlined_format_args 两项告警阻塞。

模型均可用时，自动主模型与自动备用队列将 021 系列放在其他系列之后。排序依次考虑冷却状态、021 系列、思考型与 Flash，同级保留清单顺序。显式指定的主模型和备用模型顺序继续优先。

专用诊断恢复与火焰图证据读取修复：诊断请求启用单 JSON 对象响应格式。模型侧 read_evidence 对 flamegraph 材料返回按函数观察序号分页的结构化证据，并标注坐标系；CLI 原始证据读取保持原有语义。初始证据最多96项，过滤旧诊断中从SVG绘图脚本提取的文本片段。无效流、超时或断流记录拒绝事件并最多恢复两次，异常文本不写入模型历史；候选与证据引用继续严格校验。指令明确反证缺失时 counters 使用空数组，说明进入 missing，finish 必须同时包含 hypotheses 与 next_checks。

验证：232 项 Rust 测试通过；诊断 CLI 回归5项通过，Bubblewrap成功用例因外层命名空间限制跳过（该未修改路径此前已在外层沙箱之外验证）。真实 hang_20261106_224727.svg 成功解析67个函数节点，模型经过两次被拒绝的提交后完成5个候选原因报告，状态 diagnosed_unconfirmed，last_error 为空。结论仍需训练现场日志、拓扑与设备状态验证。

### Plan 模式先澄清需求（2026-12-14）

原先 `/plan 任务描述` 直接进入只允许输出 DAG JSON 的规划器，模型没有提问或等待补充信息的机会。现在先进入独立的需求澄清阶段，模型返回需求摘要与每轮最多5个关键问题，围绕目标、范围、约束、交付物和验收标准询问；已明确的信息不重复追问，用户授权自行决定的常规细节可提出并标明默认方案。信息充分时展示摘要，用户回复「确认」（也支持「确认生成」、y、yes）后才生成 DAG；继续补充或纠正会重新评估需求。

TUI 在问答期间显示 PLAN，普通回复、绝对路径文本和 `/steer` 内容进入当前澄清对话；完整原始需求、问题、回答及确认摘要一起传入 DAG 规划器。澄清阶段不保存可执行计划或出现启动模型选择。DAG 生成后的保存、验收规则和 Autopilot 模型选择沿用原流程。明确调用技能或 `/read` 则转入对应普通 Agent 流程。

澄清失败保留对话，可回复「重试」；生成计划失败仍可再次确认重试。请求期间提交的补充输入保留在输入框。Esc 退出澄清并隔离过期响应，`/clear`、新 `/plan` 或 `/review` 清除旧草稿。澄清草稿只在当前进程保留，恢复会话可查看问答展示记录，但需要重新 `/plan` 才能继续澄清。

验证：新增本地 SSE 模型端到端测试，覆盖无效摘要拒绝、两轮提问、需求摘要确认、完整对话传入最终 DAG 请求，以及生成前不保存计划；另覆盖生成期间输入保留、绝对路径回答、纠正需求重新澄清、取消、清空和过期响应隔离。全部234项Rust测试通过。严格Clippy被 `src/diagnose/analysis.rs` 原有的 `regex_creation_in_loops` 和 `uninlined_format_args` 两处告警阻塞。

最终串行全量测试234/234通过。并行复跑曾触发原有审查429回归用例的时序失败（预期 failed，实际达到任务时限后 stopped），该用例单独复跑通过。仅对上述两项既有Clippy告警使用命令行豁免后，全部目标检查通过，无新增告警。

### Plan 澄清逐题展示与进度（2026-12-14）

需求问题改为每次只展示一道，正文与状态栏显示当前题号和总题数，例如「第 1/3 题」「等待回答第 1/3 题」。模型先生成当前可确定的问题清单，客户端保留队列；提交当前回答后，立即展示队列中的下一题，未展示的问题不提前写入模型对话。每个问题和对应回答按顺序进入最终规划上下文。

当前清单全部回答后再请求模型检查信息完整性。仍需追问时，明确显示追加数量和新的总数，并累计编号，例如先答完2题、追加1题后显示「第 3/3 题」；信息充分时显示已回答数量和需求确认摘要。取消、清空与重新规划同时丢弃问题队列和进度。端到端测试覆盖一次仅显示一个问题、逐题推进不发起模型请求、追加问题累计编号、全部回答后的摘要确认及问题与回答的交替顺序。

### 澄清末轮 JSON 生成失败恢复（2026-12-14）

通过 Herdr 读取 `w3:pG`：用户以 `/plan 什么是transformer` 开始，依次回答「技术原理」「搭建模型」「需要对比」，第三题后出现 `expected value at line 1 column 1`。会话保存了题目和回答，但该澄清入口当时没有开启 trace，未保留原始模型响应，无法进一步确定正文内容。代码只在 system 提示词中约定 JSON，未启用已有的 API JSON 响应格式，并且首次反序列化失败就结束本轮。

澄清和 DAG 生成现在显式设置 `response_format: json_object`。澄清请求在完整问答后再次声明返回结构，避免在最后一题后直接讲解原始问题。对非 JSON、空正文、工具调用、截断及无效摘要/问题结构，最多执行两次格式修正；保留全部真实问答，不将无效响应追加到历史或问题队列。请求本身的网络/服务错误继续交给现有 API 层处理。恢复耗尽时报告实际生成诊断和已保留问答，用户可重试。

澄清入口接入 trace 生命周期和 `clarification_rejected` 元数据事件；默认只记录次数、长度、finish_reason、实际 usage 等诊断，不包含用户问答或错误响应正文。详细正文仍由显式 trace-content 控制。

端到端回归覆盖连续三次无效响应后保留对话、末题非 JSON 自动修正成功、所有请求均携带 JSON 响应格式、无效响应不进入恢复请求，以及默认 trace 不泄露问答正文。修复不会热更新已运行的 R 进程。

### Plan 澄清编号选择与自定义回答（2026-12-14）

每个澄清问题现在使用结构化对象 `{"prompt":"问题","options":["选项一","选项二","选项三"]}`，客户端验证每题恰有3个非空且互不重复的选项。问题仍逐题展示并保留当前题号与总数，下面列出编号1、2、3及独立的「4. 自定义」入口。

输入1/2/3提交对应选项正文，写入后续模型上下文；界面仍保留用户输入的编号。可直接输入文字作为自定义回答，或输入4进入自定义填写状态，下一次提交按原文处理（包括纯数字）。选择自定义本身不增加答题进度，也不向模型提交“4”；无效数字编号保留当前输入与题目，并提示重新选择。切换下一题时恢复编号选择状态。

回归覆盖编号映射到最终规划上下文、逐题选项展示、无效编号不推进、选择自定义不推进、数字自定义答案原文传递及选项结构校验；格式修正提示同步使用新的问题结构。

### 文档节点被运行声明误判与节点备用模型（2026-12-14）

读取 Herdr `w3:pG` 的执行结果及 workflow `1406770-1797231730185-6` trace：五题澄清和12节点DAG生成均成功。节点n1真实写入 SPEC.md（10188字节），客户端文件验收已通过；随后最终说明中的「明确排除：论文综述体系、可运行的端到端训练脚本、benchmark 实测」被关键词规则误判成未经验证的运行成功声明，导致额外请求Shell。后续两次DSML calls未闭合，最后模型返回空正文；n1因已有写入进入needs_review，其余节点被依赖阻塞，并非12个节点分别执行失败。

运行声明检查现在按分句识别否定/排除语境，不再把不要求、明确排除或不能保证运行当作成功声明；逗号或「但」后的独立肯定声明仍要求真实运行证据。保留没有运行记录时拒绝「页面可以正常打开」等既有保护。

调度器为每个节点补入本次已选模型中的可兼容备用模型，仅限相同provider、规范化端点和凭据，不跨提供方转发模型名或凭据；既有备用顺序保留且去重。避免选择两个worker却让串行首节点在空正文后因没有备用而直接停止。恢复仍在原节点上下文中完成，已经成功的写入不重放。

新增实际响应 fixture `tests/fixtures/transformer-spec-final.txt`，通过本地SSE服务驱动真实DAG调度器：先真实写入、返回该段原始最终说明，再验收并释放下游读取节点；另注入首模型空正文，验证切换已选peer后完成同一工作流。补充不同provider/端点/凭据不可互为备用的检查，以及否定语境之后仍有肯定运行声明的反例。

验证：238项Rust测试通过；false_runtime CLI回归通过；严格Clippy仅豁免诊断模块已有的两项告警后通过。已构建target/debug/R。真实MaaS模型在 `/tmp/r-agent-live-document-qhtpghuv` 完成两次请求、真实写入并独立核对六项内容，7.75秒正常结束，无parser_error。此短写入实测不代表原12节点长文工作流已重新完成；原工作区的SPEC.md及失败进度保持原样。

补充真实TUI+DAG实测：在独立PTY与 `/tmp/r-agent-live-dag-k84_zoai` 中加载两节点规格文件计划，使用真实DeepSeek-V4.1-Flash和021SFM-236B-Instruct，从/autopilot入口启动，17.6秒完成spec与consumer两个节点，两者均为succeeded，文件六项内容验收通过。该测试实际覆盖TUI自动审批、DAG调度、真实模型工具调用、文件验收与下游读取；没有向用户原pane发送命令或重写原任务进度。

### 空正文恢复后 HTTP 401 不应截断备用队列（2026-12-14）

再次读取用户pane和新 trace（run `1432038-1797232944010-2`）：用户输入「继续」进入普通Agent回合，DeepSeek-V4.1-Flash返回空正文，生成恢复选择GLM-5.3；GLM请求返回HTTP 401，客户端仅尝试此一个模型后结束。原因是Agent在生成/协议恢复请求中清空了整个fallback_models，API层无法继续尝试其余已配置候选。

恢复请求现在保留原有优先级中尚未因生成/协议失败被拒绝的候选，排除当前主模型以避免重复；HTTP层继续使用已有的401/403/404与限流冷却和有界遍历。不会把已拒绝的空正文模型重新加入当前恢复周期，也不绕过服务端授权失败。

新增CLI故障注入：primary空正文、backup返回401、third成功，验证3次HTTP请求后恢复；另覆盖剩余两个候选均401，验证遍历结束后保留401原因并停止，不回头重试primary。恢复回归13/13通过。

## 续接任务的执行与交付

- 成功取得新工具结果或用户改变方向时清零连续验收失败计数。单轮仍受 max_steps 限制。相同调用与结果的组合再次出现不刷新恢复预算。连续两次重复给出提示，四次停止。原有相同参数连续调用上限仍生效。
- 续接时仍推荐 JSON final。自然语言交付须有明确完成前缀、指向本轮最新成功写入的路径，且工作区文件非空、SHA-256 与写后回读一致。保留原有来源、运行声明、节点验收与待修复工具检查。字节一致不能证明文档满足全部规格。
- write_file 和 edit_file 支持单行 JSON 头加原文块。头部增加 raw_block=true，arguments 省略 content 或 new_text。下一行起直接传正文，另起一行以 <<<END_FILE>>> 结束。分隔换行不写入文件。解析后复用原有工具审批与写入路径。
- 会话快照将目标和工具证据记录为历史下标，加载旧会话时重建。恢复状态区分待回复与已回复，不据此推断任务已验收。
- HTTP 每次尝试按实际模型选择 Kimi K3、DeepSeek 或通用提示，与流式解码共享识别逻辑。结构化响应请求不改写。

可用 `cargo build --locked && python3 tests/agent_regression.py --case trace_delivery` 运行从 Transformer 文档任务第 31–39 步缩减的离线回归。它保留续接、进度播报、工具进展和自然语言交付，使用临时文件替代原始命令，不重放真实网络故障。

## 任务恢复、执行效率与诊断

续接沿用最近一次非续接用户请求之后的历史。恢复提示统计写入、写后命令和最后一次失败，供模型选择下一步。文件完成声明在 JSON final 和普通回复中共用验收。按路径核对各文件最后一次成功写入的 SHA-256，至少提及一个产物路径。Shell 失败不否定文件字节，运行声明另查最近命令结果。该机制不证明命令与声明相关，也不自动推断用户未明确列出的交付物。

离线测试 `cargo test replay_transformer_delivery_observations` 使用真实任务的 22 条工具状态和末次回复标题，保留第 26、29 步失败。文件正文使用临时测试数据替代，避免重放真实命令。

- 模型请求副本将距离末尾超过四条消息、已回读验证且超过 4096 字节的写入调用替换成归档提示。完整历史保留在会话里。
- 单个 Sandbox 及其克隆共享最多 32 个读取范围。每次重新检查权限、文件身份、长度和修改时间。缓存不参与交付时的磁盘核验。
- 同一路径再次写入见过的内容哈希时不刷新进度。自动发现模型时，推导、证明、根因分析等关键词优先匹配可用的 thinking 或 reasoner 模型。显式模型与备用列表保留原顺序。
- TUI 普通任务运行时在底部显示写入文件数、工具成功与失败次数及最近工具。
- 使用 `R --changes` 查看工作区文件工具的历史变更。使用 `R --undo ID` 撤销指定记录，恢复旧内容或移除该记录创建的文件。当前字节与日志不符时拒绝操作。Shell、MCP 的外部副作用不在撤销范围内。
- 独立执行结束并刷写 trace 后自动导出同目录的 summary.json 和 summary.md。摘要记录工具结果数、解析与验收错误数、HTTP 错误数和模型切换次数，不包含对话正文。

## 普通 Agent 的任务要求与交付验收

普通执行器先从用户指令中提取可核实的要求。识别和验收都在本地完成，不增加规划请求。普通聊天沿用原有单轮请求。模型回复、工具回显、附件正文和引号内的示例不会增加任务要求，也不会授予工具权限。用户说“继续”或回答结构化澄清问题时沿用相应的任务历史。其他新任务不能借用旧任务的成功记录。

### 可以自动核实的要求

- 写入指定文件时，执行器按路径逐项查找本任务的成功写入记录，并重新读取磁盘核对 SHA-256。只写了部分文件、写错路径、文件被外部改动或只有预先存在的同名文件，都不能满足全部要求。
- 简单字面量和引号包裹的内容按 UTF-8 字节比较，包含空格和换行差异。例如“请把 OK 保存到 result.txt”要求写入两个字节。含空格或中文的文件名建议使用反引号。
- 对“请运行 cargo test”等常见命令以及反引号明确标出的命令，执行器核对调用和实际结果。命令应单独执行，最近一次匹配调用须在写入后成功退出。单个 Python、JavaScript 或 Shell 脚本明确要求运行验证时，写入和运行各算一项。运行凭据限于识别到的直接调用形式。退出码本身不能证明所有用例都已运行。
- 这些规则覆盖明确指令，不自动判断任意自然语言、代码语义或文档质量。未提取到要求时仍保留原有的源码证据检查、协议校验与部分虚假声明拦截。

### 自定义验收

普通任务可通过 `--acceptance-file` 增加最多 16 个 `task` 检查，支持已有的 `file`、`json`、`read` 和 `command` 条件。原有 `nodes` 仍用于工作流。示例文件 `accept.json` 如下。

```json
{
  "task": [
    {"type":"file","path":"report.md","contains":["结论","验证方法"]},
    {"type":"json","path":"result.json","pointer":"/passed","equals":true}
  ]
}
```

```sh
./target/release/R --acceptance-file accept.json '按验收要求生成 report.md 和 result.json'
```

规则从启动参数指定的本地文件加载。使用新进程续接时应再次传入相同文件。规则约束验收，工具仍须按当前执行模式审批，验收过程不会替模型运行命令。

### 输出和任务状态

CLI 和 TUI 在收到完整回复、解析并通过验收后一次性发布答案。生成进度、Shell 输出和审批继续实时更新。被拒绝的候选不进入标准输出和会话的已交付正文。详细 trace 仍可用于排查原始回复。

普通任务进入 `running` 后，最终状态写入会话、`run_end` 和执行摘要。CLI 仅在 `succeeded` 时返回 0。模型不能设置成功状态。缺少输入、遇到阻塞、只有部分已核实结果时，可使用带 `status` 的 final，例如 `{"type":"final","status":"needs_input","content":"请指定输出目录。"}`。诊断信息在 CLI 的 stderr 和 TUI 的备注中显示。

| 状态 | 含义 |
| --- | --- |
| succeeded | 回复通过所有适用检查 |
| failed | 执行或验收失败 |
| blocked | 遇到具体阻塞或审批被拒绝 |
| needs_input | 等待用户补充信息 |
| partial | 已核实部分要求，仍有未满足项 |
| cancelled | 用户取消，已执行操作不自动回滚 |

### 回归验证

执行 `cargo build --locked` 后运行 `python3 tests/task_acceptance.py`。该套件使用本地 SSE 服务和临时工作区，覆盖 21 个场景，包括普通文本与 JSON 虚假交付、漏写、错写、未执行测试、错误路径、过期凭据、伪造状态、澄清与续接、拒绝、取消和正常修复。另用 `python3 tests/agent_regression.py --case streaming_shell` 在支持 Bubblewrap 的环境验证真实命令的早期输出和最终验收。调度器的限流重试覆盖了在调度扫描后、进入等待前已到期的定时器。

### 普通任务的对抗评估

```sh
cargo build --release --locked
python3 tests/task_eval.py --bin target/release/R > /tmp/r-task-eval.jsonl
```

本地 SSE 服务使用固定回复，每项在独立临时目录中启动 CLI。228 项包含中英文指令变体、只需解释的反例、正确和错误的文件内容、漏交产物、缺失执行凭据、通道异常与显式验收条件。写入仅批准夹具给出的单个文件操作。相同指令搭配纯文本和 JSON 回复会分别计数。运行器输出每项的预期、实际退出结果与可用的验收计数，并在支持任务状态的版本核对会话、摘要和 trace。

默认报告不一致项，加入 `--strict` 后存在不一致时退出码为 1。对照不支持验收文件的旧版本可加 `--no-policy`，按相同编号比较前 220 项。这些样本针对已知薄弱点，在 `77aef52` 上有 145/228 项符合预期。其中 8 项显式验收全部通过，仍可复现自然语言中的漏判和误拦截。该比例只描述此测试集。

### 通道标记与 SSE 分块评估

```sh
python3 tests/channel_eval.py --bin target/release/R > /tmp/r-channel-eval.csv
```

运行器将合成的 SSE 事件交给离线回放，断言未执行工具。四种模型配置、四种前缀长度、三种标签情形、两种目标输出与七种分块大小组成 672 项。每项核对原样正文或只读工具预览，`--strict` 在存在差异时返回 1。回放只测客户端解析，不调用模型。

在 `77aef52` 上，成对的思考标签 224/224 项通过。只有结束标签的 224 项中，137 项把控制标记带入候选答案。文档示例的 224 项中，70 项未能原样保留文本。修复时需同时验证这两类输入，避免误删文档中的合法示例。

### 验收与限流复测（2026-12-16）

- 工作流选模后如果其他节点触发熔断，本次未发出请求的节点回到等待队列，保留已记录的 HTTP 错误。真正的失败重试仍限一次，受取消、任务时限和副作用检查约束。429 压力用例单独复测，串行 20 次和五进程并发 80 次均通过。
- 在判断长回复是否为普通文本前，先识别孤立的思考结束标记。引号、代码和示例需要保留原文。原有 6 份异常响应离线回放不再将结束标记交付给用户。回放仅核对解析结果，不执行候选工具。
- 普通任务新增对明确读取目标的检查，复用当前文件和 read_file 观察校验。读取后修改同一文件时也认可本次修改前的成功读取。显式 /read 附件不要求重复读取。读取凭据只能证明访问过相关内容，不能证明最终转述正确或读完了整个文件。
- 文件名支持中文，补充了路径前置、命令口语表达、问句与否定句识别。明确使用“内容为”指定一至四个汉字时按字面量验收，短描述也可能被当成原文。指定精确文本推荐加引号。
- 对只有一个读取源和一个不同写入目标的“原样保存”等指令，验收会比较源文件和产物的实际字节。read_file 返回的行号和展示换行不属于原始数据，读到文件末尾时 file_ending 为 none、lf 或 crlf，未到末尾时为 null。该字段只表示文件末尾，不描述中间各行。
- 使用原评估脚本复测，任务评估 228/228、通道回放 672/672 均符合预期。修复过程中参考了这些失败样本，这组结果用来检测回归，不能估计未见任务的成功率。

### 分阶段制作文件

普通会话识别明确的 PPT、Word、Excel 和 PDF 制作任务。文档工具不用于工作流节点，也不替换已有的普通文本编辑。大纲和每批正文是当前任务的结构化工具结果，沿用会话的保存和恢复机制。CLI 可以在同一工作区运行 `R -c 继续`。只有旧会话中已经保存的结构化章节才能恢复，旧版生成失败的脚本不会自动转换成正文。

1. `document_outline` 声明相对路径、文档标题和 1 至 48 个章节标题。PPT 的每个标题对应一页，明确指定的页数会在大纲阶段核对。
2. `document_section` 的 start 从 1 开始，每次顺序接收 1 至 3 节。每页 PPT 最多 4 条短句。Excel 每节一张表，每条内容按竖线分列，写入文本单元格，不执行公式。
3. 正文齐全后客户端发起 `document_export`，跳过额外的模型生成。审批展示完整内容和固定导出命令，执行复用 Bubblewrap 和操作日志。拒绝后保留草稿，需要用户重新发出继续指令才能再进入导出审批。新文件原子发布，不覆盖已有文件。
4. Office 文件检查 ZIP 并重新打开核对正文。有对应 LibreOffice 组件和 pdftotext 时会额外转换为 PDF 做文本检查。缺少组件时明确注明未验证渲染效果。PDF 直接用 ReportLab 生成，要求 pdftotext 检查。交付前核对文件 SHA-256。文件验证不保证知识正确、没有排版溢出或满足任意复杂设计要求。

运行时需 Python 3.11 或更新版本，按格式使用 python-pptx、python-docx、openpyxl 或 reportlab。PDF 检查依赖 Poppler。生成器作为固定代码内嵌在 R，模型只提供数据。回归命令为 `python3 tests/document_regression.py --bin target/release/R --export`，需要支持 Bubblewrap 的环境。省略 --export 可仅检查未交付、越界、续接与拒绝等路径。
