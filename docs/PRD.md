# OpenO1 产品需求文档（PRD）

- **产品名称**：OpenO1（Local-first 个人智能体 / Personal Agent）
- **修订日期**：2026-12-18
- **产品交付策略**：只有一个完整产品交付目标，不按产品版本分期或删减范围。工程按可验收工作块推进，每个工作块都须完成自身范围的契约、实现、测试和块级验收；所有工作块齐备后统一进行跨端集成验收，并作为一个整体交付。
- **状态**：产品完整范围已统一覆盖后端与 CLI、Rust + Rune 桌面端、IDE/Canvas/受控 Generative UI、资料空间、连接器、移动端与性能/安全验收。桌面客户端经 `/v1/*` HTTP/SSE 契约接入 `openo1d`；具体工作块与当前缺口见第 8 章。
- **核心参考与关联架构文档**：
  - [OpenO1 Local Daemon HTTP/SSE API 契约（v1）](./API_V1.md)
  - [Heraclitus / BOOST 中心编排架构 ADR](./decisions/2026-12-15-heraclitus-boost-architecture.md)
  - [Boost 执行档位产品需求文档（PRD）](./BOOST_PRD.md)
  - [DSH 启发的 Harness 架构设计方向](./discussions/2026-08-13-dsh-harness-design-notes.md)
  - [Spatiotemporal Composability 与热插拔运行时笔记](./discussions/2026-08-13-spatiotemporal-composability-notes.md)
  - [原生 Generative UI 能力设计](./discussions/2026-10-10-generative-ui-native-capability.md)
  - [模型可操作的 Session / Reasoning Tree 设计](./discussions/2026-08-13-model-operable-session-tree.md)
  - [参考视频丝滑动效物理学与苹果动效 Skill 调研](./discussions/2026-12-17-fluid-motion-physics-and-apple-skill-research.md)

---

## 第 1 章｜产品愿景、定位与设计第一性原理

### 1.1 产品定位

**OpenO1** 是一个 **Local-first 个人智能体（Personal Agent）**，由统一的 **Rust 核心引擎** 驱动，覆盖三端协同形态：

1. **桌面端（Desktop）**：完整主战舱（三主区交互工作台、原生智能 UI、纯正 IDE、受控 Canvas 预览、资料空间与流体动效体验）；
2. **CLI**：轻核心终端入口（共享同一 Rust 内核与本地数据，保留核心对话、Work/Boost/Pro 调度与工作流执行能力，不含桌面端专属视觉与交互组件）；
3. **自研轻量移动端（Mobile Web / PWA / 独立 App）**：连回用户本地 Rust 引擎，承接碎片化语音/随手拍输入、跨端随时随地畅聊、后台 Work 进度查看与移动端安全审批。

### 1.2 核心宗旨与对标超越

OpenO1 的核心宗旨是：**研究并工程化地实现“把充足的计算与推理预算，稳定、可预期地转化为实质性更高的交付质量”。**

现阶段同类重度多 Agent 框架（如 DeerFlow 2.0）在实际体验中暴露出三项结构性短板：
- **效果上限不足**：即便开到最高档（Ultra / Subagent Mode），实质产出质量仍与在普通 Harness 中直接调用 API 拉不开明显差距；
- **编排死板**：偏向固定的“Lead Agent 拆解 -> 扇出 Subagent -> 汇总”线性星型流程，缺乏围绕问题动态演化的独立模块回环与强证伪机制；
- **体验笨重卡顿**：重容器化与重服务部署导致交互繁琐、响应迟钝，缺乏个人日常陪伴感与高密度精细交互。

OpenO1 以 **Chat（T1）+ Work（T0）** 双核架构与 **极度模块化、可热插拔、事件驱动** 的 Rust 运行时彻底破局。

### 1.3 两大王牌核心支柱

1. **支柱一｜日常深度陪伴 & 互动式求知伙伴（Chat · T1）**
   - 手机与电脑随时畅聊、深度理解用户、对话丝滑不卡顿；
   - 拥有极强悍的**双轨五层记忆**与**多主题思想演化思考线**，成为真正“随经历共同成长”的伙伴；
   - 深度讨论用户的一切奇思妙想；当用户对某个知识领域产生兴趣时，Chat 主动检索素材与精准配图，利用**原生智能 UI** 现场编写并编译可交互教学页面生动讲解（是否发起反问或设置小实验由模型自主判断）；
   - 当用户需要认真调研时，Chat 可随时拉起一个或多个 Work 异步并行调查并汇总结论；每个 Work 可独立选择 Standard、Boost 或 Pro。

2. **支柱二｜极限攻坚 & DeepThink 级深思熟虑交付（Work + Standard / Boost / Pro · T0）**
   - 让**非前沿智力的模型**依靠合适的执行档位、真实工具链、独立验证与充足预算，系统性挑战前沿高难度开放问题：
     - **前沿未解数学问题探索**（如哥德巴赫猜想、朗道猜想、P vs NP 等探索与局部命题验证）；
     - **极限算法性能优化**；
     - **复杂软件开发与大型软件重写**；
   - `Standard` 满足常规单 Agent 工作；`Boost` 采用报告所示的单子 Agent 委派和独立核验闭环；`Pro` 承接原 Boost 设计中的动态多 Agent 编排、事件驱动 Swarm 与复杂工作流。
   - 同时在日常高价值工作（如深度调研、技术方案设计、复杂排查）中，稳定交出有证据支撑的高质量结果。

### 1.4 五条不可动摇的架构第一性原理

1. **极致灵活与全链路热插拔（DSH / Cordis 万物皆插件）**：底层仅保留极小且稳固的恢复层（Checkpoint、回滚、权限与不变量校验），上层所有工具、Prompt 片段、工作流、Boost / Pro 编排策略、UI 组件均封装为独立可热插拔、可撤销副作用的 Capability 单元。
2. **表象单向、底层同构与 Subagent 式汇报**：产品交互层严格维持 `Chat -> Work` 单向调用（Work 不可反向随意发起新 Chat）；但架构底层二者属于同一种 Agent 运行时实体——Chat 自身保留轻量联网与本地写文件能力，同时通过提示词引导将真正的工作交由 Work 后台执行；Chat 唤起子 Work 后可像监管子 Agent 一样实时追踪、打断、纠偏与注入文件，子 Work 完成后（或遇阻塞升级时）亦按 **Subagent 汇报主 Agent** 模式主动将结构化结果汇报回主 Chat；从更深层数据视角看，Chat 本身亦是一个贯穿长期的庞大持久化 Work 项目。
3. **Local-first 与用户主权**：所有原始聊天记录、双轨五层记忆、聊天织网、思想演化思考线、资料空间文件、去重图片池、工作区快照与执行产物全部存放在用户本地，完整归属用户。
4. **DeepSeek 主力务实边界与 Prefix-Cache 友好**：以 DeepSeek 作为默认主力基线，但保持模型端点开放；通过 `ProviderDialect` 隔离各供应商差异，不将私有字段泄漏到上层。Chat 上下文遵循稳定的 4-Zone 顺序与追加式记忆注入规则，控制稳定前缀变动以提高 Prefix-Cache 复用率。
5. **宁静技术（Calm Technology）与电影级流体交互**：将“流光溢彩珍珠白”不仅作为审美外衣，更升华为外围静默状态感知场；全链路动效严格以已归档 60fps 参考视频的物理参数与光学语法为唯一准绳。

### 1.5 明确非目标（Out of Scope）

| 类别 | 明确边界说明 |
| :--- | :--- |
| **不做主动打扰型“晨间洞察”** | Dream 仅在后台静默整理记忆、织网、思考线、标题与图片；**不做**主动弹窗式的“晨间闪念 / 早安简报”。 |
| **不做预设人设 Prompt 模板** | 禁止提供刻板的性格/人设预设提示词；Chat 的灵魂、语气与默契完全由用户与 Chat 讨论的一切自然塑造。 |
| **不做内置“战局回放与架构实验台”** | 不在产品 UI 内专门建设“多架构对比回放 / Benchmark 实验室”界面（底层评测仍可由工程化脚本支撑）。 |
| **当前不纳入的重多模态能力** | 本产品完整目标不包含端到端实时语音通话或实时视频流连续对话交互。 |
| **待视觉原型拍板项 `[TBD]`** | 桌面端界面边角造型（极简锐利直角 vs 柔润玻璃圆角）暂不定案，留待高保真视觉原型阶段对比拍板。 |

---

## 第 2 章｜终端形态与总体系统架构

### 2.1 三端协同矩阵

| 维度 | 桌面端（Desktop 主战舱） | CLI（轻核心终端） | 自研轻量移动端 |
| :--- | :--- | :--- | :--- |
| **产品定位** | 全功能日常陪伴、极限攻坚、IDE 创作与知识管理工作台 | 极客/服务器/纯终端下的轻量高速入口 | 随时随地随身对话、碎片捕获与远程指挥器 |
| **核心能力** | Chat（T1）+ Work（Standard / Boost / Pro）+ 三主区联动 + 完整工具链 | Chat 对话、Work 三档执行、工作流运行与追踪、CLI 审批队列 | Chat 跨端无缝续聊、记忆与思考线随身查看、后台 Work 进度追踪 |
| **专属能力** | 磨砂动态压缩导航条、划词多点备注、右侧纯正 IDE、受控 Canvas 网页备注映射、拖拽入库、快速截图、全局快捷键 | 纯文本流式输出、脚本化批处理、`--profile` / `--workflow` 启动 | 移动端 1:1 跟手触控手势、碎片语音转文字/拍照喂入资料空间、推送安全审批 |
| **不包含的能力** | — | 无桌面端原生智能 UI、无 Canvas 网页标注、无 IDE 与磨砂压缩条 | 不承载重度 IDE 代码编写与大规模本地源码管理 |
| **通信底座** | 通过本机 `127.0.0.1` HTTP/1.1 REST + SSE 契约连接 `openo1d` | 直接运行或连接本地 Rust Core | 通过加密局域网直连或私有安全中继连回用户电脑上的本地 Rust Core |

### 2.2 总体系统架构图

```mermaid
flowchart TD
    subgraph ClientSurface["Client Surface（多端表现与交互层）"]
    Desktop["桌面端 Desktop（三主区工作台 / 智能 UI / IDE / Canvas / 磨砂压缩条）"]
        CLI["CLI 终端（轻核心命令 / 流式输出 / 非阻塞审批队列）"]
        Mobile["自研轻量移动端（随身 Chat / 远程审批 / Work 追踪）"]
    end

    subgraph RuntimeCore["Local Rust Core Daemon（openo1d + 可嵌入 openo1-runtime）"]
        Daemon["openo1-daemon（本机 127.0.0.1 HTTP/1.1 REST + SSE / daemon.lock / Bearer 鉴权）"]
        Runtime["openo1-runtime（Chat 引擎 / 双轨记忆 & Dream / 多路 WorkManager / EventBus）"]
        Protocol["openo1-protocol（统一事件 EventMsg / 多模态 ImageArtifact / 审批消歧 / CapabilityPolicy）"]
        AgentCore["openo1-core & openo1-tools & openo1-apply-patch（单循环 / 10 态并发 ResourceCoordinator / 能力包）"]
        Heraclitus["openo1-heraclitus（单写状态机 / Gates / §4.5 工作流 / §4.6 Concept-Ledger / 独立验证）"]
        CapabilityRT["DSH / Cordis Capability Runtime（Host & Client 双 Surface / 热插拔监听器 / 可撤销副作用）"]
        Recovery["极小稳定恢复层（全路径 Checkpoint / Work 级 CAS 回滚 / 权限门控 / 6 条 Fail-Fast 不变量）"]
    end

    subgraph LocalStorage["Local-first 本地主权存储（openo1-storage）"]
        SQLiteDB["~/.openo1/openo1.db（SQLite WAL + 单写线程 + 只读池 + 单表混合中英代码 FTS5）"]
        ArtifactPool["全局分片 SHA-256 ArtifactStore（截图 / 网页抓取 / 工具日志 / Diff / 图片去重池）"]
        Workspace["用户项目工作区（三态绑定：本地目录 / 托管沙箱 / 无目录 + Git Worktree）"]
    end

    subgraph External["External（模型池、联网搜索与开放连接器）"]
        ModelPool["统一模型池（ProviderDialect 适配 DeepSeek 文本+视觉 / 生图 API / 联网 SearchProvider）"]
        Connectors["连接器生态（MCP / Telegram / 飞书 / Notion / Canva）"]
    end

    Desktop <--> Daemon
    CLI <--> Daemon
    CLI -.嵌入式直连.-> Runtime
    Mobile <--> Daemon
    Daemon <--> Runtime
    Runtime <--> Protocol
    Protocol <--> AgentCore
    AgentCore <--> Heraclitus
    Runtime <--> CapabilityRT
    Heraclitus <--> CapabilityRT
    CapabilityRT --> Recovery
    Recovery <--> LocalStorage
    AgentCore <--> External
    Heraclitus <--> External
```

