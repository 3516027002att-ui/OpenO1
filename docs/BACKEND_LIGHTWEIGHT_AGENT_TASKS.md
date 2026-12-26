# 后端轻量实施 Agent 可接手事项

2026-12-18 对照 `crates/` 和 `apps/desktop/` 核对了源码。本次没有运行 Cargo。下文保留的历史结果只对应当时的检查范围。

**轻量实施 Agent 从首表领任务。** 可以补充样例、对照结果、标出文档偏差。遇到固定值先查调用方和已有配置。若发现重复定义或声明与行为不符，记下证据和影响范围，交给模块负责人决定是否合并。后文说明已有实现和改动风险，不能据此重写生产逻辑。

## 当前可以独立派发的核对工作

每次领一行。先找已覆盖的用例，只补缺少的场景。交付时写明源码位置、输入、期望、实际结果和未覆盖的环境。只读核对就写“源码核对”，有运行记录再写通过。发现结果不符，保留最小复现，不改生产代码或放宽原有断言。

| 任务 | 可交付成果 | 停止修改的边界 |
| --- | --- | --- |
| 核对目录页码与计数 | 对照 `crates/tools/src/handlers/list_dir.rs` 的完整排序参考实现，补首尾页、越界页、同显示名、链接和排除目录样例。逐项核对顺序、总数及下一页 | 保留原有权限、深度和从 1 开始的偏移。大目录测量见[性能问题第 7 节](./PERFORMANCE_OPEN_QUESTIONS.md#7-目录分页仍须付出精确计数的成本) |
| 核对并发报告样例 | 在 `crates/heraclitus/tests/merge_dispatch.rs` 的临时仓库样例中区分同 ID 冲突、缺报告与后一次合并失败。记录主树内容、报告数、节点状态、实际账本和是否进入审阅 | 不改预检顺序、预算、控制作用域、租约或取消条件。禁止为使样例通过而把失败分支改成成功 |
| 核对断线与回放样例 | 对照 `crates/runtime/src/event_bus/persistence_tests.rs` 与 `apps/desktop/src/api/sse.rs`，列出首次订阅、显式 0、缺少或变更 `epoch`、低序号恢复帧、写入失败的预期动作 | 仅用合成公开内容，禁止保存思考原文。审批、取消和实际持久化故障由负责人联调 |
| 核对审批顺序与关闭结果 | 查 `crates/runtime/src/event_bus/approval_tests.rs` 和 `crates/core/src/approval.rs`，记录答复先于请求事件到达、两个客户端同时答复、等待者退出、审计补记失败的预期结果。分别标出交付、审计、事件和关闭结果 | 只读既有用例。不要答复真实审批、修改用户数据库或重新执行工具 |
| 核对续跑资格和回滚回执 | 对照 `crates/runtime/tests/work_rollback_bookkeeping.rs` 和 `crates/daemon/src/security/idempotency_tests.rs`，按下文区分状态、审阅、文件操作、记账和 HTTP 回执 | 只读既有用例或使用合成回执。保留 API 与桌面入口的差异，不向真实 Work 发送写请求 |
| 核对桌面 Work 展示 | 使用已有无窗口用例核对项目切换、只读 Diff、过期确认、回滚记账失败的提示与按钮。区分只检查命中位置、模拟回执和实际改盘 | 不触发真实审批、急停或回滚。真实窗口、跨屏 DPI、实际写盘另行验收，见[桌面审查记录](./FRONTEND_REVIEW.md) |
| 整理历史测量输入 | 为已存在的基准记录构建、样本数、预热、输入规模、冷暖缓存、计时起止和有效样本数。把新增实测与历史数字分开 | 不用离屏帧数推断真实刷新率，也不用旧版平铺目录结果证明新算法加速。未执行的基准保留空值 |

## 已完成（勿重复派发）

### 合并 Zone 1 空闲刷新时长的重复定义

Daemon 已直接引用 Runtime 导出的 `DEFAULT_ZONE1_IDLE_REFRESH_MS`，默认值仍为 15 分钟，`DaemonConfig.zone1_idle_refresh_ms` 仍可覆写。此前 `cargo check --offline -p openo1-daemon` 通过。本次仅核对源码。

### 工具参数的默认值与上限已经核对

`exec_command`、`shell_command` 原来把超时和输出 Token 数声明为 `number`，Rust 实际按无符号整数解析。两处 Schema 现已共用定义，声明为非负整数。超时说明与执行代码共用常量，保留既有参数优先级、权限策略、资源上限和执行结果。

- `exec_command` 优先使用 `timeout_ms`，省略时才读 `yield_time_ms`。`shell_command` 只读 `timeout_ms`。未指定时均为 30,000 ms，执行前统一限制在 100 至 120,000 ms。输入 0 仍按 100 ms 执行，超过上限的输入仍按 120,000 ms 执行。
- `max_output_tokens` 省略时由会话策略控制。指定时，`crates/tools/src/orchestrator.rs` 取请求值与会话上限的较小值。

下表只涵盖已核对的参数，维持原样。下表中的路径相对于 `crates/tools/src/`。

| 工具 | 核对结果 | 依据 |
| --- | --- | --- |
| `read_file` | 从第 1 行开始，默认 2,000 行，最多 4,000 行 | `handlers/read_file.rs` 的 `spec` 和 `handle` |
| `list_dir` | 默认目录为当前目录，深度默认 2、最多 8，从第 1 项开始，默认 50 项、最多 500 项 | `handlers/list_dir.rs` 的 `spec` 和 `handle` |
| `grep_files` | 默认搜索当前目录，返回匹配行数默认 100、最多 500 | `handlers/grep_files.rs` 的 `spec` 和 `handle` |
| `web_search` | 批量查询去重后最多 8 条，每条默认 5 个结果、最多 15 个 | `handlers/web.rs` 的 `parse_search_args` 和 `WebSearchHandler` |
| `web_fetch` | 响应体默认 2 MiB，范围 1 KiB 至 8 MiB。超时默认 20 秒，范围 1 至 60 秒 | `handlers/web.rs` 的 `WebFetchHandler` 及 `web.rs` 中的常量 |

此前下列 3 项定向检查通过。Web 工具仅核对源码，未向外网发送请求。该记录不涵盖后来新增的目录分块筛选与上报工具检查。

```sh
cargo test --offline --locked -p openo1-tools --lib -- shell_schema_matches_timeout_and_token_arguments shell_tools_execute_truncate_timeout_and_classify read_file_list_dir_grep_files_and_plan_work
```

## 需要负责人先定方向

| 观察到的固定值或现状 | 位置 | 为什么不能直接让轻量 Agent 修改 |
| --- | --- | --- |
| CLI 默认模型 `gpt-5.2-codex` 与默认 API 地址 `https://api.openai.com/v1` | `crates/cli/src/main.rs` 的 `ProviderConfig` 默认值及环境变量解析 | 需要决定 CLI 是否沿用 OpenAI 默认，还是与 PRD 的 DeepSeek 主力基线和 Runtime 模型池统一。改动会影响首次启动体验与配置兼容。 |
| 通用模型池 fallback 使用的模型名（DeepSeek 无模型时为 `deepseek-chat`，其他 dialect 为 `gpt-4o-mini`） | `crates/runtime/src/model_pool.rs` 的 `resolve_provider_default_model` | 影响供应商兼容、错误恢复和使用成本，需要先定义 fallback 的产品行为。 |
| 列目录时不继续向下递归的名单（`.git`、`target`、`node_modules`） | `crates/tools/src/handlers/list_dir.rs` 的 `should_skip_dir` | 名单中的目录项仍参与计数。改动会改变 Agent 可见的工作区内容。 |
| Dream 每轮最多 120 个节点、6 张图，默认每日 100,000 Token 预算及空闲/夜间触发策略 | `crates/runtime/src/dream.rs` 的 `execute_run` 和 `crates/storage/src/sql/v1_initial_schema.sql` | 影响记忆质量、模型成本、任务时长和本地资源，需明确产品策略并用实际数据评估。 |
| Daemon 标准 JSON 体 4 MiB、幂等响应 2 MiB、原始 Artifact 上传 64 MiB、JSON Artifact 体 44 MiB | `crates/daemon/src/security.rs`、`crates/daemon/src/routes/artifacts.rs` | 直接关系到拒绝服务防护、内存峰值和客户端兼容，不能为“更灵活”而无依据放宽。 |

## 负责人已经实现的行为与尚待验收的边界

### Work 独立选择执行档位

`crates/runtime/src/chat_tools.rs` 的 `spawn_work` 只提供 `standard` 和 `boost`。Standard 由单个 Agent 执行。Boost 的协调者最多委派 1 名专家，并独立核验结果。档位不改变权限。

`crates/runtime/src/work_manager/permissions.rs` 在创建 Work 时解析模式与权限。独立任务、关联会话的任务和 `spawn_work` 省略选项时先读固定值，再读上次手选值，首次使用 Standard 和完全权限。创建事务仍校验 `parent_chat_id` 指向的会话是否存在。新建 Chat 可省略 `execution_tier`，`crates/runtime/src/chat_engine.rs` 将创建请求中的兼容值统一为 `standard`。历史会话保留的字段不参与 Chat 或 Work 调度。

`crates/storage/src/sql/v2_execution_tiers.sql` 只把迁移前的 `boost` 和 `deep_research` 记录转为 `pro`。历史记录保留原档位。Pro 已锁定，新建请求指定 `pro`、`deep_research` 或 `deep-research` 时，服务返回 `423 work_tier_locked`。

### 历史档位与独立工作流的报告核验

**Pro 与 Workflow**　`crates/heraclitus/src/state/batch.rs` 在合并隔离工作树前预检整组结果，提交前再检查当前状态。同 ID 的证据、主张或阻塞项只能按相同内容复用。引用限于已提交或本报告提供的证据。`boost/host_tools.rs` 按原顺序补齐引用，越界评分可修正后重试。Workflow 在 `workflow/runtime.rs` 中还检查阶段、依赖和推理树，局部判决不认证整条路线。失败时不得接纳一部分成功报告。循环上限诊断、已产生的真实回执和人工审阅理由需要保留。

**普通 Pro 分支**　核对 `boost/engine/branch_tests.rs` 的倒序依赖、预算、取消和续跑样例。只有 `independent_branches[].depends_on` 引用分支 ID。`ProblemMap.dependencies` 是说明文字。串行执行仍要先完成前置任务，预算不足时停止。旧路线、旧轮次或工作区漂移前的报告不能解锁后继。不得把无就绪分支改成全部派发，也不得把一批执行算作一次修复轮。

同批其他成果已接纳时，明确取消且没有后继的分支在续跑时可以跳过。依赖被取消的分支须等前置任务重新执行成功。普通失败、未启动和已取消三种状态不可互换。开始新一轮执行时，即使文件指纹未变，也须重新验证。上一轮已通过验证、工作区未变且没有新指导时，才能在中断后直接恢复合成。空分支计划须有单执行者理由，并核对实际执行者的报告。

连续恢复时，前置任务重跑后再次中断，旧后继仍应失效。续跑指导交给剩余执行者。当前轮已无待办时，重新核对以前完成的成果，不可机械重复已执行的写入。仅凭任务名称或旧报告摘要不能判定任务已完成。

**普通 Pro 调研**　同一执行者重试时可能沿用原有名称。检查点以报告 ID 保存本次派发实际产生的工具回执和随附证据。核对时覆盖原轮次恢复、同名执行者重试、无来源的旧检查点和历史引文失效。只有本轮已接纳报告的真实读取或有效引文能够支持调研结论。模型填写一个旧 ID 不能证明本轮读取过。旧检查点缺少来源时重跑相应调研节点，不要从执行者名称反推归属。

普通 Pro 的 9 条定向用例和验证记录见[性能问题第 11 节](./PERFORMANCE_OPEN_QUESTIONS.md#11-多执行者工作树与合并)。核对时按实际运行的代码记录结果，区分功能检查和性能测量。

**Supervisor**　`boost/supervisor.rs` 为每次派发生成独立作用域。不同 Work 的同名执行者不能互相干预。取消、超时和异常退出都要等已产生的工具回执与控制信号收尾，最终只结算一次。普通 Pro 可以保留单独取消且未观察到直接写入的执行者之外的成果。Workflow 组内取消时拒绝该组提案。已改盘的结果以真实回执和审阅状态为准。

### 审批已经送达时，补记审计不能再执行一次工具

设想桌面和另一个客户端同时答复，先送达的客户端又恰好断线。决定是否生效，取决于 `crates/core/src/approval.rs` 的 `ApprovalBroker::resolve_atomic` 能否把答复交给仍在等待的工具。`crates/runtime/src/work_manager.rs` 的 `resolve_approval` 串行处理同一 `approval_id` 的并发答复，交付后由后台任务接管回执。此时 HTTP 断开不会撤销决定。

| 核对点 | 源码已经实现的行为 | 容易造成的误改 |
| --- | --- | --- |
| 谁还在等 | `list_pending_approvals` 读取实时 Broker。提交答复时，已知终态或已过期记录返回 `409 approval_already_resolved`。未知 ID 或接收者在交付前关闭时可能返回 `404`。遇到这两种结果都重读队列 | 用 SQLite 旧行、同名执行者、`call_id` 或队列序号授权。把 `404` 当作允许重发 |
| 谁负责取消 | `crates/runtime/src/event_bus.rs` 的 `spawn_tracked_event_bridge` 跟踪等待者退出。桥关闭时清理它观察到的等待者。`abort_scope_approvals` 先取消该作用域及子作用域，再等在途回执并核对审计 | 按名称取消其他 Work 的等待者，或用迟到的取消覆盖已送达的决定 |
| 哪些事件可以发布 | `crates/storage/src/repo/works.rs` 的 `append_approval_then` 将审批请求或最终决定分别与对应事件同事务提交，提交后才广播。决定可以先于请求到达，迟到的请求不能重新打开审批。重复记录不占新事件序号 | 直接转发引擎的 `ApprovalResolved`，或假定一定先有请求事件 |
| 审计写入失败 | 持久事件写入失败时，EventBus 发出不含审批正文的全局 `resync_required`。客户端重新读取状态。对已交付的决定，服务端只补记原审计，补记不会重发事件 | 重新调用工具、伪造 `Abort`，或删除断线后的恢复读取 |

### 审计补记失败时仍要完成关闭并报告错误

`crates/runtime/src/event_bus.rs` 先尝试补记已交付的决定。写入仍失败时，将原决定和答复人放入独立的补记队列。队列最多 128 项，记录所占的字符串分配容量合计最多 2 MiB。按作用域清理和关闭时会尝试补记。曾经丢弃的记录仍计入 `discarded`，不能因为后来队列清空就宣称审计完整。

`crates/runtime/src/lifecycle.rs` 先停止接纳新任务，发出取消信号并终止待审批请求。已接纳的任务和完成回调退出后，再清理等待者、补记审计，将残留的待审批记录标为过期，最后关闭存储。只要 `pending` 或 `discarded` 非零，关闭结果就包含 `approval_audit_incomplete pending=… discarded=…`。多次关闭共享同一结果，等待关闭的调用者超时也不会中断清理。`crates/daemon/src/lib.rs` 的 `serve_until` 清理 `daemon.json`、释放 `daemon.lock` 后向调用方返回错误。

可对照 `crates/runtime/src/event_bus/approval_tests.rs` 的 `shutdown_reports_discarded_audits_even_after_remaining_repairs_succeed` 和 Daemon 的 `persistent_approval_audit_failure_reaches_caller_after_daemon_cleanup`。前者预期 `pending=0 discarded=1`，后者预期 `pending=1 discarded=0`。两者都要报告失败。

### 续跑要同时满足任务状态和工作区条件

`crates/runtime/src/work_manager.rs` 的 `start_resume` 在第一次等待前先占用该 Work 的执行位置，防止并发续跑或回滚。`crates/daemon/src/routes/works.rs` 对空请求体只采用默认参数。桌面按钮的条件见 `apps/desktop/src/app/work/writes.rs`。即使检查点有效，任务状态仍可能阻止续跑。

| 情况 | 核对结果 |
| --- | --- |
| `paused`、`interrupted_resumable` | 后端和桌面都可发起续跑，仍要通过审阅、检查点和工作区预检。桌面固定发送 `allow_workspace_drift=false` |
| `cancelled` | 后端接受显式续跑，桌面不开放该入口。不要为了让两侧一致而删掉后端兼容行为或增加桌面按钮 |
| `completed` | 已结束，返回 `409 work_already_completed` |
| `queued`、`running`、`waiting_approval`、`failed` | 不能续跑。若未被在途操作或审阅检查提前拒绝，返回 `409 work_not_resumable` |
| 重启恢复 | `recover_on_startup` 使上次遗留的待审批记录过期，并将 `queued`、`running`、`paused`、`waiting_approval` 改为 `interrupted_resumable`。保留审阅要求，不自动调度 |

**审阅只对用户看到的检查点有效。** `phase` 为 `workspace_review_required` 或 `rollback_review_required`，或 `result.workspace_review_required`、Diff 的 `workspace_review_required` 任一为真，都要先核对工作区和 Diff。把同一份 Diff 的 `work_id`、`checkpoint_seq` 和完整 `checkpoint_sha256` 填入 `reviewed_checkpoint` 的 `work_id`、`seq` 和 `sha256`。缺少必要确认时返回 `409 work_workspace_review_required`。序号倒退、同序号摘要改变或确认身份不符时，`409 work_checkpoint_changed` 要求重新读取。磁盘检查点可以领先 SQLite。

`require_workspace_review` 对需要审阅的失败任务还有一道限制。除 `phase=rollback_review_required` 外，这类任务的最终检查点可能没有保存，历史 Diff 只供查看，续跑和回滚都返回 `409 work_checkpoint_changed`。若 `phase=rollback_review_required`，重新审阅后可另行回滚，`failed` 仍不能续跑。相关反例见 `crates/runtime/tests/work_rollback_bookkeeping.rs`。

### 回滚要分清实际改盘、SQLite 记账和 HTTP 回执

`crates/heraclitus/src/boost/workspace_lease/snapshot.rs` 扫描出的差异只供查看。普通扫描分批归并，Workflow 先准备差量，接纳后再核对账本写入。实际写入另有回执。桌面只允许选择 `rollback_eligible=true` 的文件，混入只读路径时拒绝整组。首次提交把当前 Diff 的 `checkpoint_seq` 填入请求的 `expected_checkpoint_seq`，显式列出非空且不重复的 `paths`，设 `force=false`，省略 `expected_conflicts`。审阅态还要带 `reviewed_checkpoint`。即使后端兼容旧客户端的空请求体，桌面也要保留这些检查。

收到 `409 work_rollback_conflict` 后，用户另行确认覆盖才可用新键提交 `force=true`。保留原路径全集和检查点，带上完整的 `expected_conflicts` 及每项摘要。`crates/heraclitus/src/boost/workspace_lease/rollback.rs` 在写入前复核目标和冲突，完成后逐项再核对。若返回 `work_checkpoint_changed` 或 `work_rollback_conflicts_changed`，旧确认作废，从读取 Diff 和普通回滚重新开始。

**带幂等键的回滚有专门处理。** `crates/daemon/src/security.rs` 的 `handle_idempotent_post` 用路由匹配结果识别回滚。键按实际路径和查询串隔离，请求体按原始字节计算 SHA-256。记录有效时，同键换正文返回 `409 idempotency_conflict`，连 JSON 空格变化也算不同。相同回滚的等待方只接收回执，绝不接手执行。普通 POST 失败后等待方可以重新竞争执行资格，这条规则不能套到回滚。

| 回执 | 服务端如何处理 | 客户端可做什么 |
| --- | --- | --- |
| 回滚成功 | 受理后即使 HTTP 断开，后台仍可完成写盘和记账。可缓存的成功回执供同键请求读取 | 核对 Work 和原路径全集，分别显示恢复、删除和已还原跳过。历史 Diff 仍有该路径，不能证明文件尚未恢复 |
| 回滚被 4xx 拒绝 | 已在等的请求共享可读取的拒绝回执，不为后续请求保留该拒绝 | 按具体错误重读或重新确认，不能自动改为强制覆盖 |
| `500 work_rollback_partial` | 至少一次文件操作已经完成。`bookkeeping_saved=true` 时只把已完成操作绑定到原检查点，保留 Work 状态，清空工作区指纹，设 `phase=rollback_review_required` | 核对实际操作，未列出的路径只说明缺回执。记账成功后重新审阅才能另选文件。记账失败或回执损坏时，不得在同一或更早检查点重提原范围 |
| `500 work_rollback_bookkeeping_failed` | 磁盘操作已完成，SQLite 记账失败。`details.outcome` 保存磁盘结果 | 核对 Work 和路径并保留告警。严禁重放本次操作，换键和强制覆盖也不例外 |
| `500 work_rollback_outcome_unknown` | 首个请求中断或已受理回执无法缓存时，同键等待方和缓存命中方收到结果未知。首个调用方可能已拿到超限的完整回执 | 列出原选择，重读 Diff，人工核对工作区和记录。不能推断没有改盘，也不能自动重发 |

回滚的可缓存 5xx 回执也能按原键读取。`X-Idempotency-Replayed: true` 只表示取到了已有回执。缓存仅在当前进程内有效，最多 1,024 项，单份响应上限 2 MiB，完成后保留至多 10 分钟。已完成项可提前淘汰，全部名额都在执行时新请求返回 `429 idempotency_busy`。无键请求没有这层保护。核对样例见 `crates/daemon/src/security/idempotency_tests.rs`。

`failed_bookkeeping_reports_disk_outcome_and_allows_clean_retry` 在隔离环境中撤掉故障注入后直接调用 Runtime，验证已恢复文件被识别为 `skipped_already_clean`。这条用例没有经过 HTTP 中间件，不能用它给客户端添加重试。`crates/storage/src/sql/v4_rollback_checkpoint.sql` 保留旧记录的空序号。同一 Work、同一检查点和摘要下的恢复路径才可用于核对漂移，恢复后文件又被改动时，`allow_workspace_drift=true` 也不能跳过核对。

### 桌面核对仍要保留原任务归属

| 场景 | 可独立核对的结果 | 须由负责人处理的部分 |
| --- | --- | --- |
| 切换两个没有选中会话的项目 | 列表按项目筛选，旧 Work 的详情、Diff、提交目标和确认均失效 | 请求归属、恢复代次、过时回包与实际改盘回执 |
| 中途取消或文件合并失败 | 以 Work 最终状态为准，已写入的文件和被拒绝的建议分开说明 | Worker 身份、租约、报告预检、合并与预算释放 |
| 回滚发出后断线或切换任务 | 在途操作仍占用原 Work，迟到回执只归原任务。核对[桌面实施文档](./FRONTEND_SPEC.md#33-work-的写入和文件回滚)和 `apps/desktop/src/app/work/receipts.rs` | 在途写入锁、跨连接的记录归属、部分写入和记账失败后的恢复 |

验证旧库时使用独立副本，不要直接改用户的工作库。历史 `boost` 迁移和同名文件回滚记录都有明确适用范围。不能仅凭名称推断新语义。

## 不要误列为硬编码缺陷

`crates/storage/src/db.rs` 的 `DbConfig` 已暴露只读池容量、Chat 预留读取槽、写入队列容量、mmap 与 busy timeout 等参数。它们有默认值，但可由初始化配置覆写，不应重复造配置层。

## 继续优化时怎么交接

默认值合并和参数核对已完成。后续从首表选取独立核对任务。若要修改算法、队列上限、并发度或缓存策略，先核对[性能与算法开放问题](./PERFORMANCE_OPEN_QUESTIONS.md)中对应的测量条件，由负责人比较候选实现。审批与取消、多端并发、关闭失败、历史库迁移、真实设备输入和回滚写盘要分别保留运行证据。源码或模拟回执能说明预期行为，实际联调结论需附对应的运行记录。
