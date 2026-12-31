# 模型设置与思考强度

2026-12-26 核对。桌面行为以当前实现为准，接口取值来自厂商文档，未用个人密钥逐个调用付费模型。

## 第一次配置

1. 打开左下角「设置」→「模型」→「添加供应商」，选择「语言模型」。填写名称、接口地址和供应商要求的密钥。模型 ID 可用中英文逗号分隔，也可在「供应商选项」直接填默认模型。OpenO1 会追加 `/responses` 或 `/chat/completions`，地址里无需重复填写。
2. 使用 OpenAI 的工具调用时优先选「OpenAI Responses」，地址填 `https://api.openai.com/v1`。使用 DeepSeek 官方服务时可选「DeepSeek」，地址填 `https://api.deepseek.com`，模型填 `deepseek-flash` 或 `deepseek-v4-pro`。其他兼容服务按供应商说明填写地址和模型。见 [OpenAI 接口文档](https://developers.openai.com/api/reference/resources/responses/methods/create)和 [DeepSeek 接入示例](https://api-docs.deepseek.com/zh-cn/)。
3. 保存后选择 Chat 默认模型。可选的「测试连接」会发送真实请求，可能计费。首次使用可沿用默认强度，留空温度与最大输出。需要更快的答复时可试低档，需要多步检查时可试高档。强度越高，等待时间和费用通常也会增加。见 [OpenAI 推理指南](https://developers.openai.com/api/docs/guides/reasoning)。

**默认、关闭和最低有不同含义。** 菜单会标明「沿用会话」「沿用角色」或「模型默认」。`none` 明确关闭思考，`minimal` 仍会思考。关闭供应商的「允许指定思考强度」只会省略强度参数，模型可能自行思考。例如 GPT-5.4 默认关闭，GPT-5.5 默认中档，DeepSeek 默认高档。

## 设置页可以调整什么

| 入口 | 可调整的内容 |
| --- | --- |
| 设置 | 发送键可选 Ctrl + Enter（默认）或 Enter，Shift + Enter 始终换行。「Token 统计」可选总 Token（默认）或输出 Token，缓存单列显示在输入框下方。另可调整外观、回复字号、侧栏宽度、动态和透明度。这些偏好只保存在本机。 |
| 临时聊天 | 从 Chat 入口单独发起，选择是否参考已有记忆。临时聊天不参与后台记忆整理。 |
| 模型 → 供应商选项 | 设置启用状态、默认模型、图片输入和是否允许指定思考强度。保持原地址时，密钥留空保留旧值。清除需确认后保存。更换地址时须替换或清除已有密钥，并确认移除旧接口的额外请求头。 |
| 模型 → 高级设置 → 角色与参数 | 为不同工作分配模型，按接口选择思考强度，并设置温度和单次最大输出。移除角色绑定后恢复自动选择。 |
| 本机服务 | 查看并刷新服务版本、API 版本和各组工具就绪状态。离线时可尝试重连。设置页也可直达记忆和快捷键。 |

**Chat 和 Work 始终提供权限范围内的工具。** 「查看工具」只显示就绪状态。工具执行仍受项目权限、审批、桌面租约和急停约束。遇到不支持工具的组合时，换用兼容的接口、模型或强度。关闭强度设置不会关闭工具。

点击回复前的操作摘要，可展开工具记录。停止生成后，已收到的回执在当前分支保留到下一轮，尚未收到结果的调用显示「结果未确认」。点击任务进入 Work 对话，可以翻阅服务保存的公开记录。旧服务没有任务历史接口时，仍可在详情中查看本次打开期间最近八条工具结果。

## 什么时候能展开「思考」

如果模型提供了可展示的思考文本或摘要，回复前会出现默认收起的「思考」。Chat、Standard 和 Boost 单人执行时，生成过程中就能展开。Boost 委派会等最终答复通过核验，再显示综合模型为这份答复提供的思考。选择更高的思考强度不保证出现这个入口。只有用量、空白、签名或密文时不显示。

| 接口 | 桌面可展示的内容 |
| --- | --- |
| [OpenAI Responses](https://developers.openai.com/api/docs/guides/reasoning) | `reasoning` 输出项的公开 `summary_text` 摘要。增量、段落和最终快照中重复的前缀只显示一次。 |
| [DeepSeek](https://api-docs.deepseek.com/zh-cn/guides/thinking_mode/) 和兼容 Chat Completions | 字符串 `reasoning_content`，也支持 [vLLM](https://docs.vllm.ai/en/latest/features/reasoning_outputs/) 的字符串 `reasoning`。 |
| [OpenRouter 兼容的结构化明细](https://openrouter.ai/docs/guides/best-practices/reasoning-tokens) | `reasoning_details` 中公开的 `reasoning.summary` 摘要或 `reasoning.text` 文本。同一响应只选一种表示，不重复拼接。 |

桌面优先显示实时收到的公开思考片段，非临时会话与任务在步骤/回合完成后持久化公开思考（Chat 写入 `chat_nodes.reasoning_text`，Work 写入 `event_log` 的 `agent_reasoning` 并由任务历史回放），切换分支、换任务或重启后仍可展开查看。临时聊天不保存公开思考。签名与密文仍不展示或写入。DeepSeek 在同一模型连接中要求的原生回传独立处理，详见下文。

## 哪个选择影响哪次请求

| 设置 | 生效范围 |
| --- | --- |
| Chat 输入栏的模型 | 修改所有对话共用的 `chat` 角色。没有可用绑定时依次查找 `work_standard` 和首个已启用且配置了模型 ID 的语言模型供应商。快速换模型时保留兼容的角色参数。 |
| Chat 思考强度 | 依次取本次指定值、会话已保存值、实际使用的角色绑定值、供应商默认值。随消息显式提交的强度会与用户消息一起写入会话。沿用会话不会清除原值。分叉沿用会话设置。 |
| Work 档位 | 仅在 Work 输入栏出现。模式与权限可以记住上次选择或在设置中分别固定。首次没有偏好时选用 Standard「普通任务」和完全权限，另有 Boost「兼顾预算和质量」。Pro 目前锁定。桌面手动启动不设预算，用户可让 Chat 为派发的单个 Work 指定 Token 上限。 |
| Work → 默认角色分配 | 默认沿用各角色设置。手动指定任务模型后，菜单底部提供「恢复按角色分配」。Standard 优先使用 `work_standard`，其次用 `chat`。Boost 先查具体 `boost_*` 角色，再查 `boost_default`、`work_standard`、`chat`。只有一个语言模型时通常无需逐一绑定。 |
| Work → 本次任务模型 | 从已启用的供应商中选一个配置好的模型。所有执行角色共用该模型，不继承原角色的思考强度、温度或输出上限。选择只影响本次任务和续跑，不改 Chat 或全局角色设置。 |
| Work → 思考强度 | 尚未配置模型时，点击可查看如何添加模型。按角色分配时默认沿用角色。若不同角色的供应商、模型或强度不一致，先指定本次模型才能统一选强度。指定模型后选「模型默认」即可沿用该模型的默认值。切换档位或模型时保留兼容选择，无法沿用时恢复默认。 |
| 记忆与视觉 | `dream` 不指定强度，每次默认最多输出 8192 个 token（容量上限 16384），并在截断错误时尽量保留实际消耗计入日预算；失败时自动指数退避，活跃 Work 期间跳过自动 `idle` 触发。`vision` 为记忆整理生成图片描述，每张最多 160 个 token，需要启用图片输入。两者还受当天可用额度约束。 |
| 搜索与图片 | `search` 选择优先搜索服务，搜索和图像生成均无语言模型思考强度。搜索支持 Tavily、Brave、Exa、SearXNG 和自定义 HTTP。图片配置检查只校验本地设置，不发起生图。 |

假设 Chat 角色设置为 `medium`，旧会话已选 `high`。下一条消息省略 `reasoning_effort` 会沿用 `high`。要恢复角色设置，API 客户端向 `PATCH /v1/chats/{id}` 以 `application/merge-patch+json` 只提交 `{"reasoning_effort":null}`，此后不指定强度才会用 `medium`。提交 `{"reasoning_effort":"none"}` 则是在支持的模型上明确关闭思考。见 [API 的局部更新约定](./API_V1.md)。

**旧服务与续跑**　若本机服务未在 `GET /v1/health` 返回 `work_model_override=true`，桌面会阻止提交本次指定的模型或强度，保留草稿。可以更新服务，也可以在模型菜单选择「恢复按角色分配」，在强度菜单选择「沿用角色」。续跑时若原先指定的供应商已停用、模型已移除，任务会提示配置错误，不会自动切换到其他模型。见 [Work 接口](./API_V1.md#91-works-lifecycle-v1works)。

## 接口与参数

| OpenO1 接口 | 追加路径 | 强度字段 | 输出上限 |
| --- | --- | --- | --- |
| OpenAI Responses | `/responses` | `reasoning.effort` | `max_output_tokens` |
| OpenAI 兼容 | `/chat/completions` | `reasoning_effort` | OpenAI 推理模型用 `max_completion_tokens`，部分兼容网关只接受 `max_tokens` |
| DeepSeek | `/chat/completions` | `reasoning_effort` | `max_tokens` |

### 各接口能提交什么强度

Chat、Work 和角色设置共用同一份选项。开启供应商的「允许指定思考强度」后，菜单按接口及官方端点显示可提交的值。模型别名、日期后缀和大小写不改变列表。未指定时省略参数，选了具体值就按原文提交。服务端决定实际强度，特定型号可能拒绝部分参数或工具组合。遇到拒绝时可改用默认强度或更换接口，客户端不会为此自动降档或关闭工具。

菜单的七档从低到高依次为关闭（`none`）、最低（`minimal`）、低（`low`）、中（`medium`）、高（`high`）、超高（`xhigh`）、最高（`max`）。

| 接口 | 菜单值 | 厂商处理方式 |
| --- | --- | --- |
| [OpenAI Chat Completions](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create) 和 [Responses](https://developers.openai.com/api/reference/resources/responses/methods/create) | 七档 | 具体型号在两种协议下可接受不同取值，同一型号可能只在 Responses 接受 `max`。 |
| [DeepSeek Chat](https://api-docs.deepseek.com/zh-cn/api/create-chat-completion/) 和 [Responses](https://api-docs.deepseek.com/zh-cn/guides/responses_api/) | 七档 | Chat 原生档位为 `none`、`low`、`high`、`max`，其余值交由[厂商兼容层](https://api-docs.deepseek.com/zh-cn/guides/thinking_mode/)解释。Responses 文档确认支持 `reasoning.effort`，未另列完整取值表。 |
| [OpenCode Go](https://opencode.ai/docs/console/harnesses) 和其他未单列的 OpenAI 兼容网关 | 七档 | 沿用所选 OpenAI 协议的参数范围，网关负责转发或转换。 |
| [阿里云百炼 Chat Completions](https://help.aliyun.com/zh/model-studio/qwen-api-via-openai-chat-completions) | 七档 | 百炼根据型号解释兼容值。 |
| [Google 官方 OpenAI 兼容接口](https://ai.google.dev/gemini-api/docs/openai) | `none`、`minimal`、`low`、`medium`、`high`、`xhigh` | `generativelanguage.googleapis.com` 的不同型号仅接受其中一部分。 |
| [Anthropic 官方 OpenAI 兼容接口](https://platform.claude.com/docs/en/api/openai-sdk) | 无 | `api.anthropic.com` 忽略 `reasoning_effort`，桌面隐藏此选项。 |

OpenO1 当前使用上述两种 OpenAI 请求格式，尚未单独接入原生 Anthropic Messages 或 Gemini generateContent。没有系统指令时，Responses 省略 `instructions`，Chat Completions 不添加空的 `system` 消息。

**OpenCode Go 的会话标识**　[官方接入指南](https://opencode.ai/docs/console/go/)要求客户端提供名称和稳定的会话标识。新配置的地址填 `https://opencode.ai/inference/go/openai/v1`。该地址与历史地址 `https://opencode.ai/zen/go/v1` 使用 OpenO1 自身的 `User-Agent` 和 `x-opencode-session`。后者取自本地会话或执行作用域 ID 的摘要，不包含聊天内容和路径。单次连接测试等独立请求使用随机标识。保留用户配置的同名请求头，其他网关不自动添加上述标识。

### 温度与输出

- **温度** 控制采样随机性。桌面输入 0 到 2，最多四位小数。API 用 `temperature_bps` 保存 0 到 20000 的整数，`7000` 相当于 `0.7`。留空恢复默认，显式 `0` 会保留。GPT-5.1、5.2、5.4 默认关闭思考，选择非关闭档位时省略温度。GPT-5.5 和 DeepSeek 只有明确选择 `none` 时才发送温度。见 [GPT-5.2 参数兼容性](https://developers.openai.com/api/docs/guides/latest-model?model=gpt-5.2)、[GPT-5.4 参数兼容性](https://developers.openai.com/api/docs/guides/latest-model?model=gpt-5.4)和 [DeepSeek 思考模式](https://api-docs.deepseek.com/zh-cn/guides/thinking_mode/)。
- **最大输出** 限制单次生成。OpenO1 接受 1 到 4294967295 的整数，实际还受厂商和模型限制。例如 [DeepSeek Chat](https://api-docs.deepseek.com/zh-cn/api/create-chat-completion/) 的上限是 393216。OpenAI 会计入推理消耗，过低可能导致没有可见答案。`reasoning.mode`、持续推理、回答详略等厂商选项有各自的语义，切换 Work 档位不会启用它们。见 [OpenAI 推理指南](https://developers.openai.com/api/docs/guides/reasoning)。

### Boost 专员如何按任务调节采样

普通 Boost 委派专员时，按角色、用户原文和执行轮次选一组候选值。**想用自动采样就把对应角色的温度留空。** 角色温度填了数值（包括 `0`）时，沿用手动设置，停用整组自动值。模型不支持指定温度时仍省略该字段。本次指定模型不会继承原角色的手动温度。Chat、Standard、Boost 的 Solo、核验与综合和显式工作流都不启用这组自动值。

在 Work 详情的「专员采样」一行可以查看本轮客户端请求选定的参数。例如，同一个支持 Top-K 的千问模型做开放调研时可以显示「自动 · 温度 0.6 · Top-K 40」，返修时显示「自动 · 温度 0.1 · Top-K 10」。思考模式设有最低温度时按下限显示。沿用模型默认值时不推测具体数值。

| 任务 | 温度 | 百炼千问的 `top_k` | DeepSeek Flash 思考时的 `top_p` |
| --- | ---: | ---: | ---: |
| 编码实施 | 0.20 | 20 | 0.97 |
| 数学证明 | 0.15 | 16 | 0.96 |
| 事实核对、排查与审计 | 0.10 | 12 | 0.95 |
| 开放调研、探索方案 | 0.60 | 40 | 1.00 |
| 第二轮及后续返修 | 0.10 | 10 | 0.95 |

这些数值是工程初值，尚未做模型质量对照实验。较低温度让选择更集中，较高的 `top_k` 允许从更多候选词元中选择，`top_p` 按累计概率筛选候选。调查任务同时提到探索与核对时，优先按核对处理。项目记忆、历史报告和工具输出不参与分类。每次请求都会按照最终模型、接口和实际生效的思考强度筛选候选值，保留工具和原思考设置。

- [百炼千问 Chat Completions](https://help.aliyun.com/zh/model-studio/qwen-api-via-openai-chat-completions) 在官方 HTTPS 地址 `dashscope.aliyuncs.com`、`dashscope-intl.aliyuncs.com` 或 `dashscope-us.aliyuncs.com` 的 `/compatible-mode/v1` 下可同时发送温度和 `top_k`。目前自动适配 `qwen4-max`、`qwen4-35b-a3b`、`qwen3.8-max`、`qwen3.8-flash`、`qwen-max`、`qwen-plus`、`qwen-flash`、`qwen3-coder-plus` 和 `qwen3-coder-flash`。两款 3.8 型号在未明确关闭思考时，自动温度最低取 0.6。其他端点不会自动收到 `top_k`。
- [DeepSeek 官方 Chat](https://api-docs.deepseek.com/zh-cn/guides/thinking_mode/) 和 [Responses](https://api-docs.deepseek.com/zh-cn/guides/responses_api/) 在 `https://api.deepseek.com` 或其 `/v1` 下开启或默认思考时，`deepseek-flash`、`deepseek-v4-flash` 和 `deepseek-v4-flash-vision-exp` 仅自动发送上表的 `top_p`，`deepseek-v4-pro` 由服务端决定。明确关闭思考后，上述型号只调温度。第三方网关不自动发送 Flash 的 `top_p`。
- 已识别且允许温度的 GPT 模型和 Google 官方兼容地址 `https://generativelanguage.googleapis.com/v1beta/openai` 的 Gemini 2.5 Flash、Flash Lite、Pro 沿用温度列。遇到[受限的 GPT 思考组合](https://developers.openai.com/api/docs/guides/latest-model?model=gpt-5.4)、[Gemini 3 及以上](https://ai.google.dev/gemini-api/docs/text-generation)、Claude 和未知型号时，保留服务端采样默认值。
- 自动采样只匹配已列明的小写型号。GPT 允许有效日期快照后缀，Gemini 2.5 允许单个 `-preview` 后缀。自定义前缀、大小写别名和仅以 `gpt-4` 开头的未知名称不触发。供应商专属参数要求官方 HTTPS 地址，且不包含非标准端口、用户信息、查询串或片段。旧版单专员检查点没有可靠的独立用户原文时跳过首轮自动采样，后续返修可使用返修参数。

### DeepSeek 如何处理多轮对话

DeepSeek Chat Completions 同时使用思考和工具时，需要回传助手原先的 `reasoning_content`。只要同一模型连接的上下文仍在内存中，OpenO1 就会完整回传其中的推理内容，包括当时只回复了正文、没有调用工具的轮次。关闭思考时不回传，也不会把这些内容转给其他模型。见 [DeepSeek 思考模式与工具调用](https://api-docs.deepseek.com/zh-cn/guides/thinking_mode/)。

聊天记录、任务检查点和摘要都不保存原始推理。重新打开对话或恢复任务时，如果某条旧回复缺少原始推理，OpenO1 会把它的可见正文、工具调用和对应结果标为历史引用交给模型。旧工具调用不会因此重新执行。

选择「OpenAI 兼容」且官方地址规范化后为 `https://api.deepseek.com` 时，OpenO1 自动按 DeepSeek 接口处理（构造客户端及 `for_endpoint` 前先剥离尾部 `/chat/completions`、`/responses` 并保留 query）。第三方「OpenAI 兼容」网关默认**不会**自动回传私有 `reasoning_content`，需要通过每模型配置 `model_profiles.reasoning_replay_mode = tool_history` 显式开启；即便供应商显式设为 `deep_seek`，明显非 DeepSeek 家族模型（如 `muse-ember-1.1`、`gpt-*`、`claude-*`、`gemini-*`、`qwen*` 等）也会将自动回放降为 `Omit`，且不套用 `Temperature::WhenOff`（同时每模型还支持覆盖 `temperature_policy` 与 `output_token_field`）。`deepseek-r1*` 不在 DeepSeek 思考白名单中。SSE 流解析会通过 `target: "openo1.sse_schema"` 输出字段名级（无值、无密钥）`debug` 日志用于排查 `reasoning_text = NULL`。

## 连接测试能确认什么

| 操作 | 实际检查 |
| --- | --- |
| 语言模型 → 测试连接 | 向默认模型发送一次 `ping`，未设默认模型时取列表首个非空 ID。请求上限 16 个输出 token，不携带工具或角色参数，可能计费。成功只说明这次请求得到可解析的响应。 |
| 搜索 → 测试搜索 | 向该供应商发送 `OpenO1 Rust` 查询，最多取一条，可能计费。成功但结果为空时，检查返回数据与结果数组字段。 |
| 图像生成 → 检查配置 | 只检查供应商是否启用，以及地址是否含 HTTP 或 HTTPS 协议和主机。不会连接图像服务、验证密钥或生成图片。 |

自定义 HTTP 搜索填写完整接口地址。GET 把查询附在地址中，POST 把查询和 `max_results` 写入 JSON。查询字段默认 `q`，结果字段默认 `results`。结果字段应为顶层数组，每条包含 `url` 或 `link`。例如 `{"items":[{"title":"示例","url":"https://example.org"}]}` 的结果字段填 `items`。

## 排查与维护

- **本机服务无法连接**　`openo1d` 负责保存对话和运行任务。先看窗口顶部给出的原因。未找到服务时，可用 Windows 下的 `OpenO1.cmd` 启动。授权失效时点「重新连接」。启动失败时检查数据目录的 `logs/openo1d.err.log`。本机服务离线时，桌面无法请求模型。
- **测试通过但实际请求失败**　核对当前模型和接口。首轮连接测试不覆盖不同角色、全部强度、工具调用或多轮对话。检查会话是否沿用了旧强度，以及该模型在当前强度下能否携带工具。

| 核对内容 | 实现位置 |
| --- | --- |
| 用户选择与保存 | [桌面偏好](../apps/desktop/src/ui/settings_view.rs)、[Chat 菜单](../apps/desktop/src/ui/composer/menus.rs)、[角色编辑器](../apps/desktop/src/ui/models_view.rs)、[Work 模型菜单](../apps/desktop/src/ui/workdesk/model.rs) |
| 接口和持久化 | [能力规则](../crates/protocol/src/reasoning.rs)、[桌面 DTO](../apps/desktop/src/api/dto.rs)、[守护进程路由](../crates/daemon/src/routes/system.rs)、[七档迁移](../crates/storage/src/sql/v6_reasoning_effort.sql)、[Work 单次模型迁移](../crates/storage/src/sql/v7_work_model_override.sql)、[API 文档](./API_V1.md) |
| 角色选择与覆盖 | [模型池](../crates/runtime/src/model_pool.rs)、[Chat](../crates/runtime/src/chat_engine.rs)、[Work](../crates/runtime/src/work_manager.rs)、[多代理路由](../crates/heraclitus/src/boost/model_router.rs)、[记忆整理](../crates/runtime/src/dream.rs) |
| 专员自适应采样 | [任务策略](../crates/heraclitus/src/boost/sampling.rs)、[模型能力](../crates/protocol/src/reasoning.rs)、[生成参数组装](../crates/core/src/model/mod.rs) |
| 最终请求体 | [Chat Completions 与 DeepSeek](../crates/core/src/model/chat_completions.rs)、[Responses](../crates/core/src/model/responses.rs) |
