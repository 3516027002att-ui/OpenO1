# OpenO1 前端实现规格

**核对日期** 2026-12-18

本规格面向正在维护 `apps/desktop/` 的实施者。桌面客户端已可构建，完整产品仍在施工。先从[审查记录](./FRONTEND_REVIEW.md)确认已有实现和待验收项，再按第 5 节找到本次改动的入口。不要照旧样例重建工作区。

[PRD](./PRD.md) 决定产品范围，[API 契约](./API_V1.md) 定义传输语义。这里集中说明桌面端必须保护的用户数据、请求顺序、确认边界和动效。普通布局、提示文案和非动效交互可自行设计。文中的 `/v1` 只表示接口版本，所有工作块共同交付。

## 1. 已确定的前端技术路线

- 正式桌面 UI 使用 **Rust + Rune**，由 Rune 构建和绘制原生 UI。GPU 渲染沿 Rune 的 `wgpu` 路线，文本排版和字形绘制交给 Rune 的底层实现。
- OpenCode 的 [固定清单快照](https://github.com/anomalyco/opencode-rune/blob/015fd9139798e77a7f8a1de9cf5e7d4be256acb8/Cargo.toml)将 Rune 固定在 [`d1bc8097ac0fc9231a1e20c6ba032f9107046232`](https://github.com/anomalyco/rune/commit/d1bc8097ac0fc9231a1e20c6ba032f9107046232)。OpenO1 首次集成以同一提交为兼容基线，以 Git revision 固定依赖，并保留 `Cargo.lock`。该链接刻意指向不可变快照，避免把可移动分支误当成版本承诺。后续升级按下文流程单独处理。
- UI 使用 Rune 主 crate 和同版 `rune-kit` 的公开 API。复用 `ui/kit.rs` 中的 Markdown、Diff 和滚动数字适配。只有现有公开能力无法满足明确需求时才新增配套 crate，并与主 crate 固定到同一 Git URL 和 revision。
- 本文选用的 Rune 基线 `d1bc8097...` 要求消费者在 workspace 根添加 5 个同源、同 revision 的 `[patch.crates-io]` 项，分别是 `winit`、`sctk-adwaita`、`parley_engine`、`wgpu-hal` 和 `naga`。Rune 依赖和这 5 个 patch 必须使用相同 Git URL 与 revision。Cargo 不会从 Git 依赖继承上游的 patch 表。依赖声明应以[该 revision 的 Rune README](https://github.com/anomalyco/rune/blob/d1bc8097ac0fc9231a1e20c6ba032f9107046232/crates/rune/README.md)和其根 `Cargo.toml` 为准。不要复制 OpenCode 整个工作区、业务依赖、分配器或性能 profile。
- 业务界面只使用 Rune 的公开 UI API。常规组件不直接组装 `wgpu`、Metal 或文本渲染内部模块。只有 Rune 公开能力无法表达且 PRD 确实需要的专门图形效果，才考虑增加隔离的 GPU 绘制层。
- 桌面客户端放在 `apps/desktop/`，作为独立 Cargo workspace 与 `openo1d` 分开构建和运行。Rune 上游工作区使用 resolver 3，OpenO1 后端工作区当前使用 resolver 2。独立工作区让 Rune 的 resolver、`[patch.crates-io]`、锁文件和大型 GPU 依赖不改变后端构建基线。前端不直接依赖 `openo1-runtime`、`openo1-storage`，也不读取 SQLite 数据库或调用模型供应商。
- 前端按 `docs/API_V1.md` 读取 `daemon.json` 完成启动发现，之后通过其中规定的 HTTP/SSE 契约访问守护进程。除该发现文件外，不直接读取数据库或工件目录。请求与 SSE 读取不能阻塞 Rune 的 UI 帧循环。令牌不得显示在界面、日志或 URL 中。
- OpenCode 专属的 Psychoscript 插件运行时、CEF 浏览器进程和 Ghostty-VT 终端不属于 OpenO1 产品目标。OpenO1 自身的 DSH 插件扩展属于完整交付范围，脚本运行时需另按安全和架构要求决策。
- 历史 Electron、React、Vite 和 WebGL 着色器原型仅提供视觉参考，不是生产构建依赖。当前 checkout 中没有 `temporary frontend/` 目录，不要求恢复它或复用其实现。

### 1.1 桌面包的代码边界

现有桌面工作区按以下职责分层。新增模块时保持依赖方向。

```text
apps/desktop/
  Cargo.toml                 # 独立 workspace、Rune revision 与五项 patches
  Cargo.lock                 # 桌面依赖锁定
  src/
    main.rs                  # Rune 启动入口与顶层组装
    app/                     # Rune 无关的应用状态与用户命令
    api/                     # daemon.json、HTTP DTO、请求客户端、SSE 解码
    features/                # Chat、记忆、Work 等端点调用与数据映射
    platform/                # 文件拖入与本机截图等操作系统接入
    ui/                      # Rune 视图、输入事件适配、绘制与动效适配
    perf/                    # 仅开发构建使用的诊断接线
```

`app/`、`api/` 和 `features/` 不得导入 Rune。`api/` 不得持有窗口或 UI 句柄。`ui/` 不直接发 HTTP、读写业务文件或解析 SSE。`platform/` 对上层只返回普通 Rust 数据，不暴露 Rune 类型。`main.rs` 只负责组装这些模块，不承载业务逻辑。这样升级 Rune 或替换热点路径时，修改范围能限制在 UI 适配或指定服务模块。

本文件限定桌面客户端的实现要求。浏览器和移动客户端也属于 PRD 完整产品目标，由各自工作块提供适配并在同一交付中集成；Rune 的 WebAssembly/WebGPU 路线是可评估的技术选择，不自动构成平台承诺。

## 2. Rune 升级与性能优化约束

以下约束让后续维护者能升级 Rune、调整热点实现，而不必重写整个界面。适配层保持薄，不能演变成另一个 UI 框架。

- 将业务状态与 Rune 视图对象分开。API DTO、会话/Work 标识、导航选择、用户偏好和加载状态使用 OpenO1 自己的类型；这些类型不得持有 Rune 的 `Widget`、`View`、窗口、纹理、GPU 资源或其他框架句柄。
- 将 Rune 依赖集中在桌面渲染模块。视图状态、HTTP/SSE 客户端、事件恢复和数据映射不导入 Rune。Rune 类型只在应用入口、视图组合、事件适配和绘制代码中出现。
- 建立少量前端语义类型作为稳定接口，例如颜色/间距 Token、动效角色、滚动定位请求、虚拟列表窗口、加载/错误状态。由 Rune 适配代码把它们映射到当前版本 API。禁止复制 Rune 的完整组件体系或再建通用布局引擎。
- 动效使用稳定语义名称表达，如 `IndicatorSpring`、`ContainerSpring`、`ImpactSpring`、`FailureShake`。参数与物理目标集中在动效配置模块，只有适配层直接翻译 Rune 的具体 spring、presence 和插值 API。组件不各自散落版本敏感的动画参数。
- 需要直接使用 `wgpu`、窗口事件或 Rune 私有 crate 时，先评估 Rune 主 crate 是否提供等效公开能力。若确有必要，将代码集中在单独的绘制适配模块，并用简单的前端状态或绘制命令作为边界，禁止把设备句柄传入业务状态和 API 层。
- Rune 当前原生帧流程在 UI 线程同步执行输入派发、视图提交、布局与默认动画采样。所有网络、文件和重计算任务都通过异步服务或工作线程完成，结果以普通数据消息返回 UI。这个 revision 已提供 `rune::Latest`、`rune::task::spawn` 和 `rune::task::serve`，由 UI 适配层先评估是否足够，避免仅为调度后台任务另加一套 runtime。若 HTTP/SSE 客户端需要独立 runtime，将它封装在传输实现内，不把 runtime 句柄放入业务状态或 API DTO。界面状态只在 Rune 要求的线程提交，避免依赖当前固定线程模型，以便适应后续线程架构变化。
- 高频 SSE 增量在非 UI 线程读取，按稳定消息 ID 合并后再推进可见视图。使用有界事件队列和有界的每帧合并批次，不能为控内存静默丢弃 Token。队列达到上限时对网络读取施加背压，再依靠 `since_seq`/恢复协议续接。依靠 node ID、视口窗口和保留布局避免每个 Token 重建完整会话树。长列表优先评估此 revision 的 `El::virtual_rows` 与 `rune::memo`，避免自行搭建虚拟化或缓存框架。动画由 Rune 的保留式动效推进，禁止用定时器逐帧重建视图。
- 功能任务保持 Rune 版本不变。升级时核对新 revision 的 README、根清单和公开示例，在独立变更中同步更新 `rune`、`rune-kit`、`rune-perf-monitor`、`procwatch` 及当版要求的 patch，再生成桌面锁文件。按新版清单确认是否仍需要原有 5 个 patch。保留中文分词字典和 Markdown 能力。
- 用 `cargo tree --locked --manifest-path apps/desktop/Cargo.toml --features perf -d` 核对重复版本，再查 `apps/desktop/Cargo.lock` 的 Rune Git 来源和提交。记录上游有意保留的重复依赖。升级失败时将本次依赖与锁文件一起退回兼容基线。
- Windows 的事件循环留在主线程。`apps/desktop/build.rs` 在 MSVC 上只给桌面二进制扩大主线程栈预留。升级时复查调试版的真实窗口和无窗口启动，不能仅凭编译通过移除此设置。
- 桌面工作区沿用 edition 2024、resolver 3 和自己的 `Cargo.lock`。保留根 `.gitignore` 中的 `/apps/desktop/target/`。不要改后端 resolver 2 或把 Rune 补丁搬到仓库根。

开发构建通过 `perf` 特性启用 `rune-perf-monitor` 和 `procwatch`。正式构建不安装监测器。Rune 的 `--snap`、`--tree` 可核对画面、元素和布局，`--trace` 可核对动画脚本轨迹。帧耗时使用监测报告单独评估。

- 优化前先记录目标场景与基线，至少覆盖超长 Chat、持续流式输出、会话树切换、右侧 Diff/Work 面板和珍珠光背景同时运行的情形。关注 60 Hz 下 `16.7 ms` 与 120 Hz 下 `8.3 ms` 的帧预算，并比较帧耗时分布和超预算帧。
- 区分 UI 更新、Rune 渲染、GPU（当前后端能提供时）、内存分配和 SSE 状态合并的耗时。记录帧耗时分布（至少 p50/p95）、超预算帧比例、可见消息量和事件合并批次数等少量关键指标。GPU 指标不可用时明确标记缺失，不能用 CPU 时间冒充。
- SSE 高频增量允许合并到下一次 UI 更新，避免每个 Token 都重建整段会话视图。长会话只维护可见窗口与邻近缓存，使用稳定的消息/节点 ID 保持布局与滚动锚点。
- 每次优化只改变可测量的热点路径，保留基线与结果记录。没有采样证据时不改 Rune 内部实现、不手写新渲染器，也不做无目标的微优化。

## 3. 前后端边界

- 前端只负责呈现、收集用户操作、维护视图状态并调用公开 API。领域规则、记忆、会话树副作用、Work 执行、权限校验、文件变更和持久化均由后端负责。
- 桌面客户端连接已运行的 `openo1d`，不自行启动或终止守护进程。若 `daemon.json` 不存在或守护进程未就绪，显示离线/重试状态并保持窗口可操作；由开发者或应用启动器单独负责启动 Daemon。桌面端按 `API_V1.md` 的 Windows 路径读取发现文件，默认 `%USERPROFILE%\.openo1\daemon.json`，设置了 `OPENO1_HOME` 时使用对应目录。若 Daemon 仅通过 `--home` 指定了其他目录，启动器需同时给桌面端设置相同的 `OPENO1_HOME`。客户端不扫描磁盘寻找其他 `daemon.json`。
- 解析 `daemon.json` 时校验 `api_version == "v1"`，并将 `base_url` 限定为 Daemon 契约规定的 `http://127.0.0.1:<port>`。拒绝非 loopback 主机、userinfo、query、fragment 和异常路径，关闭自动跨主机重定向。token 只保留在当前客户端进程内存中，通过 `Authorization` header 发送，不复制到本地设置或诊断输出。任何发现数据错误、API 版本不支持或健康检查失败都进入可恢复错误状态，不把 token 发往其他地址。
- 使用原生 Rust HTTP 客户端接入，不走浏览器 CORS。按 API 契约省略 `Origin`，不为绕过鉴权或来源校验伪造宽松的 `Origin` 值。
- 前端不自行推断或重建未由 API 提供的后端状态。以 REST 响应和事件流为准，连接中断后按 API 规范恢复游标；收到 `resync_required` 时重新拉取当前会话、Work 和审批快照。
- SSE 使用可设置 `Authorization` 请求头的 HTTP 流式客户端。不得把令牌放入 URL。按完整 UTF-8 序列和 SSE 空行边界增量解码，处理任意网络分块、CRLF、多条 `data:` 行和注释心跳。游标、事件元数据、重同步和快照按第 3.1 节处理。
- 用户拖入的文件和本机截图属于显式 UI 输入。前端只通过 `POST /v1/artifacts` 上传并用返回的 artifact ID 调用相应 API，不读取 Daemon 的工件目录。文件优先使用 raw binary 上传和流式读盘，不把大文件整体转成 Base64 驻留内存，并遵守 API 的 `64 MiB` raw upload 上限。截图采集实现放在 Rune 无关的 `platform/` 模块，使用平台公开接口并在采集前呈现明确的用户操作。PRD 要求的全局截图触发必须在主窗口未聚焦时仍可用，截得的图片作为当前 Chat 附件或运行中 Work 的注入文件，不新增 Daemon 截图端点。当前 API 没有独立截图端点。
- 用户看到的会话树是可操作的 Chat 分支树。Host 内部 `ReasoningTree` 不属于客户端数据，不读取也不展示。
- Work 面板只显示高层阶段、状态、公开证据、预算以及 API 明确提供的用户控制入口。不得展示内部推理内容或搜索过程（Chat 回合的思考折叠条属于中间主舞台，见下一条，不属于 Work 面板）。
- Chat 的 `agent_reasoning_delta` 原文仅通过实时连接传递。中间主舞台按回合提供默认收起、可展开的思考条。原文只留在当前分支的临时内存中，禁止落日志、进入诊断或持久化。Thinking Threads 只读 `/v1/thinking-threads` 的公开投影。断线、截断和切换视图按第 3.1 节处理。
- Edit、Branch、Revert、Diff 回滚、审批和急停等会改变状态或产生副作用的操作，严格遵循 API 返回值与 PRD 的确认契约，不自行补造静默回滚行为。
- 急停是例外中的安全关键动作，必须一键立即提交 `POST /v1/desktop/emergency-stop`，不得额外弹确认框或等待动画结束。收到响应后立即呈现 Daemon 返回的租约状态并处理 `desktop_lease_changed`。复位是单独操作，只能在用户完成人工检查后开放。
- 事件流是实时更新通道，REST 快照是恢复与重新同步依据。前端不得把单条事件当作永远完整的状态来源。

### 3.1 全局事件流与恢复

入口在 `ui/adapter.rs`、`api/client.rs`、`api/event_io.rs`、`api/sse.rs`、`app/events.rs` 和 `app/recovery.rs`。桌面端在首连和每次重连都带 `work_state_events=true`，不带项目、Chat 或 Work 过滤器。该参数只协商事件表示方式，保持全局序号连续。

| 时机 | 必须保持的行为 |
| --- | --- |
| 首次订阅 | 同时省略 `since_seq`、`Last-Event-ID`、`X-OpenO1-Event-Epoch`。先建立订阅，再拉取初始列表。首个普通事件可从任意有效序号开始。健康检查中的最新序号不能用作已应用游标。 |
| 已有检查点 | `since_seq` 与 `Last-Event-ID` 都填上次已应用的序号，包括显式的 0。有已提交的 `epoch` 时同时带上。旧检查点缺少 `epoch` 时仍发送序号，由服务端决定回放或重同步。新响应头中的 `epoch` 暂存到事件或整组快照提交成功为止。 |
| 普通事件 | 校验帧的 `id` 和 `event` 分别匹配信封序号和类型。忽略重复或更旧的事件。已有游标时一旦跳号，停止当前流并从原检查点续接。只有未过滤的全局流可这样判断缺口。 |
| `resync_required` | 优先于普通序号去重处理。即使守护进程重启后序号降低，也要保留原检查点，以 `latest_seq` 重置解码器的连续性检查。保留同一条 SSE 连接，暂停出队，后续帧在有界队列中等待。恢复期间暂停普通增量和依赖旧状态的写入，急停仍可提交。 |
| 获取恢复组 | 固定项目、Chat、分支、消息窗口、Work 选择及恢复代次。先取 Chat 树，用树里的活动分支获取大纲和消息窗口。再取当前范围的 Work 列表、所选 Work 的详情与 Diff、全局待审批队列和桌面租约。最多 8 项。未选中 Chat 或 Work 时省略相应对象的读取。 |
| 校验和提交 | 检查 Chat、窗口、Work 选择、审批、租约及恢复代次。即使 A → B → A，旧成功和旧错误都不能生效。整组一致时在同一次 UI 更新内安装数据、提交 `latest_seq` 和 `epoch`，恢复就绪后继续消费原队列。仅在连接失效、服务更换或普通事件跳号等情况下重连。反复恢复仍无进展时退避。 |
| 单个视图超限 | 仅当本地 JSON GET 触发 10 MiB 上限，才允许把 Chat 树、大纲或消息窗口所在的整个 Chat 视图，或所选 Work 的 Diff，作为错误视图随整组提交。保留 Chat 身份和原分支草稿，清空未核实分支。Diff 不可用时禁止回滚。其他必需请求超限、传输失败或解码失败仍须重取整组。 |
| 失败与服务替换 | 选择变化时立即为新选择重取整组。普通失败退避重试。仅当结构化 `404 not_found` 的 `entity` 和 `id` 精确匹配当前 Chat 或 Work，才清除该选择并重取缩小后的整组。恢复中发现守护进程已换，丢弃未提交的目标，用上次已应用的检查点向新进程重新协商。 |

**如何处理旧回合**　新旧 `epoch` 明确不同，立即清掉旧的临时回答和思考片段。若一端没提供 `epoch`，只有在已应用游标大于 0 且收到 `resync_required` 时，才按服务可能已更换处理。两种情况都要保留草稿，恢复提交时清理旧审批回执。缺少响应头本身不能证明守护进程重启，同一实例正常重连仍可保留已完成的回答。见 `app/state.rs` 的 `resync_replaces_transients`。

**读取与取消**　每路 SSE 单帧上限 8 MiB，队列上限 4,096 项且已入队帧总长不超过 16 MiB，每次 UI 轮询最多消费 256 项。队满暂停读取，超限或损坏的帧停止解析，按已应用游标重连。只报告固定错误类别或 HTTP 状态，不回显原始帧、解析器原始报错或错误响应体。释放 `StreamHandle` 时同时取消读取并丢弃接收端，唤醒等待网络和字节额度的线程，解除满队列发送阻塞。不得在 UI 线程等待旧任务退出。

**Chat 推理的边界**

- 只接收属于当前 Chat 且没有 `work_id` 的推理。子 Work 即使带相同的 `chat_id` 也不能把内容贴进 Chat。服务端只在回放环中保留空标记，跨过标记的重连收到 `resync_required`。标记之后的游标仍能回放后续公开事件。禁止从旧事件记录、历史节点的 `reasoning_text` 或其他接口补原文。
- `app/thinking.rs` 按 UTF-8 字符边界保留单轮最多 256 KiB 的前缀。超限后标明已达显示上限。断线、重同步或中途接入时，对受影响的进行中回合标明“思考过程不完整”。首条增量尚未到达也要显示提示。只有 `streaming_turn_start_seq` 为正且不大于恢复目标 `latest_seq` 时，才可依据树上的 `streaming_turn_id` 给后续增量绑定新回合。起点更晚就等 `TurnStarted`，缺起点时只提示有活动。匿名尾段由结束事件确认归属，仅同一回合可合并一次，保留不完整提示。已显示最终答复时，不因迟到的树快照重新进入生成状态。
- 只有相同 `turn_id` 的助手节点可接续本地折叠条，不能依赖列表下标、深度或最后一条消息。当前分支最近完成的回合最多保留 32 条，文本分配容量合计不超过 1 MiB，先到先淘汰。切换 Chat、切换分支或确认守护进程已更换时清空临时回合。中止的回合不能把片段转交给下一条回答。

守护进程在 Work 状态持久化后发送 `work_state_changed`。未协商的新事件在旧客户端连接上投影为同序号、时间和作用域的 `orchestration_phase_changed`，其 `reason` 为 `work_state_changed`。两种表示都要核对事件体与作用域中的 Work ID，兼容事件还要核对 `run_id`。合并刷新所属列表和选中项，必要时核对全局审批队列。子回合结束不能直接给 Work 判定终态或移除兄弟任务的审批。旧服务缺少持久化事件时沿用 `app/work/refresh.rs` 的有限次复查，禁止永久短轮询。

以上保证客户端一次安装完整结果。多个 REST 请求没有统一的数据库快照游标。遇到树、大纲、窗口或归属矛盾时重取，不虚构 `as_of_seq`。没有共同水位时，实时 Token 增量和持久化用量分开显示，避免重复计费。

### 3.2 Chat 窗口与草稿

- **消息窗口**　沿用 `app/window.rs` 的 `WindowRequest`。当前每页 30 个节点，正文最多保留 3 页。前后翻页用真实深度，拼接时核对相邻深度、父子关系和唯一 ID，保留原页交界处的滚动锚点。不能用列表下标代替节点深度。
- **返回原位置**　优先恢复尚未完成的跳转，其次保留用户正在阅读的正文。按节点 ID 和深度一起定位。新活动分支可以与断线前不同，也可以共享其他分支的祖先。检查大纲、叶节点和节点窗口的实际父链。原锚点消失时明确提示并回到最新页。
- **发送与分叉**　用 `ui/adapter/drafts.rs` 按 Chat 和分支保存草稿。输入法正在组合、附件未就绪、当前会话正在写树或已有发送在途时，不提交。普通消息带 `expected_branch_id`，遇到 `chat_branch_changed` 保留草稿并刷新。分叉走指定父节点的分叉接口，不能退化为向当前分支普通发送。
- **晚到的回执**　核对原操作、节点归属、内容、附件和备注。仅清理本次提交后没有改动的原草稿部分。用户继续输入、重新添加的同名文件和其他分支的内容都要保留。旧连接的有效回执只可结清对应草稿，不能改写新连接的认证、当前回合或分支。SSE 已开始或完成的回合不能被迟到的 HTTP 受理结果重启。
- **树操作**　编辑、撤回、按组撤销和 Emoji 回应走 `ui/adapter/mutations.rs`。撤回组按 Chat 隔离，切换后仍可返回，确认删除时清理。不要从当前选中的节点猜测撤回组。中断只针对原回合。

### 3.3 Work 的写入和文件回滚

Work 列表、详情、操作和恢复使用 `app/work.rs` 的 `work_belongs`。已选项目和父 Chat 时必须同时匹配，只选一个时只限制该项，都未选时可查看全局。切换项目即使前后都没有选中 Chat，也要清掉旧 Work 选择、Diff、审阅和覆盖确认。写入及注入前重新验证目标归属。

同一 Work 的取消、续跑和回滚互斥。纠偏按 Work 独立防重。切换选择、断线或换 SSE 读取器时，同一守护进程仍在执行的 POST 保留写锁。只有匹配原操作的回调能释放对应锁。已结束的任务不能取消。桌面只对 `paused`、`interrupted_resumable` 提供续跑，发送 `allow_workspace_drift=false`。预览、离线、重同步、目标不匹配以及 `queued`、`running`、`waiting_approval` 均不能提交回滚。运行中纠偏用独立草稿，附件仅取用户明确选中的已上传文件。回执须匹配 Work ID 且 `accepted=true`，只消耗仍未变化的本次输入，保留 Chat 草稿。

**需要人工审阅的 Work**　`app/work/review.rs` 同时检查阶段 `workspace_review_required` 或 `rollback_review_required`、`result.workspace_review_required` 和 Diff 的 `workspace_review_required`。任一要求审阅都要显示原因。保留已观察到的提示，不能因刷新暂时缺字段或重启后状态变为 `interrupted_resumable` 就放行。`result.checkpoint_synced=false` 表示磁盘检查点可能领先 SQLite。

**已失败的任务**　要求审阅且状态为 `failed` 时，只有 `phase=rollback_review_required` 允许核对检查点后另行回滚。部分回滚记账成功会保留原状态、清空 `workspace_fingerprint`，仍可用已验证的 Diff 确认检查点。其他要求审阅的失败任务可能没有保存最终检查点，只能查看历史 Diff。失败任务均不能续跑。

1. 以用户实际看到的 Diff 为准。将 `work_id`、`checkpoint_seq` 和完整 64 位十六进制 `checkpoint_sha256` 映射为 `reviewed_checkpoint` 的 `work_id`、`seq` 和 `sha256`。允许磁盘序号更新，拒绝序号倒退、同序号的已知摘要矛盾、身份缺失或归属不符。
2. 详情或 Diff 尚在加载、读取失败、Diff 待刷新、Work 正在写入或状态不允许时，均不得确认。用户核对工作区和 Diff 后手动确认，此时只更新本地状态。续跑或回滚要另行发起并重新验证身份。
3. 切换选择、断线、重读详情或 Diff、检查点或审阅条件变化时，撤销旧确认。`409 work_workspace_review_required` 要重新读取并审阅。普通回滚遇到覆盖冲突时保留本次检查点身份，另行确认覆盖。人工审阅不能替代漂移检查或覆盖确认。

回滚请求只能由 `app/work/rollback.rs` 根据已显示的 Diff 和当前确认生成。每次提交都要通过 `app/work/writes.rs` 复核选择及操作状态。即使服务端兼容旧调用，桌面端也不能省略以下前置条件。

每个文件单独读取 `rollback_eligible`。只有服务端明确返回 `true` 的文件才提供回滚入口。缺少字段或值为 `false` 时照常展示差异，标注“仅查看”。一组路径中只要有一个文件不符合条件，就拒绝整组回滚，不能悄悄删掉该路径再提交。用户仍可单独选择符合条件的文件。强制确认也要重新核对原请求的全部路径，包括未发生冲突的文件。

| 步骤或回执 | 桌面端行为 |
| --- | --- |
| 普通回滚 | 使用已审阅 Diff 的 `checkpoint_seq` 填入 `expected_checkpoint_seq`，显式提交非空、不重复的 `paths` 和 `force=false`，省略 `expected_conflicts`。全部回滚也逐项列路径。没有检查点时只读，不能替用 Work 记录的计数器。 |
| `409 work_rollback_conflict` | 核对 Work、路径及摘要归属。保留原请求的全部路径，列出冲突和覆盖风险，允许保留现状或重读 Diff。旧确认、空清单、重复路径和越界路径均不能授权覆盖。 |
| 用户再次明确确认覆盖 | 新建幂等键，沿用原路径全集和同一检查点，设置 `force=true`。将完整审阅过的冲突列表连同每个路径的原始、预期和实际摘要原样放入 `expected_conflicts`。不能只发冲突文件、截短的显示摘要或一个布尔值。 |
| `409 work_checkpoint_changed` 或 `409 work_rollback_conflicts_changed` | 立即作废旧确认，重新读取并审阅 Diff，从普通回滚重新开始。即使只变了一个摘要，也禁止自动重试强制回滚。 |
| 成功回执 | 按原请求核对 Work、非空工作区指纹、各路径对应的操作类别，以及恢复、删除、已还原跳过三组是否互斥并完整覆盖原路径。强制回滚还要核对完整冲突集合。历史 Diff 仍列出某个文件，不能据此断言它没有恢复。 |
| `500 work_rollback_partial` | **至少一个文件操作已完成，随后回滚中断。** 作废旧 Diff、审阅和覆盖确认。校验通过才展示实际操作、停止原因和记账状态。核对要求见下文。禁止自动重发。 |
| `500 work_rollback_bookkeeping_failed` | **磁盘操作已完成，SQLite 记账失败。** `details.work_id` 和 `details.outcome` 都通过校验后才逐项展示结果。回执缺损或归属不符时列出原提交路径，提示文件可能已变。两种情况都要清掉旧 Diff 和确认，要求核对工作区与记录。严禁重放该请求，不能换键、强制回滚或用普通核对按钮解除。 |
| 结果未知 | 超时、断线后没收到有效回执、HTTP 408、其他未能确定结果的 5xx、解码失败或成功回执不匹配时，列出原提交路径。重新获取 Diff，逐项核对工作区后由用户明确确认。确认只解除未知结果对相应路径的限制，不能自动重发。 |

**部分回滚的核对要求**

1. `details.work_id` 和 `details.partial.work_id` 都要匹配原任务，`bookkeeping_saved` 须为布尔值。`partial.restored_files` 只接受原本被修改或删除的文件，`deleted_files` 只接受原本新建的文件。两组至少有一项，不能重复、交叉或超出原选择。`forced_conflicts` 必须恰好等于这些已执行路径上用户确认过的冲突，逐项比对完整摘要。
2. `reason=conflict` 或 `io` 时，`failed_path` 必须属于原请求。写完后再次检查仍可能发现冲突，故中止路径也可出现在已执行列表中。`reason=fingerprint` 表示工作区扫描失败，`failed_path` 必须为 `null`。此回执没有 `skipped_already_clean` 或 `new_workspace_fingerprint`，未列出的路径只标“无写入回执”，不能断言未改动。
3. `bookkeeping_saved=true` 时，重新读取 Diff、人工核对当前检查点后才可另选文件，以新键从普通回滚开始。`false` 时仍展示校验通过的已执行操作，但同一或更早检查点不得重复提交原范围。回执损坏时仅列本地记录的原请求范围，执行相同限制。普通的未知结果核对不能解除部分回滚保护。

`app/work/receipts.rs` 按原 Work、项目与父 Chat 保留提交范围和回执。切换任务或断线不能释放仍在执行的回滚锁。迟到的回执只更新原任务，返回原任务仍应看到核对依据。`rollback_blocked` 保护同一或更早检查点中的相关路径，更新的检查点另行判断。多文件回滚没有整体事务保证。桌面记录仅存在于本次运行的内存中，重启桌面后必须另行核对磁盘和服务记录。

### 3.4 审批、急停与面板

**全局审批队列**　使用 `GET /v1/approvals?status=pending`，不能按当前项目、Chat 或 Work 过滤。恢复组沿用 `features/approvals.rs` 的同一校验，拒绝空白或重复的 `approval_id`，按审批服务的 `seq` 先来先显示。SSE 信封的 `seq` 用于事件回放，不能拿它排审批顺序。Work 详情的 `pending_approvals` 也不能替换全局列表。

| 发生的事 | 应当怎么处理 |
| --- | --- |
| 到达 `approval_requested` 或 `approval_resolved` | 请求事件可能迟到，只标记队列失效并合并读取，不能凭事件直接生成可操作卡片。已处理事件按 `approval_id` 立即移除。推送或处理回执使在途旧列表失效时，重新读队列。 |
| 用户准备处理 | 每个 `approval_id` 单独防重。预览、离线、恢复、快照在途、失效或读取失败时禁止提交。GET 失败提供手动重读。不要定时轮询，也不要自动重试写入。 |
| 返回处理结果 | 核对审批 ID、决策以及回执实际提供的各项归属。Boost 子任务的 `scope_id` 可为 `boost-worker:<UUID>`，可同时有 `work_id` 和 `chat_id`。不同子任务可共享 `call_id`，不能据此把它们合并。 |
| 另一客户端已处理 | `409 approval_already_resolved` 身份吻合才移除并提示已处理。结构化 `404 not_found` 仅在 `entity=approval` 且 ID 匹配时移除。身份矛盾或其他错误重新核对队列。 |
| 断线或子任务结束 | 断线使旧审批读取和操作上下文失效，同一守护进程仍在执行的审批 POST 继续按 `approval_id` 持锁，未确认的决策由恢复快照核对。子任务结束只触发必要的核对，不能批量移除同 Work 的审批。近期处理记录最多保留 20 条，不能用作永久终态依据。 |

- **急停**　按第 3 节立即发送。旧健康检查、租约查询和复位回执均不能覆盖新的急停。复位需要当前租约代次的人工确认，携带本次急停的 `expected_stop_id`。遇到 `emergency_stop_changed` 重新读取，要求重新检查。没有连接或后台任务启动失败时明确报告未确认，不能显示已停止。
- **模型池**　编辑按 ID 定位。保留用户未修改的模型列表、默认项、方言、能力标志和扩展配置。密钥留空沿用原值，切换或取消后丢弃旧输入。完整绑定列表到达前禁写。批量保存只返回本次写入的角色，按请求顺序核对并逐角色合并，保留未提交角色与显式的零值。
- **记忆中心**　记忆写入按已知的 `chain_id` 互斥，未知链只按条目 ID 防重。恢复历史版本可以替换同链的其他活动头。只在当前筛选匹配时合并，旧版本不得覆盖新版本。思考线消失或被合并时清除对应选择与在途条目读取。
- **Dream**　手动触发与取消分别防重复。取消回执只表示请求结果。HTTP 或 SSE 确认终态后立即废弃受影响的旧读请求，迟到的运行中状态不得覆盖终态。页面不可见时保留刷新标记，返回时复用事件之后发出的读取。空闲帧不查网络。

### 3.5 三档请求与继承

只用 `OrchestrationProfileKind` 表示用户的执行档位。`Standard` 为单代理，`Boost` 由协调者按需委派至多一名专员并独立核验，返修仍交同一名专员，`Pro` 使用动态多代理与事件驱动 Swarm。传输值依次为 `standard`、`boost`、`pro`。新请求不得发送 `deep_research`。旧数据由服务端迁移，客户端按响应值展示，不能擅自把收到的 `boost` 改成 `pro`。

| 操作 | 发送规则 |
| --- | --- |
| 新建 Chat | 必须带 `title_locked`、`pinned`、`execution_tier`。侧栏创建时依次为 `false`、`false`、`"standard"`，思考强度未指定。 |
| 普通发送 | 发出当前选择的 `execution_tier` 和 `expected_branch_id`。指定的执行档位、思考强度随用户消息一起保存，分支冲突不能先改会话默认值。思考强度为空表示沿用会话，若会话也未设置则沿用模型绑定。清空会话原值走第 3.6 节。 |
| 从节点分叉 | `BranchNodeRequest` 沿用会话设置。不要把输入框未提交的档位写到新分支，也不要为此先单独 PATCH 会话。 |
| 直接新建 Work | `StartWorkRequest.execution_tier = None` 时省略字段。有 `parent_chat_id` 时由服务端在创建事务内读取父 Chat 档位，独立 Work 则为 Standard。显式 `Some(Standard)` 可覆盖 Pro 父会话，不能将其省略。 |

档位与思考强度、预算、绑定模型和权限保持独立。不要把能力门槛 `ExecutionTier`、模型角色 `boost_*` 或“沿用会话”当成执行档位。界面不能暗示 Boost 会并行启动专员团队或 Pro 会自动换用更强的模型。

### 3.6 PATCH 的保留、清空和赋值

只发用户修改过的字段及必需版本。下表的五个字段使用 `Option<Option<T>>`。外层 `None` 省略键并保留原值，`Some(None)` 发送 `null` 清空，`Some(Some(value))` 发送新值。通过 `api/client.rs` 的 `merge_patch_json` 仅发送一个 `Content-Type: application/merge-patch+json`。旧 `application/json` 中的可选字段为 `null` 仍表示不改，旧服务可能忽略清空，需核对回执或读回结果。

| 更新对象 | 可清空的字段 | 必须保留的条件 |
| --- | --- | --- |
| `UpdateProject` | `workspace_path` | 解绑用 `{"workspace_mode":"none"}`。保留 `bound_local_dir` 时路径必须非空。 |
| `UpdateChat` | `project_id`、`reasoning_effort` | 只改名就只发 `title`。清空思考强度只发 `{"reasoning_effort":null}`，不得同时移除项目。 |
| `UpdateMemoryPatch` | `source_chat_id`、`source_node_range` | 必带 `expected_version`。解锁只发当前版本和 `"user_locked":false`。核对同链的新 ID、指向旧 ID 的 `previous_version_id` 和递增一的版本，按 `chain_id` 替换活动行。之后用新 ID 和版本修改或删除。 |

保留明确提交的 `false`、`0` 和契约允许的空串、空数组。禁止将旧整包请求直接改成合并补丁，也不要把清空语义扩展到其他字段。遇到 `409 cas_conflict` 先重读版本，保留用户编辑，禁止自动覆盖。

项目记忆和思考线沿用普通 JSON PATCH。思考线普通编辑带 `expected_version`。当前版本为 3 时，清空摘要发送 `{"expected_version":3,"summary_line":""}`。合并时只传 `merge_into_thread_id`，该路径忽略编辑字段且不检查版本。合并与编辑须分开提交。

## 4. 完整桌面端功能范围

桌面端属于完整产品交付范围，须覆盖 PRD 中的主壳与 Chat、模型池和记忆中心、会话树变更与多点备注、Emoji 回应、原生智能 UI、附件/截图和完整资料空间、三档 Work、Diff 审阅/回滚、审批与急停、IDE/AI-Tab、Canvas/网页源码备注、连接器及规定动效。这里规定能力范围，不预设普通控件的具体样式或每种操作的微交互。缺失的后端/API 契约也是完整交付的工作块，须先明确定义再实现；不使用前端假数据或空壳入口伪装能力。

实现时按下面的契约映射逐项核对，不猜接口、字段或副作用：

| 前端能力 | API V1 契约位置 | 实施要求 |
| --- | --- | --- |
| 连接状态和首次加载 | §1 发现、§2 鉴权、§4.1 Health、§4.2 Capabilities | 发现 Daemon 后在后台读取健康和能力状态。请求统一带 Bearer header，显示离线、401 和服务错误状态。 |
| 左侧项目、Chat 导航 | §6 Projects、§7.1 Chat CRUD、§9.1 Works | 按 API 返回的项目和会话加载。独立 Work 与 Chat 派生 Work 按返回字段区分。 |
| Chat、会话树和压缩导航 | §7.2 Tree/Outline/Node Window、§7.3 Messages/Interrupt、§7.4 Tree Mutations、§7.5 Reactions、§10 Events | 消息长列表按 node window 加载。编辑、分叉、撤回、撤销、切换分支使用对应 endpoint，并按返回的 `side_effects` 呈现结果。 |
| 划词多点备注与文件输入 | §5 Artifacts、§7.3 `SendMessageRequest`、§9.1 `WorkInjection` | 文件或截图用 raw binary 流式上传为 artifact，单个文件不超过 API 的 `64 MiB` 限制。Chat 使用 `attachments`，运行中的 Work 使用 `/inject` 的 `artifact_ids`。备注作为 `annotations` 随 Chat 消息发送，不伪造独立保存 API。 |
| Chat 与 Work 执行档位 | PRD §3.3、§5.1，API §7.1、§7.3、§9.1 | 按第 3.5 节区分新建会话、普通发送、分叉和新建 Work。 |
| 项目、Chat、记忆与思考线更新 | API §2.5、§6–8 | 按第 3.6 节区分保留、清空和赋值。思考线合并单独处理。 |
| 模型池和记忆中心 | §4.3–4.5 Settings/Providers/Bindings、§6.2 Project Memories、§8 Memories/Mesh/Threads/Dream | 只使用列出的读写端点。模型密钥仅在用户输入时发送，读取 DTO 的脱敏字段，不回显密钥。 |
| Work、Diff、审批和桌面控制 | §9.1–9.4 Works/Diff/Rollback/Approvals/Lease/Emergency Stop | CAS 冲突、审批已处理、租约变化按错误 envelope 和事件展示，不自行重试写请求。急停一键立即提交，不等待确认。急停复位仅在用户人工检查后开放。 |
| 实时更新和恢复 | §10 Events | 事件作为增量通道，REST 快照作为恢复依据。遵守上文 SSE 解析、游标、去重和 `resync_required` 流程。`agent_reasoning_delta` 按第 3 节以常态收起、可展开的思考折叠条显示原文，并遵守其不可重放、不落日志、不拼装 Thinking Threads 的约束。 |

### 写入结果不明时如何处理

`app/replay.rs` 供普通发送、分叉、编辑、Work 纠偏、取消和续跑共用。传输中断、HTTP 408、429、5xx 或无法校验的成功回执，都可能让客户端无法判断写入结果。保留原草稿和附件，先核对会话或任务状态。相同请求再次提交前，用户要单独确认已核对。确认只改本地状态，普通发送键、回车、重连、重新加载和迟到回调均不能代为确认或发请求。

- 每次提交只允许一个在途请求。重新检查目标、请求内容、选择、连接和核对记录。换分支、切任务、重连或核对后原键过期，都不能沿用旧确认。修改请求或目标属于新操作，发新键。取消和续跑还检查任务状态与更新时间。
- 本地准备失败或后台任务未启动时，释放本次操作的锁并保留输入。首次请求未发出时直接允许重试。若已有更早的未知结果，恢复那次请求和原始期限，撤销本次用过的核对。服务端明确返回纠偏 `accepted=false` 时显示拒绝，不能当作本地未发送。
- 原键只可能用于同一守护进程、同一路径和查询、完全相同请求体的同一次操作。期限从首次发起算起，严格小于 10 分钟，重试不能延长。按当前事件流返回的 `epoch` 核对服务身份。新旧均缺失时只允许原连接和原恢复代次使用旧键。身份不明、服务更换或超期时，用户核对后若仍决定提交，按新操作发新键。
- 守护进程最多缓存 1,024 项，单条响应上限 2 MiB。普通 POST 只缓存成功响应。文件回滚还缓存符合限制的 5xx 回执，同键同请求只取原结果。原请求中断或回执无法缓存时，后续同键请求可收到 `500 work_rollback_outcome_unknown`，按第 3.3 节核对，禁止自动重发。回滚 4xx 只供并发等待者共享。记录可能提前淘汰，复用键仍有重复执行风险。桌面核对记录、请求内容和键只留在内存，不写日志、诊断或偏好文件。上传工件使用内容寻址。文件回滚按第 3.3 节单独处理，记账失败严禁重放。

原生 Generative UI 属于 PRD 完整目标，但当前 `API_V1.md` 没有定义 `ui_spec`、增量 UI 更新、用户事件回传或持久化协议。旧讨论文档也明确这些名称只是概念。前端可以按 Rune 预留受控渲染边界，现阶段不得发明 API payload，也不得执行 Agent 返回的任意 HTML、JavaScript 或本机代码。直到协议获批并进入 API 文档，聊天保持现有文本和图片呈现，Generative UI 协议、运行时和受控渲染器作为同一完整交付中的独立工作块跟踪。

### API 契约缺口与当前处理

| 能力 | 当前边界 | 执行要求 |
| --- | --- | --- |
| SSE 重新同步 | `resync_required` 提供 `latest_seq`，Chat/Work 快照没有明确的 `as_of_seq`。 | 按 API 文档重拉快照和恢复游标，不假设快照与事件序号原子对齐。若实测出现尾部重复或遗漏，记录为 API 契约问题，不私造水位字段，也不声称无损恢复。 |
| Generative UI | `API_V1.md` 尚无 UI schema、增量/事件、权限、持久化和恢复协议。 | 只预留受控渲染边界。协议获批并写入 API 前，不实现生成 UI，不执行 Agent 返回的任意代码。 |
| 新建 Work 时附加文件 | [API 第 9.1 节](./API_V1.md)已定义 `StartWorkRequest.dispatch_spec.artifact_ids`。目前只确认初始提示会列出这些 ID。 | 新建 Work 的附件入口保持关闭。用文件正文中的唯一标记验证实际读取，再核对缺失和无权限时的提示。运行中的 Work 仍走 `/inject`。 |
| 资料空间 | API 目前能上传与按 ID 读取 artifact，但不能列出、搜索、组织或归档资产。 | 补齐资料库 API 和界面后完整交付；在依赖完成前不呈现空管理页。 |
| 本机截图 | 现有 API 只提供 artifact 上传，没有屏幕采集端点。 | 使用 Rune 无关的 `platform/` 本机采集适配，再经 artifact API 上传。平台能力缺失时显示不可用原因，不用示例图冒充真实结果。 |
| 桌面偏好持久化 | 现有 `platform/display.rs` 读写本机 `desktop-display.json`。Daemon 的通用设置没有已批准的桌面偏好键。 | 沿用串行写入，保留未知字段，不用默认值覆盖损坏文件。跨端同步需要另定键名、类型和默认值。 |
| IDE 与 AI-Tab | API §11 已定义 `POST /v1/ide/complete`，当前守护进程尚未挂载。 | 对照现有契约接通服务端和编辑器，验证取消和过期响应后再开放入口。 |
| Canvas、网页源码映射和连接器 | 属于 PRD 完整目标，当前存在 API 或运行时缺口。 | 将契约、后端与桌面 UI 纳入同一完整交付的工作块，依赖未就绪时不展示伪数据或空壳入口。 |

PRD 示意图中的主界面由**左侧栏、中间主舞台、右侧工作面板**三个主要区域组成。贴近中间主舞台右缘的压缩导航条是聊天区的辅助导航，不单独占用第四个主栏。它与后端 4-Zone Prefix-Cache 属于不同概念，界面不展示后端缓存分区。

沿用[布局与尺寸](./DESIGN_DECISIONS.md#2-布局与尺寸)。默认窗口 1280×820，最小 1040×680。按 Rune 的 `cx.window_width()` 读取布局点宽度，界面缩放已经计入，不能再除一次屏幕 DPI。只要窗口宽度变化就按当前值布局，不把自动收起写成手动偏好。

- 主舞台至少 520 点。左栏和停靠右栏的标称宽度分别为 260 和 360 点。空间不足时由两侧让出宽度，尤其检查 1100 点和 1180 至 1183 点。手动折叠后保留重新展开入口。
- 有对话时压缩导航条通常宽 44 点，低于 1180 点时收窄为图标条，保留预览、跳转与收起操作。用户主动隐藏后，跨过阈值不自动打开。
- 低于 1100 点时，右栏改用独立开关的抽屉。按 `Ctrl+\` 或点击“面板”都能切换。抽屉打开时临时收起左栏，关闭后按原偏好恢复。改变宽度或切换抽屉不能清空草稿、切换选中的 Work 或遮挡急停、输入和发送或停止操作。
- 长模型名、长路径和批量附件不能把相邻操作推出视口。Diff 保留完整文件路径、增删统计和符合条件的回滚入口。超出可用高度的附件、项目和会话可滚到末项。

IDE、Canvas、网页备注、插件生态、移动端、触控手势和完整资料空间都属于同一产品目标，按独立工作块实现并在完整交付前集成。资料库列表/搜索/归档 API 等依赖需要先完成契约与服务端实现，期间不制作空壳页面或模拟后端功能。

## 5. 工作块实施与集成验收

### 5.1 给实施模型的工作入口

在仓库根目录定位 `apps/desktop/Cargo.toml`，确认包名为 `openo1-desktop`，二进制为 `OpenO1`。下表的路径均相对 `apps/desktop/src/`。先找现有命令、处理函数与相邻测试，再补 UI 或缺失的业务逻辑。

| 本次改动 | 沿用的入口 | 至少核查一个反例 |
| --- | --- | --- |
| 会话列表和阅读位置 | `ui/adapter/navigation.rs`、`app/window.rs`、`app/branches.rs`、`ui/adapter.rs` | 连续两次跳转或 A → B → A 后，让旧 200 和旧 401 最后返回。选中项、滚动目标和新请求的加载状态不变。 |
| 输入、附件、编辑和分支 | `ui/adapter/drafts.rs`、`ui/adapter/mutations.rs`、`ui/adapter/previews.rs` | 等待回执时继续打字、更换同名附件或切换分支。新草稿不丢失，旧回执不抢回当前回合。 |
| 执行档位 | `ui/sidebar.rs`、`ui/composer.rs`、`ui/adapter/drafts.rs`、`features/works.rs` | 同一 Pro 父会话分别省略档位和显式指定 Standard，读回必须分别为 Pro 和 Standard。独立 Work 省略后为 Standard。 |
| PATCH 更新 | `api/dto.rs`、`api/client.rs`、`features/chat.rs`、`features/memory.rs`、`ui/adapter/panels.rs` | 先改名或解锁，确认其他值未清空。再逐个清空来源，旧版本必须冲突。项目更新调用仍需补齐。 |
| 恢复和推送 | `api/event_io.rs`、`api/sse.rs`、`app/state.rs`、`app/recovery.rs`、`ui/adapter/callback_tests.rs` | 正游标缺 `epoch` 时分别测试正常回放和强制恢复。让最后一项读取失败或服务在恢复中重启，旧游标不可提前推进。 |
| 思考折叠条 | `app/events.rs`、`app/thinking.rs`、`app/state.rs`、`ui/message.rs` | 用合成片段验证跨标记重连先收到重同步指令，恢复后同流继续接收新片段，首条片段前断线也有提示。换分支后不能看到旧原文。 |
| 结果不明的写入 | `app/replay.rs`、`ui/adapter/drafts.rs`、`ui/adapter/mutations.rs`、`ui/adapter/works/injection.rs`、`app/work/writes.rs` | 制造 408 或回执不符。核对动作本身不得写入。核对后再重连、过期或换目标，旧确认不能放行原请求。 |
| Work 审阅和回滚 | `app/work/review.rs`、`app/work/rollback.rs`、`app/work/receipts.rs`、`ui/right_panel/receipts.rs` | 比较磁盘序号领先和同序号摘要矛盾。强制确认前让未冲突文件变为只读。切走后分别返回部分回滚、记账失败和未知结果。核对实际操作、停止路径和同一检查点的解锁条件。 |
| 审批和桌面控制 | `app/approvals.rs`、`ui/adapter/control.rs`、`features/approvals.rs`、`features/system.rs` | 两个子任务共用 `call_id`，另一端只答其中一项。迟到的列表不能复活它，另一项仍可处理。旧复位晚于新急停返回，仍保留新急停。 |
| 模型池与记忆 | `ui/models_view.rs`、`ui/memory_view.rs`、`app/panels.rs`、`ui/adapter/panels.rs` | 局部回执不能删除其他角色。Dream 在后台结束后，过期列表不能覆盖新结果。 |
| 长列表、视觉和动效 | `ui/stage.rs`、`ui/compress.rs`、`ui/message.rs`、`ui/motion.rs`、`ui/tokens.rs` | 同长度数据换内容、切换主题或开启减少动态后，缓存不能显示旧文本、旧颜色或旧回调目标。 |
| 窄窗口和缩放 | `ui/shell.rs`、`ui/sidebar.rs`、`ui/right_panel.rs`、`ui/composer.rs`、`ui/shell/layout_tests.rs` | 在最小窗口打开抽屉，再改宽度。核对编辑框和急停的实际命中区域、滚动末项和确认按钮。 |

对文件拖放使用 `ui/shell.rs` 上的 `El::on_drop_files`，Windows 启动参数走 `main.rs` 的 `App::on_open_args`。全局截图和本机文件处理继续走 `platform/` 与后台上传。不要把文件读取、图片解码或请求放进视图构建函数。

### 5.2 运行和验收

从仓库根目录执行。日常功能改动保持锁文件不变，按改动范围运行已有测试。对于窗口、动效或交互改动，再运行相关场景和真实窗口。

```powershell
cargo check --locked --manifest-path apps/desktop/Cargo.toml
cargo test --locked --manifest-path apps/desktop/Cargo.toml
cargo test --locked --manifest-path apps/desktop/Cargo.toml ui::shell::layout_tests -- --test-threads=1
cargo run --locked --manifest-path apps/desktop/Cargo.toml -- --list-scenes
cargo run --locked --manifest-path apps/desktop/Cargo.toml -- --scene shell --snap target/frontend-shell.png --settle
cargo run --locked --manifest-path apps/desktop/Cargo.toml -- --scene chat-long --tree target/frontend-chat-tree.json --settle
```

需要定向检查时，在测试命令末尾追加模块名，如 `ui::adapter::panels::tests` 或 `app::work::tests::safety`。确认输出里确实有匹配的测试。`shell` 和 `chat-long` 只用于调试版预览，不能访问真实 Daemon 或作为业务验收结果。

联调时在独立终端启动 `cargo run -p openo1-daemon --bin openo1d`，再启动 `cargo run --locked --manifest-path apps/desktop/Cargo.toml`。两端使用同一隔离的 `OPENO1_HOME` 和可恢复的工作区样例。记录实际执行的命令、构建、用例数和未覆盖项。按证据分别报告结果。

- 静态核对确认代码路径和契约。测试函数存在或 `rustfmt` 能解析，只能证明有源码。
- 单元测试可验证状态迁移、回执校验和重试限制。Rune 无窗口测试可检查布局与本地点击。不接守护进程的预览不能证明请求正确。
- 用独立客户端和真实 HTTP/SSE 核对审批抢答、重连、请求次数与失效回执。文件回滚还要比对每个实际文件、检查点和 SQLite 记录。只读 Diff 不算写盘验收。
- 用真实设备和供应商分别验收窗口、中文输入法、平台快捷键、混合 DPI、模型调用和帧率。保留历史结果对应的代码范围，后续修改需要重新运行相关测试。

## 6. 视觉方向与动效硬约束

### 视觉方向

- 采用珍珠白或暖白底色、低饱和虹彩、深炭色文字和细分割线，整体克制、安静并适合长时间阅读。
- 颜色强度、具体字体、圆角数值、控件尺寸和普通页面交互细节由实现模型结合 Rune 能力决定。不得为了匹配调试工具而把深色开发控制台定为正式产品主题。

### 动效

动效参数以 [流体动效研究](./discussions/2026-12-17-fluid-motion-physics-and-apple-skill-research.md) 与已落地的全局权威 Skill **`openo1-fluid-motion`**（`%USERPROFILE%\.agents\skills\openo1-fluid-motion\`，Rune 原生适配见 `references/openo1-rune-and-mapping.md`，弹簧解算见 `scripts/spring_math.py`）为准。下列参数是产品约束，需用 Rune 的原生动效与绘制能力表达，不能引入 React Motion 或 CSS 动画作为主 UI 的隐形依赖。

- 屏内位移使用初始速度为零的二阶弹簧。避免通用 `ease-out` 和 `ease-in-out` 位移曲线。
- 高频胶囊、指示条和压缩导航约 `275–330 ms`，`bounce` 约 `0.12–0.15`。普通容器展开收折约 `305 ms`，`bounce = 0`。物理压叠撞击约 `400 ms`，`bounce` 约 `0.30–0.34`。
- 弹层采用“快壳慢芯”。外壳约 `50–67 ms` 展开，内容以 `25–33 ms` 间隔错峰显现，总时长不超过 `200 ms`。
- 局部柔焦只用于小面积文本或胶囊，模糊半径约 `4 px`，时长不超过 `220 ms`。不得用持续的大面积模糊承担层级或布局表达。
- 按压反馈约为 `scale(0.97)`。失败反馈采用衰减的 `7.5 Hz` 水平抖动。
- Token、预算和计数使用等宽数字，并采用按位滚动的数字变化方式。
- 动效应可中断，连续状态更新不得积累过期动画。用户启用减少动态时，削减位移和模糊并保留状态变化可辨识性。透明度偏好降低时，将半透明面降级为不透明底色。
- 高负载动效期间优先保证交互帧率。降低背景动态效果的更新频率或细节，不牺牲前景操作反馈。

上述约束规定物理观感和时序。普通按钮、菜单、滚动和空状态等非动效细节，若 PRD、API 或安全语义未明确，留给实现模型做一致、易懂的设计。

## 7. 交付前核对

1. **范围**　按 PRD 第 3、7、8 章及相关 API 复核目标。接口尚未定义时，先补契约、权限、失败与恢复语义，再落实服务与界面。不要以假数据、空入口或删除需求代替实现。
2. **职责**　普通组件发出 `Command`，由 `ui/adapter/` 调度后台任务。接口定义归 `api/`，端点调用归 `features/`，独立业务状态归 `app/`。用 `rg -n '^\s*(?:use|pub use)\s+(rune|rune_kit|rune_perf_monitor)\b' apps/desktop/src/app apps/desktop/src/api apps/desktop/src/features apps/desktop/src/platform` 辅助排查框架依赖，再核对全限定调用和类型字段。
3. **回调**　写明谁拥有结果、何时过期、失败时保留什么。用已有请求代次或操作标识处理成功、失败和后台任务未启动三条路径。过期回执不能释放新操作的锁。不要为了简化状态管理禁用正常的跨页面操作。
4. **验证**　按第 5 节报告实际命令、测试结果和未覆盖的设备条件。性能工作用同一构建和场景做前后对照，列出样本量、p50/p95、超预算比例及缺失指标。没有稳定证据时保留原实现并报告不确定性。

## 8. 参考资料

- [OpenCode v2.6.0 发布说明](https://opencode.ai/changelog/v2.6.0)
- [OpenCode Rune 桌面端依赖清单](https://github.com/anomalyco/opencode-rune/blob/015fd9139798e77a7f8a1de9cf5e7d4be256acb8/Cargo.toml)
- [OpenCode Rune 源码](https://github.com/anomalyco/opencode-rune)
- [Rune UI 框架](https://github.com/anomalyco/rune)
- [Rune 架构说明](https://github.com/anomalyco/rune/blob/d1bc8097ac0fc9231a1e20c6ba032f9107046232/ARCHITECTURE.md)
- [固定 revision 的 Rune README 与依赖说明](https://github.com/anomalyco/rune/blob/d1bc8097ac0fc9231a1e20c6ba032f9107046232/crates/rune/README.md)
- [固定 revision 的 Rune 示例索引](https://github.com/anomalyco/rune/blob/d1bc8097ac0fc9231a1e20c6ba032f9107046232/examples/README.md)
- [固定 revision 的 Rune 性能监视器](https://github.com/anomalyco/rune/tree/d1bc8097ac0fc9231a1e20c6ba032f9107046232/crates/rune-perf-monitor)
- OpenO1 的 [PRD](./PRD.md)、[API V1 契约](./API_V1.md)、[动效研究](./discussions/2026-12-17-fluid-motion-physics-and-apple-skill-research.md) 和 [Generative UI 设计讨论](./discussions/2026-10-10-generative-ui-native-capability.md)