### 2.3 DSH 万物皆插件与全链路热插拔架构

OpenO1 底层参考 **DSH（Host / Client 双 Surface）** 与 **Cordis（Spatiotemporal Composability）** 理念设计：

1. **一等 Capability 封装单元（`CapabilityPackage` + `CapabilityRegistry`）**：
   每项能力不再只是零散的 `tool schema + handler`，而是统一打包为：
   - **Host Surface**：注册到模型的 Tool Schema、最小执行层级（`ExecutionTier`）、动态注入的 Prompt 片段（仅启用时注入、卸载即移除）、运行时服务与权限策略；
   - **Client Surface**：工具执行气泡、运行状态面板、用户可控交互组件与中断/干预入口；
   - **Revertible Effects & Coeffects**：显式声明依赖条件与副作用撤销句柄（`CapabilityDisposer`），Work 结束、取消或能力卸载时彻底清理子进程树、浏览器 Tab、桌面租约、listener 与 timer，杜绝残留状态。
2. **极小稳定恢复层隔离**：
上层 Planner、Agent Loop、Tool Router、Prompt Assembler、Memory Policy、Boost / Pro 编排策略、Skill 均高度动态可换；唯有底层的 Checkpoint、Snapshot/Rollback、权限边界校验与 Fail-Fast Invariants 保持极小而稳固，禁止被普通热更新同时替换。
3. **全链路热插拔（Hot-Reload）体验**：
- 文件监听器实时监控项目根目录及配置目录下的 `AGENTS.md`、自定义 Skill、Prompt 片段、工作流定义或 Boost / Pro 模块文件；
   - 用户（或 Agent）在外部或右侧纯正 IDE 中修改保存后，Runtime 立即执行语法与依赖校验：通过则**原子切换**并将变更实时生效于正在运行的 Agent；校验失败则自动拒绝并保持原状态，绝不崩溃或出现半新半旧状态。

### 2.4 稳定契约解耦、本地主权存储与多端协作（已定案）

完整产品范围由后端与 CLI、Rust + Rune 桌面客户端、移动客户端及其共享接口组成。实现按可验收工作块拆分，依赖接口先行并允许独立块并行施工；分块只用于工程协作，不代表分批产品版本或删减能力。桌面客户端放在 `apps/desktop/` 独立 Cargo workspace，通过 `/v1/*` 接入 `openo1d`；Web 与移动客户端也属于完整交付范围，通过明确的安全接入方式共享后端能力：

1. **Rust Workspace 分层（6 既有 + 3 新增 Crate）**：
   - 既有核心：`openo1-protocol`、`openo1-apply-patch`、`openo1-tools`、`openo1-core`、`openo1-heraclitus`、`openo1-cli`；
   - 新增后端三件套（已批准引入 `axum`、`rusqlite (bundled)` 与 `tokio-tungstenite` 锁定入 `Cargo.lock`，拉取后恢复全离线构建测试）：
     - **`crates/storage`**：`~/.openo1/openo1.db`（SQLite WAL + `synchronous=NORMAL` + `foreign_keys=ON`），采用**单专用写线程串行事务**（彻底消除 `SQLITE_BUSY` 且不阻塞 Tokio 异步线程）+ **并发只读连接池**；维护**单表中英代码混合 FTS5 索引**（纯 Rust 规范化器：中文 bigram + 孤立单字，英文/代码拆分 `snake_case`/`camelCase`）；全局分片 `~/.openo1/artifacts/xx/art_...blob` 跨 Work SHA-256 去重；Windows DPAPI 加密保护本地 API Key；
      - **`crates/runtime`**：前端无关领域引擎，统一承载 Chat（4-Zone 锁区 + 会话树 + 划词备注/Reactions 载荷）、双轨五层记忆 & Dream、多路并发 `WorkManager`、ModelPool 与持久化+内存环 `EventBus`；桌面客户端通过 `openo1d` 的 HTTP/SSE 契约访问，CLI 可按自身边界直接使用运行时；
     - **`crates/daemon`（`openo1d`）**：极薄 `axum` HTTP/1.1 REST + SSE 网络壳；启动通过标准库 `File::try_lock()` 抢占 `~/.openo1/daemon.lock` 防多实例竞态，绑定 `127.0.0.1` 并将 `{ pid, base_url, token, api_version, started_at_ms }` 原子写入 `~/.openo1/daemon.json`；全接口强制校验 256-bit `Authorization: Bearer`、`Host` 与 `Origin` 白名单。
2. **多模态协议载体（轻量句柄，零大块 Base64 驻留内存）**：
   - `ContentItem` 扩展为 `Text { text } | ImageArtifact { artifact_id, mime_type, width?, height?, detail? } | FileArtifact { artifact_id, mime_type, name?, byte_len? } | ExternalMediaPlaceholder { kind, external_id?, mime_type?, name?, byte_len?, transcription? }`（保持协议 `Eq`），`ToolOutputPayload` 扩展 `attachments: Vec<ContentItem>`；
   - Wire 层按需从 `ArtifactStore` 懒编码为视觉模型图片输入，对不支持 `role:"tool"` 图片的端点自动附配对观察帧，且历史旧轮次截图在上下文压缩中自动降级为文本句柄占位，防视觉 Token 爆炸；`FileArtifact` 与 `ExternalMediaPlaceholder` 在 Wire 层自动降级为紧凑文本句柄（保留音频转写）。
   - **外部导出兼容（schema v5，2026-12-25 定案）**：`chats`、`chat_nodes`、`projects`、`artifacts` 新增外源幂等引用（`external_source`、`external_id`）、会话级 `starred`、`do_not_remember`、`metadata_json` 及 `artifacts` 的 `project_id`、`source_chat_id`、`source_node_id`、`archived` 列；`chats.do_not_remember = 1` 在 Dream 待消化查询层与导入阶段双重排除；提供 `openo1 import-openai --export-dir <DIR> [--home <DIR>] [--dry-run]` 可复用流式导入器（默认将导入节点设为 `pending` 交由 Dream 逐步消化，仅跳过 `do_not_remember` 会话与空占位节点；超大消息元数据自动转存为 `ArtifactStore` blob，避免突破桌面 10 MiB JSON 响应上限）。
3. **前端无关 `/v1/*` 接口契约域（完整规格见 [`API_V1.md`](./API_V1.md)；写请求支持 `Idempotency-Key`，错误统一 `{ error: { code, message, details } }`）**：
   - **健康、能力与配置**：`GET /v1/health`、`GET /v1/capabilities`（动态暴露可用能力域、浏览器/桌面后端就绪状态与并发限流）、`GET/PUT /v1/settings`、`GET/POST/DELETE /v1/models/providers`（GET 脱敏）、`GET/PUT /v1/models/bindings`、`POST /v1/models/providers/:id/test`；
   - **统一二进制产物**：`POST /v1/artifacts`（上传用户图片/文件）、`GET /v1/artifacts/:id`（流式读取截图/网页/完整日志/Diff，支持 `ETag`）；
   - **L1 项目与项目记忆**：`GET/POST/PATCH/DELETE /v1/projects`（支持三态工作区 `bound_local_dir | managed_sandbox | none`、`permission_tier` 与 `capability_policy`）、`GET/POST/PATCH/DELETE /v1/projects/:id/memories`；
   - **局部更新**　PATCH 省略字段保留原值，显式值按类型更新。旧客户端的 `application/json` 继续忽略可选字段的 `null`。只有 `application/merge-patch+json` 允许用 `null` 清空项目的 `workspace_path`、Chat 的 `project_id` 和 `reasoning_effort`、记忆的 `source_chat_id` 和 `source_node_range`。工作区模式校验与记忆版本校验仍生效。
   - **L2 Chat 与会话树**：`GET/POST/PATCH/DELETE /v1/chats`、`GET /v1/chats/:id/{tree,outline,nodes}`（游标视窗与压缩导航大纲）、`POST /v1/chats/:id/messages`（含 `attachments` 与 `annotations` 划词备注载荷）、`POST /v1/chats/:id/nodes/:node_id/{edit,branch,revert}`（返回 `side_effects` 绝不静默改盘）、`POST /v1/chats/:id/reverts/:group_id/undo`、`POST /v1/chats/:id/branches/:branch_id/activate`、`POST /v1/chats/:id/interrupt`、`POST /v1/chats/:id/memory-snapshot/refresh`、`PUT /v1/chats/:id/typing`、`GET /v1/chats/:id/work-notifications`、`POST/DELETE /v1/chats/:id/nodes/:node_id/reactions`；
   - **记忆与 Dream**：`GET/POST/PATCH/DELETE /v1/memories`（带 `expected_version` 乐观锁）、`POST /v1/memories/:id/restore`、`POST /v1/memories/recall`、`GET /v1/memory-mesh`、`GET/POST/PATCH /v1/thinking-threads`、`GET /v1/thinking-threads/:id/entries`、`GET/PUT /v1/dream/config`、`POST /v1/dream/{trigger,cancel}`、`GET /v1/dream/runs`；
   - **Work、控制、Diff、审批与急停**：`GET/POST /v1/works`、`GET /v1/works/:id`、`POST /v1/works/:id/{cancel,resume,inject}`（支持中途纠偏与追加文件）、`POST /v1/works/:id/workers/:worker_id/control`、`GET /v1/works/:id/diff`、`POST /v1/works/:id/rollback`（CAS 冲突检测）、`GET /v1/approvals?status=pending`、`POST /v1/approvals/:approval_id/resolve`、`GET /v1/desktop/lease`、`POST /v1/desktop/emergency-stop`；
   - **统一实时事件流（SSE）**：`GET /v1/events?since_seq=<u64>&project_id=&chat_id=&work_id=`（支持 `Last-Event-ID`，信封 `{ seq, ts_ms, scope, event }`）；关键状态落 SQLite `event_log(seq)`，高频流式增量走内存环，客户端落后于环起点时显式下发 `resync_required` 触发快照重拉，完整覆盖 Chat 流式/思考增量、记忆冲突/Dream 生命周期、Work/Worker/Gate/验证事件、审批队列与桌面控制租约变更。
 - **IDE AI-Tab 接口（完整目标的一部分，当前尚未挂载）**：实现 `POST /v1/ide/complete`（走 `ResourcePriority::Interactive` 快槽，支持 FIM 行内补全与 Next Edit 下一处编辑预测，具备 `CancellationToken` 秒级中断且不污染 Chat 会话树、Dream 记忆与 Work 账本；契约见 [`API_V1.md` §11](./API_V1.md#11-complete-scope-api-contract-ide-ai-tab-post-v1idecomplete)）；
   - **桌面端接入边界**：桌面客户端连接由开发者或应用启动器启动的 `openo1d`，不自行创建或终止 Daemon 进程；未连接时显示可恢复的离线状态。桌面端本机截图由前端平台适配层采集后上传到 `/v1/artifacts`，不新增 Daemon 截图端点。

---

## 第 3 章｜桌面端工作台布局与核心交互规范

### 3.1 桌面端总体布局结构

```text
+---------------------------------------------------------------------------------------------------+
| 左侧栏 (Left Sidebar)           | 中间主舞台 (Center Stage)              | 右侧工作面板 (Right Panel) |
|---------------------------------|----------------------------------------|----------------------------|
| [顶部功能区]                    | [顶部栏]                               | [多 Tab / 可分屏面板]      |
|  + 新对话                       |  新会话: Chat <-> Work | 思考 | 执行   |  - 后台 Work / Swarm 追踪  |
|  - 资料空间                     |  会话内: 会话树/分支   | 思考 | 执行   |  - 修改对比 (Diff)         |
|  - 连接器 (MCP/TG/飞书/...)     |----------------------------------------|  - 纯正 IDE 编辑器         |
|  - 记忆中心                     | [主体对话与富成果区]             | |   |  - 受控 Canvas 交互预览    |
|---------------------------------|  流式文本 / Kyoto 引用显影     | |   |    + 网页备注模式          |
| [主体: 三级导航树]              |  原生智能 UI / 精准图文混排    | |<- 磨砂玻璃白灰细横线     |
|  L1 项目 (Projects)             |  Emoji 标记与表情回应          | |   动态压缩导航条           |
|   ├─ L2 Chat (可锁定/置顶)      |  编辑 / 撤回 / 分叉分支        | |   (长=已加载 短=已压缩    |
|   │   └─ L3 子 Work (点进滑出)  |----------------------------------------|    悬停预览前7-8字          |
|   └─ L2 独立 Work               | [底部输入区: 划词/网页多点备注紧凑汇总] |    点击模糊跳转按需渲染)   |
+---------------------------------------------------------------------------------------------------+
```

桌面工作台由左侧栏、中间主舞台和右侧工作面板三个主要区域组成。贴近中间主舞台右缘的动态压缩导航条属于聊天区辅助导航，不构成第四个主栏。该布局与后端 4-Zone Prefix-Cache 无关。

### 3.2 左侧栏（Left Sidebar）

1. **左侧顶部功能区**：
   - **新对话**：最高频核心入口，一键回到干净的入口态；
   - **资料空间**：完整目标包括 Chat 文件附件、运行中 Work 追加文件、本机截图附件、新建 Work 初始文件、可分页资产库、搜索筛选、归档与 Dream 自动备注/去重图片池。新建 Work 可传入 `dispatch_spec.artifact_ids`。目前只确认 ID 会写入初始提示，尚未验证执行者能读取文件内容。完成文件读取验收前，桌面新建 Work 的附件入口保持关闭。资产管理接口与桌面资料空间界面仍需补齐。
   - **连接器**：MCP、Telegram / 飞书、Notion、Canva 等连接器属于完整产品目标。桌面入口按真实接入状态呈现，不展示未实现能力的假入口；各连接器、权限适配和 UI 均作为工作块完成并纳入同一交付；
   - **记忆中心**：可视化查阅、检索、编辑、锁定或置顶管理双轨五层记忆、聊天关系网与思考线。
2. **左侧主体：三级导航树（L1 → L2 → L3）**：
   - **L1（项目）**：按研究课题、软件工程或生活领域组织项目；
   - **L2（Chat 或独立 Work）**：用户在项目下发起的 Chat，或直接在项目内显式启动的独立 Work（L2 级）；支持置顶重要项；
   - **L3（Chat 派生的子 Work）**：
     - **默认收起隐藏**，避免侧边栏被大量子任务淹没；
     - 当用户**点击某条 Chat 进入对话**时，该 Chat 关联的所有子 Work 从该条目下方**丝滑滑出**（严格执行临界阻尼容器展开与“快壳慢芯”子项微模糊浮现；切换离开时先柔焦清空再平稳合拢）；
   - **多 Work 自动治理义务**：当单条 Chat 累计调用的 Work 数量过多时，Chat 主动履行整理职责（自动合并归纳、按阶段折叠或归档旧 Work），保证侧边栏长期整洁；
   - **动态标题演化与锁定**：Chat 标题非“首轮生成即写死”，而是由 **Dream** 在对话结束或闲时根据实际走向持续优化更新；用户可对任意 Chat 执行**锁定（Lock）**以冻结标题不被 Dream 改写，亦可**置顶（Pin）**固定在列表顶部。

### 3.3 中间主舞台（Center Stage）

1. **中间顶部自适应控制栏**：
   - **位置复用规则**：
     - 处于**新对话入口态**时，顶部左侧核心切换器用于选择启动 **`Chat`** 或 **`Work`**；
     - **一旦进入某条具体 Chat 会话后**，由于 Chat 本身可以通过工具自由调用任意数量与档位的 Work，界面上不再需要中途切模式——**原 `Chat / Work` 切换按钮位置直接切换为「会话树 / 分支切换按钮（Tree & Branch Switcher）」**，一键展开当前会话的平行分支图谱与版本切换；
   - **正交双档位选择器**：
     - **思考档位（Thinking / Reasoning Effort）**：控制模型推理投入深度；
      - **执行档位（Execution Tier，三级）**：`Standard`、`Boost`、`Pro`。行为定义见 §5.1。思考档位单独控制模型推理投入，不能与执行档位混为一谈。

2. **主体对话流与精细交互**：
   - **流式输出与工具追踪**：支持流式文本、折叠式工具调用回执与来源内联引用（参考视频 Kyoto 原语：顶部来源池圆点弧线飞入正文展开内联引用胶囊 + 句子按来源珍珠柔光显影后沉淀为墨黑）；
   - **思考过程（Thinking）可见性（2026-12-18 定案，2026-12-25 补充外部导入边界）**　Chat 助手回合的 `agent_reasoning_delta` 默认收起，用户展开后可看实时内容。服务端只向当前订阅者广播原文，回放环仅留带作用域和序号的空标记。重连遇到匹配的标记时只发 `resync_required`，其他项目和会话的回放不受影响。实时新节点不存原文，旧节点读取时也不返回 `reasoning_text`。禁止把实时推理原文写入事件表、日志、诊断、附件或 Thinking Threads。思考线只从 `/v1/thinking-threads` 读取，客户端也不接触 Host 内部的 `ReasoningTree`。**例外（仅限外部历史导入归档）**：通过 `openo1 import-openai` 导入的 OpenAI ChatGPT 历史 `thoughts` / `reasoning_recap` 节点不写入 `chat_nodes.reasoning_text`，而是折叠归档为不可变的 `ArtifactStore` JSON blob（`kind = "imported_reasoning_archive"`），仅通过 `chat_nodes.metadata_json.imported_reasoning` 指针保留，与实时推理链路严格隔离。
   - **断线恢复**　收到 `resync_required` 后保留实时订阅，在有界队列中暂存后续事件。快照全部验证通过后，一次提交视图、守护进程标识和游标，再处理队列。切换对象或进程时丢弃过期响应。会话树的 `streaming_turn_start_seq` 是已确认的回合开始序号。快照超前时等待对应开始事件，无法确认归属的思考片段不得拼入另一回合。
   - **大视图降级**　桌面读取单个 JSON 响应上限为 10 MiB。恢复时仅会话树、大纲、消息窗口或 Diff 明确超限才允许局部降级。保留会话及原分支草稿，清除未核实的分支。超大 Diff 清除审阅及强制确认，停用续跑和回滚。审批及租约继续恢复。普通网络、解析和归属错误仍须整组重试。
   - **内存上限**　桌面每回合最多保留 256 KiB，按 UTF-8 字符边界截断。已结束回合最多缓存 32 条，合计文本分配不超过 1 MiB，先淘汰最早的回合。断线或达到上限时显示“思考过程不完整”并说明原因，无需为丢失内容发起补拉。
   - **原生智能 UI 与精准图文混排**：实时高效渲染简单演示代码与交互函数；支持将图片（生图/搜图/用户发送/资料空间）精准嵌入正文段落或 Agent 编写编译的页面；
   - **Emoji 约定标记与表情回应**：Agent 可按系统提示词约定标记在文本内自然插入 Emoji；同时支持 Agent **直接对用户的某条消息贴 Emoji 回应（Reactions）**（无论大拇指 👍 还是大便 💩 皆可，由真实互动语境自然触发）；
   - **引用与划词多点备注（Inline Multi-Annotation Reply）**：
     - 支持常规整条/片段引用；
   - **划词多点备注**：用户可直接在 Agent 回复文本中选中片段，通过确认条选择「加入批注 / 复制 / 取消」，避免误伤常规复制；所有备注在底部输入框上方以**紧凑简略条**形式汇总呈现，用户核对后**一口气发送给 Agent**，大幅提升复杂沟通效率；
   - **编辑、撤回与会话树分支（Edit / Revert / Branch / Tree）**：
     - 支持对任意历史用户/对话节点进行**编辑重发**、**撤回**与**原地分叉平行宇宙（Branch / Fork）**；
     - 通过顶部「会话树 / 分支切换按钮」直观查看分叉树结构并自由穿梭对比（严格遵循 Host 私有内部 `ReasoningTree` 不暴露给 Client，用户看到的是显式可操作的对话分支树）。

3. **中间右边缘：磨砂玻璃动态压缩导航条**：
   - **视窗动态压缩（Virtualized Conversation Window）**：同一聊天窗口仅全量渲染最近几条消息；更早历史对话从当前 UI 渲染树中动态卸载或压缩，确保上百轮超长对话依然保持流畅渲染，同时保留通过用户自然语言指令或快捷搜索定位历史记录的能力；
   - **视觉编码**：中间聊天区右边缘纵向排布一系列**磨砂玻璃质感的白灰色渐变细横线**；当前已全量加载渲染的消息对应细线**较长**，处于压缩态的历史消息对应细线**较短**；
   - **悬停预览**：鼠标滑过任意细横线时，轻盈浮现该轮对话的简略提示（一般取**用户消息前 7~8 个文字**）；
   - **点击模糊跳转与按需渲染**：点击任意细横线，页面执行**丝滑弹簧滚动 + 轻度动态模糊（Motion Blur）**跳转至目标轮次，并按技术视窗即时动态加载渲染目标位置上下邻近的对话记录。

### 3.4 右侧工作面板（Right Panel）

右侧面板采用**多标签 Tab + 可分屏对照**设计（例如代码 IDE 与 Canvas 预览左右/上下并排），统一承载四大核心工作面：

1. **后台 Work / Subagent 实时追踪面板**：
   - Work 启动后自动收入右侧后台自主执行，中间 Chat 保持完全空闲可继续聊天或再启动多个并行 Work；
   - 用户可随时点开任意后台 Work 围观高层阶段（中文）、指令原文、预算/Token 消耗（等宽数字滚轮）、实时子 Worker 状态（`WorkerLifecycle` 控制）与公开证据，也可随时**中途打断、发送纠偏指令（Steer）**；右侧提供「当前会话 / 项目全部 Work」切换以查看独立 L2 Work 与新建 Work 表单。**当前边界**：纠偏附带的附件目前仅将 `artifact_id` 文本引用注入任务提示词，执行侧不会自动读取文件内容，前端已如实提示。
   - 严格遵守 Host/Client 边界：只展示高层进展与可公开证据，不直接裸露内部 `ReasoningTree` 搜索垃圾。
2. **修改对比（Diff）面板**：
   - 集中展示文件、代码、网页、文档变更前后差异。当前 API 支持按文件或整组回滚，逐 hunk 采纳、拒绝与按轮次回滚仍待对应协议。
   - **文件归属**　`apply_patch` 在写入线程持锁期间记录真实前后内容。合并隔离工作树时，在主工作区锁内记录涉及的文件。同一路径连续写入必须能用完整摘要首尾相接，恢复原貌时从净变更中移除。用户或其他 Work 后续编辑的内容不得替换已记录的写后摘要。空文件与文件不存在分别表示。
   - **工作区隔离与合并**　只读任务共享工作区。写入路径互不重叠时按路径加锁。重叠写入在已有提交的 Git 仓库内使用临时工作树，同批任务从相同的主工作区内容出发，保留已有修改和未跟踪文件。未取得 Git 基线的串行任务共享主工作区，不为每个执行者复制整仓。隔离执行不继承指向主工作区的额外写入授权。
   - **完成条件**　只接受本次派发、身份和证据匹配、成功结束的执行者提交的唯一有效报告。工作流先核齐同组所有输出，再合入临时工作树，成功后才接纳阶段。普通并行任务单独取消一个尚未改动主工作区的执行者时，其他执行者的有效成果可以继续。串行执行失败即停止派发，释放后续预算和租约。
   - **合并失败**　合并前在主工作区锁内复核租约、写入范围、文件和恢复材料。外部编辑器仍可同时改盘，多文件写入无法保证整体原子性。部分写入后失败或取消时，保留实际写入回执、Diff 和检查点，请用户审阅。被拒绝的建议差异单独归档，不计入已落盘文件，也不作为回滚依据。
   - **回滚资格**　每个 Diff 文件的 `rollback_eligible` 决定能否勾选。仅扫描发现的差异、缺少可信回执的旧记录、原文件缺少恢复材料或写入链中断的条目只供查看。字段缺失也按只读处理。整组选择含任一只读项时，在替换文件前拒绝整组操作，强制覆盖也不能绕过。
   - 回滚必须绑定用户审阅过的 Diff 检查点和明确的文件集合。强制覆盖还须再次确认冲突文件和当时的内容哈希。检查点、冲突集合或哈希变化均须停止操作，重新审阅。回滚后展示本次已恢复、已删除和原已还原的文件，历史 Diff 可以继续保留。若磁盘操作成功、数据库记账失败，按 Work 保留告警和实际路径。即使切换项目或断线也不得自动重发。
   - **回滚中断**　暂存后、逐个替换或删除前、最终扫描后都要核对文件。外部编辑器仍可能在最后一次检查与写入之间保存。已有写入后中断时，返回 `500 work_rollback_partial`，分别列出已恢复、已删除、已强制覆盖的冲突，以及停止位置和原因。已操作的文件也可能在最终复核时再次变化。未确认的路径单独列出，禁止补造“原已还原”或新指纹。
   - **中断后核对**　事务成功时，完整账本、实际写入路径、原检查点和 `rollback_review_required` 一起保存，清空旧工作区指纹，保留任务原状态并通知其他客户端。撤销上次确认，重新加载 Diff 并人工核对后才可发起新操作。记账失败仍须显示有效的磁盘回执。回执与提交不符时只显示原选择和结果未知，禁止凭旧确认重试。
   - **回滚重复提交**　同键、同路径、同请求字节的等待方只接收结果，绝不接手写盘。回滚的成功和服务端错误回执在幂等窗口内保留，4xx 拒绝只通知当前等待者。无法确认结果时显示 `work_rollback_outcome_unknown`，核对现场和账本后再决定下一步，禁止自动换键重试。
   - Work 完成、取消和恢复等状态以持久化记录为准。桌面端合并同一批状态事件后刷新所属列表和当前详情，单个 Worker 的回合结束不能代替整个 Work 完成。
3. **纯正 IDE 编辑器（含 AI-Tab 智能补全）**：
   - 内置真代码/文本/网页编辑体验（文件树、语法高亮、精准行号跳转），用户可直接修改项目代码、网页源码或撰写个人资料空间笔记；保存后配合全链路热插拔即时通知 Agent 或热更新预览；
   - **AI-Tab 双形态智能补全（默认形态：FIM + Next Edit Prediction）**：
     - **FIM 行内幽灵补全（Ghost Text）**：光标处实时呈现单行/多行预测，`Tab` 全采纳、`Ctrl + →`（或 `Cmd + →`）按词/逐行部分采纳、`Esc` 忽略；源码模式做代码补全，资料空间 Markdown/笔记模式自动切为轻量行文续写；
     - **下一处编辑预测（Next Edit Prediction / Tab-Jump）**：结合编辑器内最近编辑 Diff 环缓冲（Recent Edit Ring），在修改结构体字段、函数签名等连锁改动后主动预测下一处待改位置，支持 `Tab` 跳转预览并二次 `Tab` 一键应用；
     - **极速低延迟工程策略**：绑定模型池独立低延迟槽位 `ide_tab`（优先原生 FIM 或轻量非思考快模型，严禁误用重推理思考模型）；配合自适应防抖（常规 `120–180ms`、触发符 `~60ms`）、**本地 0ms 推测前缀消费（Speculative Prefix Match）**、Latest-Wins `CancellationToken` 秒级取消与 2k–4k token 轻上下文窗口，经 `POST /v1/ide/complete` 走 `ResourcePriority::Interactive` 优先快槽，且不污染 Chat 会话树、Dream 记忆与 Work 变更账本。
4. **类 Gemini Canvas 受控交互预览 + 网页备注模式（Visual-to-Source Annotation）**：
   - 当智能 UI 需要复杂双向交互时，在右侧 Canvas 面板内渲染**受控代码类型**（预设安全的交互能力与状态回传协议，不无边界执行任意危险脚本）；
   - **网页备注模式**：用户切换开启“备注模式”后，点击渲染网页中的任意模块或文字（例如某个颜色条里的文案），即可原地打上修改备注；系统自动将该视觉点击与备注**精准映射到对应源码文件中的确切文字/组件位置**，支持全页多点连续标注并同步汇总至输入框，用户确认后**一口气发给 Agent 精准改源码**，改完自动局部刷新预览与 Diff。

---

## 第 4 章｜Chat（T1）核心能力规格：双轨五层记忆、Dream 与原生智能 UI

### 4.1 记忆归属、Chat 工具边界与 Subagent 式 Work 汇报

1. **记忆严格隔离**：
   - **全局个人记忆（双轨五层）+ 记忆织网 + 思考线**：**全局跟着用户走，只属于 Chat**（所有 Chat 原始对话记录均本地永久留存）；
   - **项目记忆（Project Memory）**：**只属于 Work**，按具体项目隔离沉淀项目架构、约束、失败经验与领域知识；Work 运行时在类型层面不直接访问全局个人记忆，仅接收 Chat 通过 `spawn_work` 显式构造的 `WorkDispatchSpec` 与对应项目记忆。
2. **Chat 工具自由度与“提示词引导转 Work”原则（已定案）**：
   - Chat（T1）**本身同样可以联网搜资料（`web_search` / `web_fetch`）以及执行轻量本地文件读取与写入/编辑操作**（统一受项目三档权限与非阻塞审批边界保护，且与 Work 共享同一 `ResourceCoordinator` 并发协调器，不人为割裂高频轻操作）；
   - 但通过系统提示词（Prompt）与清晰分流规范**明确引导**：一旦识别出需要多步骤系统推进、深度调研、复杂代码改造、独立验证、长周期攻坚、可控浏览器自动化或桌面 Computer-Use 的**真正工作**，Chat 应主动建议并转交（`spawn_work`）给 Work 后台执行，自身保持轻量对话流畅度。
3. **Chat 调起子 Work 的回报机制：Subagent 汇报主 Agent 模式（已定案）**：
- 当 Chat 通过工具拉起一个或多个 L3 子 Work 后，子 Work 在后台独立推进，Chat 继续自由对话；Work 内部可按所选执行档位使用单子 Agent 委派或 Pro Swarm。
   - 一旦子 Work 完成、达到关键里程碑或遇到无法自行解决的阻塞/升级决策，运行时将结构化回报包（结论摘要、真实签发 `receipt_id` 与证据引用、Diff 产物指针、剩余缺口与风险）持久化写入通知收件箱，并按 **Subagent 汇报主 Agent** 模式主动唤醒主 Chat 发起一轮综合消化汇报（同批并行派发的多个子 Work 支持汇合后统一汇报或按重要事件即时汇报；若用户当前正在输入或已切换分支，则平稳排队等待/入箱，绝不强抢输入焦点，并支持 `spawn_work` 单次覆写回调策略）。
4. **会话树编辑、撤回与分叉的副作用边界**：
   - 所有节点永不物理删除：Edit 生成兄弟分支并标旧分支 `superseded`；Branch 保留平行 `active` 分支；Revert 级联软标记目标及其后缀为 `visibility='reverted'`（配 `revert_group_id` 支持一键撤销）；
   - **绝不静默自动回滚磁盘或杀后台任务**：`edit`/`branch`/`revert` 接口显式返回 `side_effects`（列出该节点关联的在跑子 Work 与当轮新建的 `L-A2` 记忆），由调用方明确传参决定是否同步取消 Work 或撤回对应 `L-A2`。

### 4.2 双轨五层记忆架构

```mermaid
flowchart LR
    subgraph ActiveTrack["主动记忆轨道（永不被动消失 / 用户显式主权）"]
        LA1["L-A1 用户自定义持久指令（Explicit Instructions）"]
        LA2["L-A2 用户显式锚定记忆（Explicit Pinned Facts）"]
    end

    subgraph PassiveTrack["被动记忆轨道（Dream 后台持续提纯演化 / 允许自然衰减）"]
        LP1["L-P1 短期记忆（近期聊天话题）"]
        LP2["L-P2 中期记忆（近期追求目标）"]
        LP3["L-P3 长期记忆（长期状态与稳定背景）"]
    end

    subgraph DualIndex["中长期记忆双层结构（Prefix-Cache 友好）"]
        PromptPrefix["第一层：缩略版提示词 -> 锁定注入 Chat 系统前缀区"]
        AnchorHandle["第二层：特殊寻址标记 -> 触发本地并行指令回查原文"]
    end

    subgraph SynthesisGraph["网状知识与演化脉络"]
        Mesh["关联聊天记忆织网（Memory Mesh）"]
        Threads["多主题思想演化思考线（Agent / 模型 / 数学等）"]
    end

    LA1 --> ChatCtx["Chat 运行时上下文"]
    LA2 --> ChatCtx
    LP1 --> ChatCtx
    LP2 --> DualIndex
    LP3 --> DualIndex
    DualIndex --> ChatCtx
    ChatLogs["本地全量 Chat 原始对话库"] -->|Dream 并行提纯与织网| PassiveTrack
    ChatLogs -->|Dream 提炼关联| Mesh
    ChatLogs -->|Dream 低成本增量追踪| Threads
    AnchorHandle -.->|Agent 按需并行命令检索| ChatLogs
```

| 记忆轨道 | 层级 | 生命周期与遗忘策略 | 注入与检索方式 | 用户控制权 |
| :--- | :--- | :--- | :--- | :--- |
| **主动轨道** | **L-A1 用户自定义持久指令** | **永不被动消失**，除非用户主动修改或删除 | 直接写入系统稳定前缀区 | 记忆中心自由增删改与锁定 |
| **主动轨道** | **L-A2 用户显式锚定记忆** | **永不被动消失**，绝对免于遗忘与自动清理 | 直接写入稳定前缀区（条目过多时保留高优先级摘要+必达锚点） | 用户在对话中显式要求“记住这个”或在记忆中心直接录入/删除 |
| **被动轨道** | **L-P1 短期记忆** | 随近期会话自然滚动更新 | 直接注入近期上下文 | 可在记忆中心查看与锁定保护 |
| **被动轨道** | **L-P2 中期记忆** | 聚焦近期追求目标，目标完成或失效后可自然淡出 | **双层结构**：缩略版提示词注入前缀 + 特殊寻址标记供并行命令回查原文 | 可在记忆中心查看、编辑、锁定防改写 |
| **被动轨道** | **L-P3 长期记忆** | 提纯用户长期稳定状态与认知背景，低频噪声自然衰减 | **双层结构**：缩略版提示词注入前缀 + 特殊寻址标记供并行命令回查原文 | 可在记忆中心查看、编辑、锁定防改写 |

**核心工程约束与附加记忆能力**：
1. **4-Zone Prefix-Cache 锁区与滞回压缩（高缓存命中保障）**：
   - `Zone 0`（全局不可变基座 + 确定排序工具 Schema）与 `Zone 1`（会话级锁定的记忆快照：`L-A1` → `L-A2` 按 `(created_at_ms ASC, id ASC)` 严格只追加排序、超预算项转为 `[mem:a2_xxxx]` 必达索引句柄零丢失 → `L-P3`/`L-P2` Layer-1 紧凑缩略索引与句柄 → `L-P1` 近期话题 → Thinking Threads 单行索引）合并为**唯一一条前置 `system` 消息**；活跃连聊期间 Zone 1 字节严格锁死（仅新建会话、长空闲超时、滞回压缩或用户手动刷新时切版）；
   - `Zone 2`（高水位 80% → 40% 滞回非破坏压缩摘要，按 $O(N)$ 区间合并安全边界切分，确保绝不拆散并行 tool_call 与输出，并作为普通首条上下文消息发出避免双 `system` 冲突）→ `Zone 3`（严格 append-only 对话流）；
   - 并行回查工具 `memory_recall(refs, query)` 直接走 SQLite WAL 只读连接池（带 Chat 优先快槽）按消息范围与单表混合 FTS5 并发召回原文。
2. **实时 `L-A2` Append-Only 版本链与冲突保护**：
   - 用户显式要求“记住”时由 Chat 实时落库 `L-A2`（带撤销句柄）；发生事实更新或冲突时采用 Append-Only 版本链（`active` / `superseded` / `deleted`），绝不物理抹除历史，严禁静默覆写 `user_locked = 1` 或 `L-A1`（遇冲突推送 `memory_conflict_detected` 事件由用户确认）。
3. **记忆织网（Memory Mesh）与多主题思考线（Thinking Threads）**：
   - 织网以纯 SQLite 结构化关联边表（`memory_mesh_edges`：节点 + 关联类型 + 一句话因果理由）落地，跨会话连接孤立聊天节点；
   - 思考线以极低 Token 成本按主题（如 `Agent`、`模型`、`数学` 等）维护 `thinking_threads` / `thinking_thread_entries` 追加演化日志（日期 + 观点变迁 + 原始对话跳转锚点），支持合并、重命名与锁定；
4. **无预设人设约束**：绝不提供固定性格模板；Chat 的表达风格、吐槽分寸（含何时贴 👍 或 💩）与深度共鸣全部随真实对话、主动记忆与思考线自然养成。

### 4.3 Dream 后台引擎规格

- **开箱默认策略（已定案 = B1）**：默认开启**桌面空闲自动触发**（例如空闲 ≥ 10 分钟且新增 ≥ 4 轮未消化有效对话）+ **夜间定时窗口自动运行** + **手动一键触发**；静默运行，绝不弹出打扰性早安简报。
- **预算、一致性与防覆盖护栏**：
  - **每日硬预算帽**：内置可配置的每日 Dream Token 硬预算上限（默认如 `100,000` tokens），触顶即暂停次日再续，防止异常高频聊天导致后台费用失控；
  - **逐节点 `dream_state` 精准消费**：在 `chat_nodes` 上维护 `dream_state ('pending' | 'digested' | 'skipped')`（取代容易漏掉平行分支的单一全局时间戳水位线），仅批量消费 `active` 活跃分支上的可见未撤回节点，在同事务内原子标记 `digested`；
  - **用户主权 100% 胜出（CAS 乐观锁 + 单飞互斥）**：Dream 进程全机单飞互斥；全部写入走 `WHERE id = ? AND version = ? AND user_locked = 0` 乐观锁，绝不覆盖用户手动锁定或刚编辑过的记忆与标题，并完整记录 `dream_runs` 变更日志供追溯与撤销。
- **四大核心职责**：
  1. **三层被动记忆提纯与双层索引构建**：压缩提炼短/中/长期记忆，产出极紧凑缩略提示词并绑定可由 `memory_recall` 并行回查的原文寻址标记；
  2. **织网与思考线更新**：将新对话接入关联聊天记忆网，并低成本增量续写各主题思想演化思考线；
  3. **Chat 标题动态演化**：每次有效对话后自动重拟或微调未锁定 Chat 的侧边栏标题，使其始终准确反映该会话真实落脚点；
  4. **全来源图片自动备注与去重**：统一扫描生图模型生成图、Agent 网页搜图、用户发送图与资料空间入库图，调用 DeepSeek 视觉能力自动生成精准语义备注，并基于内容哈希 + 感知相似度完成去重归并。

### 4.4 原生智能 UI 与全来源精准插图

1. **分级渲染策略**：
   - 对话流内：流式、极速渲染简单演示代码、数学公式、轻量函数运行演示与图文混排结果；
   - 右侧受控 Canvas 侧边栏：承载复杂、需要预设按钮/滑块/状态回传的双向交互页面与可编辑网页原型（支持网页备注模式直连源码）。
2. **全来源精准插图闭环**：
   - 图片来源不限（生图模型 API 实时绘制、Agent 网页搜索获取、用户本地发送/截屏、资料空间历史资产）；
   - 所有图片经 Dream 备注与去重后获得稳定本地句柄与语义描述；
   - Agent 在输出长图文或编写编译互动网页时，直接引用已核验本地图片句柄精准嵌入指定槽位，确保图文严格对齐且离线可用。
3. **互动求知工作流与深处沉淀**：
   - 当用户对某个知识产生兴趣 -> Chat 主动寻找合适素材与图片 -> 用智能 UI 编写并编译可交互演示页面生动讲解（是否结合苏格拉底式反问或交互小实验由模型自主判断）-> 产出的高价值交互网页自动**加标注并沉入资料空间深处**，由 Agent 自动命名打标，方便后续其他对话或 Agent 检索调用。

**前端协议依赖**：本节定义的是能力方向。当前 [`API_V1.md`](./API_V1.md) 尚未定义受控 UI 描述、增量更新、用户事件回传与恢复协议。协议批准前，客户端不得自行发明 wire payload 或执行 Agent 输出的任意代码；该能力的前端接入依赖单独确认结构化协议。

---

## 第 5 章｜Work（T0）的 Standard、Boost 与 Pro 执行规格

### 5.1 Work 定位（本地全能 Agent）、预算韧性与全域工具并行

1. **Work 的核心定位：完整的本地全能 Agent**
   Work 不仅是代码助手，而是具备完整本地与联网行动力的个人执行智能体，通过 `CapabilityPackage` 原生挂载四大能力域（按分级执行环境与三档权限策略受控开放）：
   - **联网搜资料（`web`）**：支持可插拔搜索提供方（Tavily / Brave / Exa / SearXNG 等）的 `web_search` 与 `web_fetch`；强制执行 **DNS 解析后 IP 级 SSRF 防护**（严禁访问内网地址与 `openo1d` 自身回环端口）；抓取原文落入全局 `ArtifactStore` 并签发 `EvidenceKind::WebCitation` 真实回执供独立验证器复核；
   - **本地文件与终端命令（`workspace` + `shell`）**：完整支持并行 `grep_files`、基于 `(len, mtime_ns)` stat 缓存的毫秒级工作区指纹、`apply_patch`、受控 Shell 与 `VerificationShellPolicy`；支持 L1 项目三态工作区绑定（`bound_local_dir` 本地目录 / `managed_sandbox` 托管沙箱目录 / `none` 纯研究无目录）；每次写盘登记 Work 级 `work_file_changes` 账本，支持单 Work / 单文件 **CAS 冲突检测安全回滚**（被其他 Work 或用户二次修改时返回 `409 Conflict`，绝不误删并发变更）；
   - **可控浏览器（`browser`）**：采用纯 Rust 轻量 CDP（`tokio-tungstenite`）直连本机 Edge/Chrome（临时隔离 `--user-data-dir`，默认无头可按需切有头），零 Node/Playwright 重依赖；优先提供编号化 DOM / 无障碍交互快照（比纯截图省约 10 倍 Token），按需截屏并同样禁止访问内网与 `openo1d` 自身端口；
   - **桌面 Computer-Use（`computer_use`）**：Windows 原生 Win32 + **UI Automation 控件树优先 + 视觉截图复核**；硬设 3 条不可绕过安全不变量：① **防自批准**（严禁向 OpenO1 自身进程窗口与 UAC/审批窗口注入键鼠）；② **显式 `DesktopLease` 租约**；③ **全局物理急停热键（如 `Ctrl+Alt+Esc`）一键释放锁并中止持有 Work**；关键操作前后截图自动签发 `EvidenceKind::VisualObservation`。
2. **全域三层工具真并行（10 态正交 `ConcurrencyDomain` + Daemon 级 `ResourceCoordinator`）**：
   消除虚假全局锁竞争，全面打通 **单 Worker 批内并行（`JoinSet` 按序回填 + 锁前审批批内不互堵）→ 单 Work 多 Worker 并行 → 全 Daemon 多 Work + Chat 并发**：
   - **无工作区锁高并发域**（可与本地编译/`cargo test`/Computer-Use 完全并行）：`InternalStateOnly`（零锁）、`LocalStoreRead`（SQLite WAL 只读池并行 `memory_recall`）、`NetworkReadOnly`（全局 24 路 + 单域名 4 路信号量 + **URL Singleflight 在途去重** + 短 TTL 缓存）、`NetworkMutating`（按域名低并发）、`BrowserTab`（全局 6 Tab 并发，仅同 Tab 内串行）；
   - **按真实工作目录隔离域**：`WorkspaceRead` / `WorkspaceWritePaths` / `WorkspaceGlobal` 按规范化后的 `effective_workdir`（含独立 Git 工作树根目录）分别建锁。独立工作树可并行执行，`MergeGate` 在主工作区锁内复核并发布变更。路径锁采用 `Weak` 引用惰性回收。
   - **物理桌面域**：`DesktopScreenRead`（共享读）与 `DesktopInputExclusive`（全机键鼠物理唯一独占，但不阻断后台联网、文件与浏览器）；
    - **Chat 优先快速通道**：网络限流池与 SQLite 只读池均保留交互快速槽给 Chat，防止后台多路 Boost / Pro Work 挤占日常对话响应。
3. **正交执行档位与三档预算模式**：
   - **思考档位**：调节单次推理深度；
    - **执行档位（三级）**：
      - `Standard` 为单 Agent 常规执行，遵循通用权限、预算、检查点与验证策略。它是默认档位，不改变模型供应商，也不自动扩大权限。
      - `Boost` 采用报告归纳的委派闭环。协调 Agent 先判断任务是否简单，简单任务可自行完成；非简单的编码或调查任务默认委派给**一个**匹配专长的子 Agent。协调 Agent 保留用户原始任务文本，传递必要上下文并独立核验产出；发现缺陷时把具体问题交回同一子 Agent 继续修复，直到满足验收条件或明确报告阻塞。Boost 使用串行主从委派，不展开并行 worker 团队，也不代表切换隐藏模型或增加权限。
      - Boost 的完整契约（路由与 Solo、任务传递模板、核验与返修闭环、预算与恢复、验收标准与已定稿决策）见 [`BOOST_PRD.md`](./BOOST_PRD.md)；本节"报告"指本机 Antigravity Boost 模式技术报告，出处见该文档页首与 §15。
      - `Pro` 承接原 Boost 的深度攻坚方向，使用 Heraclitus 多 Agent 动态编排、事件驱动 Swarm、动态工作流、独立验证与对抗性证伪。它适用于开放问题、跨模块复杂实施与需要并行探索的任务。是否并行由编排器根据目标、预算和安全上限决定。
    - **名称迁移**：旧 PRD 中的动态 Swarm 与 Concept-Ledger Boost 归入 `Pro`；`Boost` 统一表示单子 Agent 委派协议。界面只提供这三个用户可选档位。
    - **档位继承**　独立 Work 省略档位时使用 Standard。关联 Chat 的请求省略档位时，在创建事务中读取父 Chat 档位。Chat 内的 `spawn_work` 沿用当前回合生效的档位。显式指定的档位始终优先，包括从 Pro 改选 Standard。未选择覆盖时，客户端保留字段缺省。
    - **现有数据兼容**　已实现旧库 `boost` 和 `deep_research` 向 `pro` 的迁移，旧格式检查点按原有深度编排语义读取。新请求的 `boost` 表示单子 Agent 协作。兼容别名 `deep_research` 不进入界面和新客户端请求。当前验证使用构造的 SQLite 旧库，真实历史副本的升级演练仍待完成。
    - **三档预算模式**：`OutputTokens(u64)`（输出 Token 上限）、`TotalTokens(u64)`（总 Token 上限）、`Unlimited`（无上限，持续攻坚直至通过独立验证或用户叫停），并细粒度计量输入、输出与缓存命中 Token。
4. **全路径强制断点续跑（Checkpoint & Recovery）**：
    - Standard 逐轮保存上下文、工具回执和文件账本。Boost 保留协调者和单个子 Agent 的委派状态。Pro 和 Workflow 保存编排状态、重复检测和停滞检测。异常重启只标记受中断的任务，用户显式续跑时校验检查点身份、摘要和工作区指纹。禁止默认接受工作区漂移。
    - SQLite 迁移 `v4_rollback_checkpoint` 为已还原文件登记检查点序号。只有同一 Work、序号和摘要下有连续写入回执的路径，才能解释恢复时的指纹变化。多次部分回滚可以累积。旧记录不追认，新检查点重新写入同名路径时独立记账。预检和派发前都要核对检查点与现场。对常规扫描排除的目录，单独核对其回滚路径的内容或预期缺失状态。已回滚路径随后又被改动，即使允许一般漂移也要停下。恢复时从净变更账本移除已还原项，保留历史记录，并提醒模型尊重用户撤销的内容。
    - Workflow 冻结定义、角色和模型绑定、调用链、循环计数与沙箱条件。串行组成功后先落检查点，再开始下一组。恢复时仅复用仍然有效的已完成阶段。回滚或额外漂移使已完成组的产物失效、定义或调用链不完整、沙箱不一致时，返回 `409 work_workflow_resume_invalid`，禁止静默切回通用编排。
    - 换路、串行写入或部分合并失败需要人工审阅时，保留工作区和归档差异。阶段标为 `workspace_review_required`。最终检查点保存成功则暂停并向父 Chat 报告阻塞。若最终检查点缺失则标记失败，只能查看历史差异，提示 Diff 可能落后于现场。晚到的取消请求不得覆盖审阅状态。回滚中断单独使用 `rollback_review_required`，此时原检查点已经过核验。即使原任务是 `failed`，仍可重新审阅并对所选文件发起新的回滚。已完成任务保持完成，不能借回滚恢复执行。
    - 仅 `paused`、`interrupted_resumable` 和 `cancelled` 允许显式请求续跑，桌面只提供前两种入口。`failed` 即使有检查点也不能续跑。切换视图和事件重连不能解除同一守护进程上的在途写锁。迟到的操作回执不能恢复旧状态，须重新核对详情。纠偏发送期间禁止续跑，保留取消。
    - 用户核对现场和 Diff 后，续跑或回滚请求在 `reviewed_checkpoint` 中携带当前 Diff 的 Work ID、检查点序号和完整 SHA-256。缺少确认返回 `409 work_workspace_review_required`，确认过期返回 `409 work_checkpoint_changed`。切换项目、会话、Work、重读 Diff 或断线时清除旧确认。审阅不会放宽写权限、漂移检查或冲突确认。
    - 守护进程关闭时先停止接收新的 Chat 回合、Work 和 Dream 任务，发出取消信号并解除挂起审批。等待已接收的操作和结果回调完成收尾，再关闭 SQLite。

### 5.2 Pro 的两阶段事件驱动 Swarm 与动态工作流

本节的“两阶段”只描述单次 Pro Work 内部的编排流程，和产品版本或交付分期无关；OpenO1 仍按第 8 章的完整工作块一次性集成验收并整体交付。

```mermaid
flowchart TD
    Trigger["Chat 工具调用 或 用户显式启动 Work（选定思考档位 + Pro + 预算）"] --> Stage1

    subgraph Stage1["阶段一：前置结构化工作流（积蓄势能与锚定边界）"]
        Goal["锁定 ImmutableGoal（UserExplicit / Derived 不可删改）"] --> Prep["问题拆解 / 边界侦察 / 共享目标文本锚定 / 独立模块预研"]
        Prep --> EventGate{"是否产出足以引爆 Swarm 的触发事件？"}
    end

    EventGate -- "否：继续前置推演或单路线收敛" --> Prep
    EventGate -- "是：释放关键 Trigger Events / Seeds" --> Stage2

    subgraph Stage2["阶段二：MiroFish 式事件驱动 Swarm 爆发"]
        Bus["异步事件总线 + 共享不可变目标 + 子文本群"]
        Workers["异构探索 Workers（按事件订阅唤醒 / 并发推进 / 指针指令 X->Z 通信）"]
        Adversary["第一性原理：找对头（专职证伪 / 找反例 / 拆穿局部最优 / 写入负知识墓碑）"]
        Bus <--> Workers
        Bus <--> Adversary
    end

    Stage2 --> Verify["独立验证层（CodeTest / Citation / SymPy & Lean4 / 严禁自批）"]
    Verify -->|不通过 / 出现反例| Bus
    Verify -->|通过且工作区指纹一致| Synthesis["综合交付产物 + 留存全部正负轨迹"]
```

#### 核心设计要点

1. **极度灵活、模块化的可替换架构（对齐 Heraclitus ADR §4.5 / §4.6）**：
   - **§4.5 可组合工作流与角色注册体系（已实现）**：通过 `WorkflowRegistry` / `RoleRegistry` / `WorkflowInvocation` 支持版本化 DAG、条件分支、循环与递归嵌套调用；`Investigation`、`Analysis`、`Design`、`Implementation`、`Verification`、`Synthesis` 为可按需组合的能力分类而非固定线性流水线，并允许 Agent 在运行时临时生成并校验 Dynamic Workflow；
    - **§4.6 Concept-Ledger Pro（`work` 深度探索工作流，已采纳待实现）**：面向开放难题与复杂探索，在单写 `SharedState` 下维护类型化稀疏概念账本 `ConceptLedger`（`ConceptNode` 五维标签 + 跨维度 $k \in \{2,3\}$ Top-K 组合 `ConceptCombination` 防组合爆炸）；增设最小权限专用角色 **`ConceptScout`**（只限只读观察与通过 `propose_concepts` 流式新增关键词，严禁选择其他动作）与独立审批线程 **`ConceptReviewer`**（由独立审批 Prompt 驱动，动态执行语义去重归并 `MergeAlias`、偏题盘中热剪枝 `Prune` + `SubagentSupervisor::cancel`/`steer`，以及**动态决定发散轮次与组合/收敛时机**，不写死固定发散步数，底层仅受 `BudgetLedger` 保底额度与安全上限熔断）；
   - **普通 Pro 分支调度**　派发前一次检查整张依赖图。重复标识、缺失依赖、自依赖及环路必须在任何分支启动前拒绝。只派发前置结果已经接纳的分支，按预算和并发上限分批执行，留足独立验证预算。取消与失败都不能解锁下游。长依赖链可以在同一轮内完成，不能每推进一层就消耗一轮重规划。
   - **恢复与验证**　检查点保留分支依赖、接纳的报告、轮次和已用预算。恢复时核对报告身份、已完成的前置节点和现场。依赖失效或工作区发生漂移时，禁止拿过期成果通过验证或生成结论。修复轮必须有本轮独立验证结果。
   - **工作流整组接纳**　先核对同组所有输出、证据和角色权限，再合并并提交共享状态。组内任一项无效时，其他项不得单独推进阶段。已落盘的变更仍须保留真实回执并按需转人工审阅。
   - 独立模块（调研、拆解、实现、对抗找对头、验证、综合等）彼此解耦，Pro 编排策略支持高频迭代替换与热插拔。
2. **两阶段 MiroFish 式事件驱动 Swarm**：
   - 先跑完严谨的前置工作流，摸清约束、沉淀基础材料并生成高质量触发事件（Trigger Events）；
   - 一旦条件成熟，立即激活大规模异步事件驱动 Swarm：Agent 群响应事件流自主协同演化，突破传统固定树状派活的呆板上限。
3. **反回音室第一性原理 —— 「找对头（Adversarial Counterparts）」**：
   - 为避免大规模 Swarm 陷入“集体赞美同一条错误路线”的回音室效应，Swarm 运行时必须内建专职**找对头**力量：专门挑战主流高分假设、构造边界反例、审查代码隐患，并将被证伪的路线刻入只增不删的**负记忆路标**广播全网，防止重复浪费预算。
4. **共享目标文本 + 子文本群指针式通信（研究与实验核心原语）**：
   - 在中心控管与去中心化协作之间支持灵活拓扑：除主 Agent 调度外，支持通过**共享不可变目标文本**约束全局方向，子文本群承载海量中间发现；
   - **指针式通信原语**：A Agent 可向 B/C/D 发送极短控制指令 `X`，引导其按需读取指定子文本切片 `Z`（配合 DeepSeek Prefix Cache 锁住共享不可变前缀，力图避免全量广播导致的 `O(N²)` Token 爆炸）；
   - **工程务实注解**：该指针式通信的真实 Token 节省率、按节切片防读放大策略及并发写锁/版本同步机制（结合中心单写 `SharedState` 与路径租约 / Git Worktree）将在原型阶段持续观测与实测论证。
5. **不可破坏的验证与安全底线（对齐 Heraclitus ADR）**：
   - 目标不可变；所有工具执行回执由运行时侧真实签发，禁止模型编造引用；
   - 独立验证（`Verifier` 不共享求解者可变上下文，严禁自批结论），且与工作区指纹绑定；
   - 数学领域严格区分 `FormalProof`（Lean4）/ `SymbolicIdentity`（SymPy）与 `NumericSample`（仅用于构造 `Counterexample` 证伪，不可代替严格证明）。

---

## 第 6 章｜资料空间、工具生态、连接器、安全权限与模型体系

### 6.1 资料空间（Knowledge & Asset Space）

- **全通道零摩擦喂养**：
  - 支持将本地 PDF、代码仓库、文档、图片、网页链接**直接批量拖拽入窗口**；
  - 支持在右侧**纯正 IDE** 中直接编写个人笔记/资料并归档入库；
  - 支持通过**内置浏览器剪藏**与**全局快速截图**一键送入资料空间。
- **深处归档与资产复用**：
  - Chat / Work 产出的可交互网页、深度报告等高价值成果，经加标注后沉入资料空间深处；
- 由 Agent 自动规范命名与打标，供后续任意对话或 Pro Swarm 在需要时快速检索并二次调用/改造；
  - 全部图片资产经 Dream 自动视觉备注与去重统一管理。

### 6.2 工具生态、桌面原生能力与定时任务

- **桌面端标配基础设施**：内置可控浏览器（检索、页面抓取、交互验证）、全局快速截图、全局快捷键快速唤起、本地文件系统读写与终端命令执行（Windows 原生优先，不强制 Docker/WSL 依赖）。
- **定时与主动任务**：
  - 支持用户直接配置周期性定时消息与巡检任务；
  - 内置专用 **自然语言定时任务 Skill**：用户只需用自然语言描述“想在什么时候、让 Agent 盯着什么、做完怎么发给我”，Agent 自动编写任务定义并完成挂载。

### 6.3 连接器（Connectors）

- **标准能力扩展**：原生支持 **MCP（Model Context Protocol）**；
- **消息与协作生态**：支持开源 **Telegram**、**飞书** 插件，以及 **Notion**、**Canva** 等外部应用联动；
- **务实边界**：各平台连接器的能力边界严格遵循其官方开放 API 与真实权限限制（例如在平台允许的范围内支持手机端发消息远程唤醒/触发桌面 OpenO1 干活与接收结果回传）。

### 6.4 安全权限体系与双端审批

1. **三档清晰权限模型（全能力域统一映射）**：

   | 权限档位 | 本地文件 & Shell | 联网（`web_search` / `web_fetch`） | 可控浏览器（`browser`） | 桌面 Computer-Use |
   | :--- | :--- | :--- | :--- | :--- |
   | **只读（`ReadOnly`）** | 仅允许工作区读工具与只读白名单 Shell；禁止写盘 | 允许只读搜索与抓取（可按项目关闭；禁 SSRF） | 仅允许无头只读提取与截图（禁填表/提交/下载） | 禁止键鼠输入（仅显式允许时只读截屏） |
   | **限制（`Restricted`，默认推荐）** | 工作区内 `apply_patch` 自动放行并留 Work 账本；非只读 Shell、删除或越界路径挂起审批 | **只读搜索与抓取默认自动放行**（带 IP 级 SSRF 防护）；外发写请求/上传挂起审批 | 只读浏览自动放行；表单提交、下载与外部登录挂起审批 | **须先审批获取 `DesktopLease`**；硬拦截 OpenO1 自身窗口与 UAC 防自批准 |
   | **完全权限（`FullAccess`）** | 工作区与 Shell 自动放行（仍保留 Work 快照与 CAS 可回滚账本） | 开放（仍默认拦截 `openo1d` 自身端口） | 全自动放行（下载仍限 Work 沙箱目录） | 须在项目/Work 显式启用 `allow_computer_use: true`（仍保留防自批准与物理急停） |

2. **后悔药与多端可水合非阻塞审批**：
   - 工作区修改自动登记 Work 级变更账本与快照 / Git 隔离变更，支持按 Work 或按文件 CAS 冲突检测安全回滚；
   - `ApprovalBroker` 维护实际等待中的审批，按 `seq` 排序。客户端从 `GET /v1/approvals` 恢复队列，以 `approval_id` 识别请求，不能按同名 Worker、工具调用或序号推断归属。审批事件按项目、Chat 与 Work 过滤。工作结束、连接桥关闭或等待方退出时，清理对应的等待项，保留其他任务的同名执行者。
   - 只有第一个实际送达的决定生效。HTTP 客户端断开不撤回已送达的决定。审批记录和对应事件在同一事务内写入，提交后再广播。先答后到可直接出现终态，客户端不得把迟到的请求重新加入队列。重启后旧等待项过期，历史记录不能授权工具。
   - 事件写入失败时发送不含审批正文的全局 `resync_required`，客户端重新读取队列。运行时只补写审计，保留真实决定和答复来源，不重做工具操作。补写缓存最多 128 条，字符串容量总计不超过 2 MiB。关闭时仍有缺失，报告 `approval_audit_incomplete pending=N discarded=M` 并继续清理资源。失去可信依据的待审记录只能过期，禁止推断成批准或拒绝。

### 6.5 模型池、方言适配与主力基线（DeepSeek-First）

 - **“先接入、再分配”极简模型池**：用户可自由接入任意兼容 OpenAI / Responses / 本地推理端点的模型、API Key 与联网 `SearchProvider`（Tavily / Brave / Exa / SearXNG 等）；接入后只需在一张职责分配面板中将已有模型指派给 Chat、Work Standard、Boost 委派与 Pro 编排角色、Dream，以及完整交付范围内待接入模型池的 **`ide_tab`（IDE AI-Tab 专用低延迟/FIM 补全槽位，避免误用重推理模型，单主力模型时自动回退至兼容非思考快模型）**，**哪怕只接入一个主力模型也能全链路开箱即用**。
- **DeepSeek 主力基线（`ProviderDialect`）+ 可插拔生图 API**：
  - Wire 层内置 `ProviderDialect`（`DeepSeek` / `OpenAiCompatible` 等），精确适配 DeepSeek 的 `reasoning_content`、`prompt_cache_hit_tokens`、视觉多模态块与参数兼容（避免向不兼容端点错发 `reasoning_effort` / `max_completion_tokens` 及重复 `system` 消息），并采用原始字节流按行切分解码杜绝多字节中文 SSE 乱码；
  - 额外提供标准**生图模型 API 接口**，注册进模型池后主模型可直接按需调用生图并精准回嵌。

---

## 第 7 章｜视觉美学系统、宁静技术与 60fps 流体动效规范

### 7.1 流光溢彩珍珠白美学语言

源自参考设计语言（`https://fig-vibe.astral-wasp-8307.chatgpt.site/` 与曾用于验证珍珠白 WebGL 方向的 `<IridescentField />` 原型）：

1. **底层珍珠白光谱场**：以低眩光暖白/珍珠纸底（`#FAFAFA` / `#FAFAF8`）承载极低饱和度的多段虹彩流光（淡樱粉 -> 薰衣草 -> 冰蓝 -> 蛋白石薄荷 -> 暖珍珠），默认控制为极克制的低渗透透明度，确保长时间阅读数学推导与源码零视觉疲劳；
2. **显示偏好用户自主权**：支持用户在设置中一键切换 **轻淡流光 / 浓郁流光 / 纯白静谧** 以及 **完整流体动态 / 减少动态**；
3. **呼吸感半透明外壳与去噪内容区**：左侧栏与顶栏采用高通透半透明白底透出微弱珠光；主内容区摒弃沉重套娃阴影卡片，改用 **1px 极细发丝分割线** 组织结构，仅在浮层/弹窗保留克制柔影；
4. **印刷级文字与数字规范**：高对比深炭墨色字体层级（`#222222` / `#3F3F3F` / `#6A6A6A`），全站所有 Token、预算、时间、计数统一开启 `tabular-nums` 等宽对齐数字；
5. **`[TBD]` 待拍板视觉细节**：组件边角在“极简锐利直角”与“柔润玻璃圆角”之间的最终取舍，将在桌面高保真视觉原型阶段对比确定。

### 7.2 宁静技术（Calm Technology）外围状态场

流光溢彩珍珠白背景兼具**外围环境状态指示器**职能：
- 日常静默待机或常规 Chat 闲聊时，珠光呈极微弱的慢速呼吸；
- 后台有多个 Boost / Pro Work 正在推进时，背景微光呈现极其克制、不抢主焦点的律动反馈；
- 仅在需要用户拍板（安全审批）或某项攻坚达成里程碑突破时，以温柔明确的光感/轻信号提示，彻底避免焦虑感红点轰炸。

### 7.3 电影级 60fps 流体动效硬规范

OpenO1 全端动效以 [参考视频丝滑动效物理学与苹果动效 Skill 调研](./discussions/2026-12-17-fluid-motion-physics-and-apple-skill-research.md) 中逐帧标定的参数为**唯一准绳**，并已工程化沉淀为全局权威动效 Skill **`openo1-fluid-motion`**（`%USERPROFILE%\.agents\skills\openo1-fluid-motion\`，涵盖 5 处硬冲突覆写、WWDC23 弹簧解算与代码生成脚本、8 套 Web/React Motion 配方、Rune 桌面适配及 60fps/120Hz 自动化逐帧审计闭环）：

1. **物理层**：一律弃用“首帧跳变”的 `ease-out` 与“起手发黏”的 `ease-in-out` 屏内位移，统一采用具备 $v(0)=0$ 平滑起飞特性的二阶弹簧，按语义角色严格分层阻尼：
   - 高频指示器 / 胶囊滑块 / 压缩条：`T ≈ 275–330ms, bounce ≈ 0.12–0.15`；
   - 常规容器与三级侧边栏子 Work 展开收折：`T ≈ 305ms, bounce = 0`（绝对零晃动）；
   - 高能物理压叠撞击：`T ≈ 400ms, bounce ≈ 0.30–0.34`；
   - 按钮按压触觉反馈：`scale(0.97)`；校验失败：`7.5Hz` 脉冲水平抖动。
2. **光学层**：将 `filter: blur(4px)` 升级为一等光学语法——包括**错峰呼吸柔焦换字**（旧文案先淡出、`+67ms` 呼吸槽后新文案入场）、**光学景深焦点门控**与**前缀锚定 Diff 字符变形**；弹层与三级子 Work 列表严守**快壳慢芯**（壳 `50–67ms` + 子项 `25–33ms` 错峰，总长 `≤200ms`）；数字一律走按位遮罩滚轮（`NumberFlow` 范式）。
3. **AI 原生微交互映射**：
   - **Chat 流式输出 & 内联引用**：借鉴视频 Kyoto 原语，顶部来源圆点物理空降成内联引用胶囊，句子先以极淡珍珠彩柔光显影再沉淀为墨黑；
   - **划词/网页多点备注改写 & Diff 采纳**：借鉴视频 October 原语，变更时周边上下文临时压暗聚光，变更落定后词级 FLIP 平滑弥合；
   - **磨砂动态压缩条 & 资料空间归档**：借鉴视频 Desk 磨砂文件夹前盖板与 3 层压叠物理隐喻；
   - **移动端**：严格落实 Apple 流体手势 1:1 拖拽、边缘橡皮筋与释放后速度继承动量投影；
   - **Rune 原生 GPU 帧预算护栏**：生产桌面端基于 Rune 的 GPU 渲染路径；高负载布局或模糊动效期间降低背景动态效果的更新频率或细节，优先保持前景交互流畅；局部柔焦限小面积与 `≤220ms`；支持减少动态和减少透明度偏好。现有 Electron/WebGL 原型只作视觉参考，不作为生产界面依赖。

---

## 第 8 章｜现有工程基线与完整交付工作块

### 8.1 当前工程基线（诚实状态）

- **Rust 后端**：9 个 crate 已落地，包含 `openo1-protocol`、`openo1-apply-patch`、`openo1-tools`、`openo1-core`、`openo1-heraclitus`、`openo1-storage`、`openo1-runtime`、`openo1-daemon`、`openo1-cli`。此前已通过 `cargo fmt --all -- --check`、`cargo clippy --offline --workspace --all-targets -- -D warnings` 与 `cargo test --offline --workspace`；接口文档见 [`docs/API_V1.md`](./API_V1.md)。
- **已实现的后端能力**：UTF-8 SSE 解码、DeepSeek 方言与 `ImageArtifact`、O(N) 区间合并和 80%→40% 滞回压缩、SQLite WAL 单写线程与并发只读池、中英代码混合 FTS5、分片 SHA-256 ArtifactStore、Windows DPAPI、`ResourceCoordinator` 与能力包、SSRF 防护、纯 Rust CDP 浏览器、Windows Computer-Use 与急停、中文任务分流、多 Git Worktree、Work 级 CAS 回滚、`Standard`/`Boost`/`Pro`/`Workflow` 断点续跑、三档预算、Chat 4-Zone Prefix-Cache、双轨五层记忆与 Dream、子 Work 汇报和 `openo1d` 安全守护进程。三档模式数据库迁移已实现，真实旧库升级演练仍待完成。
- **桌面端**：正式实现位于 `apps/desktop/`，采用独立 Rust + Rune workspace，通过 `/v1/*` HTTP/SSE 连接 Daemon。当前代码仍在施工，已有 API、应用状态、SSE、Chat、Work、模型、记忆、桌面壳与动效模块；此前 `cargo check --offline --manifest-path apps/desktop/Cargo.toml` 通过，但仍有施工期未使用项警告，不能据此宣称完整桌面功能已验收。
- **完整目标中的待实现/待补契约能力**：IDE AI-Tab 端点、受控 Generative UI 协议、Work 初始附件读取与验收、资产库列表/搜索/归档 API、桌面 IDE/Canvas 与源码备注映射、连接器、移动端安全接入，以及真实外网/设备验证。它们属于同一产品交付范围，不因当前接口缺口而被移出范围。
- **真实验证边界**：真实外部 DeepSeek/LLM API 联调、外网搜索、Edge/Chrome CDP 自动化、Windows 多屏混合 DPI Computer-Use，以及 Linux/macOS 等平台端到端实测尚未完成，需在相应工作块和集成验收中验证。
- **旧前端原型与正式选型**：历史 Electron + React + Vite 原型仅用于视觉参考，不是生产依赖。桌面生产 UI 使用 Rust + Rune，代码位于 `apps/desktop/`；实现规格见 [`FRONTEND_SPEC.md`](./FRONTEND_SPEC.md)。

### 8.2 一次性交付目标与工程工作块

OpenO1 只有一个完整产品交付目标，不拆成多个产品版本。下表将完整范围拆成可验收工作块，按接口依赖安排先后，接口稳定的工作块可并行施工。实施时逐块完成各自范围内的契约、实现、客户端接入、测试和块级验收；所有工作块完成后再统一进行跨端集成验收，并整体交付。工作块只用于分工、实施和验收，单块完成不构成独立产品发布或缩减其余工作块的理由。不得删减功能、交付空壳入口、将未完成能力留给后续产品版本。文中 `/v1/*` 与 [`API_V1.md`](./API_V1.md) 中的 `v1` 仅标识 HTTP API 契约，不代表产品分期或发布顺序。

| 工作块 | 完整范围 | 集成验收要点 |
| --- | --- | --- |
| **A. Rust 核心、存储与守护进程** | Rust Workspace、SQLite WAL/读池/FTS、ArtifactStore、本地主权数据、Chat/Memory/Dream、Work/Workflow、三档执行模式、权限审批、恢复/回滚、EventBus、`openo1d` 与 CLI。 | 升级真实历史数据库副本并验证读取、续跑、事件、关联记录和回滚；协议、权限、安全与迁移行为可复现。 |
| **B. Rune 桌面主工作台** | 三主区布局、项目/Chat/会话树、流式消息与思考显示、模型池、记忆中心、Work 追踪、Diff/回滚、审批/急停、附件/截图、完整资料空间、连接器入口和本地设置。 | 接真实 Daemon 走通端到端主路径；断线恢复、权限状态、空/错误状态和真实数据呈现完整，不依赖伪造后端状态。 |
| **C. Pro、IDE、Canvas 与原生智能 UI** | Concept-Ledger Pro、动态多 Agent Swarm、独立证伪、动态工作流、纯正 IDE、AI-Tab FIM/Next Edit、受控 Canvas、网页多点备注与源码精确映射、受控 Generative UI。 | 补齐并实施所需 API/事件/权限/恢复契约；通过代表性复杂 Work、IDE 取消/低延迟、Canvas 往返和 UI 安全隔离验收。 |
| **D. 资料空间与外部能力** | Work 初始附件、资产库列表/搜索/筛选/归档/引用、Dream 图片备注与去重、MCP、Telegram/飞书、Notion/Canva、生图与搜索提供方、自然语言定时任务及 DSH 热插拔能力。 | 公开契约和权限适配与各功能一起完成；逐个连接真实服务或确定的契约测试，不展示不可操作的占位入口。 |
| **E. 移动端与跨设备协作** | 移动 Web/PWA/独立 App、与本机核心的安全局域网或私有中继连接、跨端 Chat/记忆查看、Work 追踪、手机审批/指挥、语音转文字/拍照输入及 1:1 触控手势。 | 验证认证、加密、跨网连通、断线续接、审批原子抢答、图片喂入和移动手势；遵守本地数据主权。 |
| **F. 全端性能、安全与交付验收** | Rune 兼容适配与升级基线、60/120Hz 动效、窗口/布局压力、后端性能候选基准、Windows DPI/UIPI、安全审查、Provider 联调、各端构建打包与恢复演练。 | 用可重复场景报告 p50/p95、超预算帧、资源占用与恢复结果；安全边界和用户可见行为通过集成验收。 |

工作块按实现责任划分。A 负责共享后端基础设施、核心数据与既有 Chat/Work 能力；C 负责 Pro 编排及 IDE、Canvas、受控 Generative UI 所需的能力实现和契约；D 负责资料空间服务、外部 Provider 与连接器。B 负责所有桌面 Rune 界面及对应客户端接入，不重复实现 C、D 的服务端逻辑。E 负责移动客户端和跨设备安全接入，F 负责贯穿各块的性能、安全、构建和整体验收。

### 8.3 完整交付的待办与实证清单

以下项目属于完整交付清单，须在对应工作块中实现并纳入集成验收：

1. **历史数据库升级演练**：用真实旧数据库副本覆盖 `chats`、`chat_nodes`、`works`、通知和事件数据，验证三档模式迁移后外键、索引、读取、续跑、事件和回滚兼容。
2. **Rune 适配与性能基线**：完成 Windows 桌面构建、启动、无窗口画面检查和真实帧采样；将易变 Rune API 集中在适配层，记录升级前后代表场景 trace 与帧数据。组件边角等普通视觉细节由原型核对。
3. **受控 Generative UI 协议**：定义并实现 UI schema、增量更新、事件回传、权限校验、会话恢复与持久化边界，并同步到 `API_V1.md`；在协议和沙箱验收完成前，客户端不得执行任意生成代码。
4. **DeepSeek 与搜索服务实测**：验证 `reasoning_content`、`parallel_tool_calls`、视觉输入混用、真实 `prompt_cache_hit_tokens` 和搜索 Provider 稳定性。
5. **Windows Computer-Use 实机测试**：标定多屏混合 DPI（100%/150%/200%）坐标映射，验证 UIPI/管理员窗口下的安全拒绝与可恢复降级。
6. **Pro Swarm 通信实证**：测量不同规模下指针式通信 Token 成本、分段读取放大、SharedState 并发一致性和对抗验证效果。
7. **连接器与跨设备安全**：验证 MCP/Telegram/飞书/Notion/Canva 等权限边界、移动端加密组网或私有中继、远程审批与断线恢复。
8. **资料空间 API 闭环**：核实 `StartWorkRequest.dispatch_spec.artifact_ids` 对应文件能否被执行者读取，补齐缺失的读取和错误处理，补齐资产库可分页列表、搜索/筛选、归档及引用关系接口；当前已有 `/v1/artifacts` 上传/按 ID 读取和 `/v1/works/{id}/inject` 运行中追加文件。
9. **后端性能优化实证**：按 [`PERFORMANCE_OPEN_QUESTIONS.md`](./PERFORMANCE_OPEN_QUESTIONS.md) 为 memory recall、Chat lineage、工具批次、FTS、EventBus、Artifact 写入和 `list_dir` 建立可重复基准；已有优化先记录真实 p50/p95、吞吐量和分配量，不以复杂度变化代替实测收益。
10. **完整产品集成验收**：将工作块 A–F 合并到同一可构建、可安装、可运行的交付物中，逐端验证 Chat/Work/移动协作、IDE/Canvas/资料空间、连接器、安全审批、数据迁移与性能门槛；任何能力未实现时，整体状态均保持“未完成”。

### 8.4 本轮审查遗留事项

2026-12-19 交接。先复验最后一批写入和恢复改动，再处理性能与界面缺口。下表只列本轮发现，完整范围见第 8.3 节。

| 状态 | 事项 | 接下来如何核实 |
| --- | --- | --- |
| 已改，待编译和回归 | 桌面、Runtime、Daemon 的最后一批改动 | 分别检查两个 Rust 工作区。桌面带 `perf` 检查测试目标，运行 Work、审批、SSE 和回合归属用例。后端运行 `chat_stream_cursor` 和 `chat_tree_pairs`，核对发布失败、插入其他事件及取消。检查 Heraclitus 连续中断后的分支失效与续跑指导。历史通过数不覆盖后续修改。 |
| 已改，待联调 | 断线恢复和超大视图 | 阻塞最后一次租约读取，期间发送 192 个合成思考增量和一条普通事件。核对快照提交前游标不动，提交后同一订阅接完尾段，旧回合尾段不进入新回合。分别让 Chat 和 Diff 超过 10 MiB，检查草稿、写入资格、审批及租约。详见[前端审查](./FRONTEND_REVIEW.md#最后一批改动待复验)。 |
| 已改，待联调 | 写请求跨断线和视图切换 | 延迟取消、续跑、纠偏、撤回及撤销的 HTTP 回执，检查同一操作只提交一次，旧回执不能清掉重开的草稿或误用旧确认。审批抢答和文件回滚分别检查真实请求次数、隔离库记录与文件结果。 |
| 待排查 | Work 详情先于新 Diff 返回的短暂间隙 | 让迟到的续跑回执触发刷新，先返回仍为暂停的详情，再延迟 Diff。核对无审阅标记时能否提前续跑，以及详情读取失败后能否手动重读。尚未实测复现，保留取消入口。 |
| 尚缺实现或证据 | 新建 Work 附件、桌面入口与动效 | 用正文含唯一标记的合成文件验证执行者确实读到了内容。按[界面缺口](./FRONTEND_REVIEW.md#仍缺的界面和设备验证)核对项目更新、记忆编辑、新建 Work、Worker 控制和平台输入。另查第 11 节的弹簧、背景和折叠动效。 |
| 待对照测量 | 目录分页延迟、慢读者恢复、Rune 滚动 | 在同一批文件上交替运行新旧目录算法，覆盖中文长名和目录密集场景。分开测 SSE 首帧与排空耗时。桌面区分离屏绘制、真实输入和呈现。详见[性能测量顺序](./PERFORMANCE_OPEN_QUESTIONS.md#后续测量顺序)。 |
| 待确定策略 | CLI 默认模型、模型池回退、目录排除项、Dream 预算和请求大小限制 | [后端任务清单](./BACKEND_LIGHTWEIGHT_AGENT_TASKS.md#需要负责人先定方向)列出源码位置和影响。轻量实施者可先做样例核对，保留当前默认行为。 |

上轮受可用内存限制，未完成最终桌面链接和整组联调。复跑时串行安排构建和压测，记录可用内存与进程峰值。未验证的低内存链接选项先在独立构建中核对，不改发布配置。
