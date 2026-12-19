# ADR: Heraclitus / BOOST 编排架构引入 OpenO1

- **日期**：2026-12-15
- **状态**：已采纳（Adopted — 架构决策已确认；具体实现进度见下文“基线与分阶段交付矩阵”，未经代码与测试核验的内容不表述为已实现）
- **权威依据与关联文档**：
  - `AGENTS.md`（不可破坏的架构边界与证据语义）
  - `docs/discussions/2026-08-14-heraclitus-runtime-gates.md`（Heraclitus Runtime Gates）
  - `docs/discussions/2026-07-30-tiered-execution-environments.md`（已采纳：分级能力授权与执行环境）
  - `docs/discussions/2026-08-13-no-blind-delegation.md`（No Blind Delegation）
  - `docs/discussions/2026-08-13-model-operable-session-tree.md`（私有 Session / Reasoning Tree）
  - `docs/discussions/2026-08-13-dsh-harness-design-notes.md`（Host / Client 双 Surface、Prompt 插件化、Fail-Fast Invariant）

---

## 1. 背景与目标

OpenO1 已完成基于 Rust 的基础运行时原型（5 个 crate：`openo1-protocol`、`openo1-apply-patch`、`openo1-tools`、`openo1-core`、`openo1-cli`），具备单循环 Agent Loop、流式 wire 适配（Responses API / Chat Completions）、工具并行调度、审批与中断机制。

在此基础上，本 ADR 决定引入 **Heraclitus / BOOST 任务组织架构**：

1. **用运行时协议与 Gate 替代 Prompt 层“劝模型自主”**：模型拥有认知自主权（Epistemic Autonomy），中心运行时 Heraclitus 拥有组织权威（Organizational Authority）。
2. **动态问题驱动的工作流演化**：不采用固定的 Solver-Critic-Judge 仪式；仅当多条路线具备独立假设、独立证据来源或独立错误分布，且预期收益值得额外预算时，才触发多路线/多 Worker 编排。
3. **可审计的真实证据与独立验证**：所有工具回执由运行时侧签发；worker/solver 只能产出候选证据，不能自批最终结论；数学领域严格区分 `FormalProof` / `SymbolicIdentity` 与 `NumericSample`。

---

## 2. 不可破坏的架构边界（对齐 `AGENTS.md`）

1. **中心单写状态机**：中心引擎是 `SharedState`、动作调度与结束判定的唯一所有者。Worker / Verifier / Planner 只能通过 `ModuleResult` 提交 `StatePatch`、claims、evidence、blockers、artifacts 与 next actions；禁止建立旁路状态、直接改写目标或绕过最终 Gate。
2. **目标不可变性**：`ImmutableGoal` 区分 `UserExplicit` 与 `Derived` 验收标准；任何模块不得删除或弱化用户显式标准。
3. **验证独立性与无自批**：`VerificationVerdict` 必须由独立 `Verifier` 产出，且必须绑定 `verified_workspace_fingerprint` 与 `workspace_remained_clean`；一旦工作区发生变更，旧验证结果自动失效。
4. **分级执行环境**：默认从 Tier 0（受控 Tool/API）开始；不得为每个 Subagent 默认分配完整 Linux 容器或持久环境；退出或取消前必须回收临时资源并保留需留存的 artifact。
5. **失败与预算留痕**：被否定的路线、失败的工具回执、未解决的 blocker、反例与预算终止必须以只增不删的方式保存在状态或 trace 中，严禁通过隐藏失败、跳过 Gate 或盲目重复原路线制造“成功”。
6. **Host / Client 边界**：内部 `ReasoningTree`（分支、回溯、压缩视图）属于 Host 私有认知状态，不直接暴露给 Client UI；`EventMsg` 仅向用户暴露经筛选的高层阶段、Worker 生命周期、Gate 判定与验证结果。

---

## 3. 已采纳的三项核心工程决策

### 决策 A：Windows 优先的并发写入隔离策略

- **默认模式（`DisjointPathLeases`）**：多个并发 Worker 共享 `Arc<WorkspaceLockManager>`；当声明的写入路径集合互不相交时，在主工作区上按路径字典序加锁并真正并行写入（锁在审批通过之后获取，避免等待人工确认时阻塞其他 Worker）。
- **同轮同文件竞争升级（`GitWorktree` + `MergeGate`）**：当同一编排轮次内多个竞争路线或 Worker 触及相同文件路径，且工作区为 Git 仓库时，自动升级为临时 `git worktree` 隔离执行，结果经 `MergeGate` 检查无冲突后再合入主工作区；发生冲突时拒绝破坏主工作区并将 diff 归档为 artifact。
- **非 Git 目录降级（`SnapshotSerialized`）**：在非 Git 目录下检测到写入路径竞争时，退化为基线文件快照 + 串行写入 + 失败回滚。
- **平台约束**：Windows 下不要求 Docker 或 WSL 作为默认前置依赖。

### 决策 B：默认单配置模型路由与覆写钩子

- 所有 `WorkerArchetype`（`Planner`、`Investigator`、`Implementer`、`Verifier`、`AdversarialCritic`、`MathProver`、`Synthesizer`）默认开箱复用用户单一的 `ProviderConfig`，零额外配置即可运行。
- 同时通过 `ModelRouter` 提供按 `(WorkerArchetype, Option<OrchestrationPhase>)` 细粒度覆盖模型名、`ProviderConfig`、`reasoning_effort`、`max_output_tokens` 与 `temperature` 的程序接口及环境变量钩子（`OPENO1_MODEL_<ARCHETYPE>`、`OPENO1_REASONING_EFFORT_<ARCHETYPE>`、`OPENO1_MAX_OUTPUT_TOKENS_<ARCHETYPE>`）。

### 决策 C：先写 ADR，再按 Phase 0 -> Phase 1 -> Phase 2 -> Phase 3 渐进落地

所有阶段在离线环境下必须保持 `cargo test --offline --workspace`、`cargo clippy --offline --workspace --all-targets -- -D warnings` 与 `cargo fmt --all -- --check` 全部通过，且不引入离线缓存外的新第三方 crate。

---

## 4. 关键数据结构与接口设计

### 4.1 协议层与基础 Crate 升级（Phase 0）

- **`openo1-protocol`**：
  - 保持 `EventMsg`、`Event`、`Op`、`Submission` 的 `Eq` 语义：所有分数与比例使用定点整数 `u16`（`*_bps: 0..=10000`），禁止浮点数进入协议事件。
  - `EventMsg::ApprovalRequested` 与 `Op::ExecApproval` 引入 `approval_id` 与 `scope_id`，彻底消除多 Worker 并发调用相同 `call_id` 时的审批歧义。
  - 新增 `Op::BoostTurn`、`Op::WorkerControl`（`Pause` / `Resume` / `Cancel` / `Steer`）以及结构化编排事件：`OrchestrationPhaseChanged`、`WorkerLifecycle`、`GateEvaluated`、`VerificationRecorded`。
- **`openo1-tools`**：
  - 抽离跨 Worker 共享的 `Arc<WorkspaceLockManager>` 与 `MutationDomain`（`InternalStateOnly`、`ReadOnly(paths)`、`WorkspacePaths(sorted_paths)`、`WorkspaceGlobal`）；审批通过后再在 `ToolOrchestrator` 内获取锁。
  - `ToolAccessPolicy` 在 `SessionApprovals` 之前执行检查；`SessionApprovals` 按 `(role_tag, key)` 隔离缓存，防止低权限 Worker 复用高权限审批缓存。
  - 新增 `VerificationShellPolicy`（验证命令白名单、禁止重定向/命令链接、`CARGO_TARGET_DIR`/`TMPDIR` 重定向至临时 scratch 目录）及执行前后 `WorkspaceCleanlinessSnapshot` 检查。
  - 新增 `RawOutputRecorder` 并在 `ToolOrchestrator` 中执行单次截断（消除 `shell.rs` + `orchestrator.rs` 双重截断），补齐 shell 元数据（`command`、`workdir`、`truncated`、`raw_output_bytes`），并在 Unix 补齐 `process_group(0)` + `killpg` 进程组终止以对齐 Windows `taskkill /F /T`。
- **`openo1-core`**：
  - 修复 `ApprovalBroker` 竞态与取消泄漏：使用 `std::sync::Mutex` 同步 `register(scope_id, req)` 返回 `(approval_id, receiver, RAII Guard)`，先注册再发 `ApprovalRequested`，Drop 自动清理，支持 `abort_scope(scope_id)`。
  - 新增 `TurnHook`（`before_model_step`、`on_model_response`、`on_tool_result`），允许运行时向模型可见工具输出追加 `[runtime_receipt_id: rcpt_...]` 真实回执脚注，并支持 pause/resume/steer 注入。
  - 将 `ContextManager` 升级为非破坏性 `CompactionView`，按完整 tool call / output 交换边界切分，修复并行工具调用切分错位并保留完整原始历史。
  - 修复 `ChatCompletionsClient::map_messages`（合并同轮 assistant 文本与 `tool_calls`，并将对话中段的 `Role::Developer` 安全转换为兼容消息格式）；为 `ModelRequest` 补齐 `max_output_tokens`、`reasoning_effort`、`temperature`；暴露 `SessionHandle::from_parts` 与 `run_turn_with_hooks`。
- **`openo1-cli`**：
  - 使用 `tokio::task::spawn_blocking` 实现非阻塞 FIFO 审批队列，使并发 Worker 事件渲染与 `Ctrl-C` 中断不再被 stdin 阻塞；新增 `/boost` 前缀与 `--profile` 入口。

### 4.2 Heraclitus 核心状态机与运行时 Gate（Phase 1）

新增 crate `crates/heraclitus`（`openo1-heraclitus`）：

- **核心类型**：`ImmutableGoal`、`OrchestrationProfile`、`WorkerArchetype`、私有 `ReasoningTree`、`PlanNode`、`RouteContext`（含 `base_snapshot_id`、`latest_workspace_fingerprint`、`WorkspaceIsolationMode`）、`SpawnPolicy`、`WorkPacket`、`ToolAccessScope`、`ExecutionReceipt`、`EvidenceItem`（含 `FileLineCitation`、`CommandReceipt`、`PatchDiffReceipt`、`MathVerification(FormalProof | SymbolicIdentity | NumericSample)`、`Counterexample`）、`WorkerReport`（必填 `remaining_gaps`）、`VerificationVerdict`、`EffectiveBudget` 与二阶段 `BudgetLedger`（`reserved` + 锁定 `verifier_reserve_bps` 底线）、`NegativeMemoryEntry`。
- **单写 `SharedState::apply_module_result` 六条 Fail-Fast 不变量**：
  1. 目标不可变性（`UserExplicit` 不可删除或弱化，goal hash 一致）；
  2. `RolePolicyTable` 角色写权限边界（禁止 Solver/Worker 自批 `VerificationVerdict`）；
  3. 回执真实性（引用的 `receipt_id` 必须存在于运行时签发的 `runtime_receipts` 中）；
  4. 数学证明语义严格性（`FormalOrSymbolic` 模式下仅 `NumericSample` 不可通过验证）；
  5. 工作区指纹刷新使旧验证失效（工作区变化立即将旧 `VerificationVerdict` 标记为过期）；
  6. 失败与拒绝只增不删（禁止清除失败路线、失败回执、blocker 或负记忆）。
- **四道核心 Runtime Gate + 综合后 `VerifierGate`**：
  1. `DecompositionGate`：复杂任务必须先形成结构化 `ProblemMap`；
  2. `DelegationGate`：基于 `BranchingPressure` 与预算余量决定单 Worker 推进还是并行 fan-out，并强制独立验证需求；
  3. `ReorganizationGate`：两阶段 `NoRepeatGuard`（软警告 -> 硬拦截）+ 客观 `StagnationDetector` -> `RepairPlanner` 或 `ForkNewRoute`（含 diff 归档与基线回滚）；
  4. `TerminationGate`：核验显式验收标准覆盖、无未决阻塞与反例、独立验证通过、`verified_workspace_fingerprint == route.latest_workspace_fingerprint` 且 `workspace_remained_clean == true`；
  5. Post-Synthesis `VerifierGate`：防止最终面向用户的综合回答编造回执引用、遗漏未决风险或掩盖工作区漂移。
- **持久化**：原子写入的 `CheckpointStore`（带完整性校验）与内容寻址（SHA-256）的 `ArtifactStore`。

### 4.3 Boost 编排执行层（Phase 2）

位于 `crates/heraclitus/src/boost/`：

- `IntakeTriage`：原子简单任务允许走 `FastPathSingleAgent`，避免机械多 Agent 仪式；复杂任务进入 Heraclitus 状态机。
- `SpawnPolicyEngine`：在 `ContinueSameWorker`、`PromoteWithContextFork`、`SpawnFreshWorker`、`SpawnIndependentVerifier`、`StopAndReplace` 之间决策，确保独立验证器不共享 Solver 的可变上下文。
- `WorkspaceLeaseManager`：实现决策 A 的路径租约、Git Worktree 升级与 `MergeGate`、非 Git 快照回滚与取消清理。
- `SubagentSupervisor`：实现 `dispatch_batch`、`await_next_event`、`inspect`、`steer`、`pause`、`resume`、`cancel`、`reclaim_resources` 与 watchdog，落实 No Blind Delegation。
- Host 控制工具：`submit_problem_map`、`submit_worker_report`、`submit_verification_verdict`、`report_progress`、`escalate_blocker`、`report_capability_gap`。
- `PromptAssembler` 与 `ModelRouter`。
- 内置独立验证器：`InvestigationCitationVerifier`（重读磁盘文件与行号摘要校验）与 `CodeTestVerifier`（在 `VerificationShellPolicy` 与干净度快照下运行测试）。
- `HeraclitusEngine` / `HeraclitusSession` 桥接至 `SessionHandle` 并接入 CLI `/boost` 与 `--profile`。

### 4.4 数学领域验证器与可复现评测 Harness（Phase 3）

- `MathDomainVerifier`：提供可选的 SymPy（`SymbolicIdentity`）与 Lean4（`FormalProof`）适配器，以及用于离线确定性测试的 `MathBackend` 抽象；强制 `NumericSample` 仅可用于发现 `Counterexample` 而不能替代证明。
- `BenchmarkHarness`：可复现的 `Direct` vs `Standard` vs `Boost` 对比评测框架，完整记录模型、配置、预算、token、耗时、通过率与 trace 产物路径，避免脱离实验证据的能力断言。

### 4.5 Composable Workflow & Role Registry（可组合工作流与角色注册体系）

**注册表管理可复用的工作组织定义，Heraclitus 决定一次任务实际怎样执行。** 工作流可以描述哪些步骤依赖哪些证据、何时切换路线、可以调用哪些角色，但调度、共享状态写入和结束判定仍归中心引擎。

通过 `HeraclitusEngineConfig.workflow` 或 CLI 的 `--workflow <JSON_FILE>` 选择工作流。显式选择时，即使是简单任务也会进入 Heraclitus 编排路径。每轮由 `DelegationGate` 决定可并行的规模，工作流按依赖和条件提供当前可执行的步骤，整轮结束后仍回到独立验证与 `ReorganizationGate`。未选择时保留原有分流逻辑。参见[定义包与调用示例](../../examples/workflows/README.md)。

#### 定义与调用

| 构件 | 职责 |
| --- | --- |
| `WorkflowDefinition` | 声明工作流的输入输出契约、阶段、依赖、转换条件，以及各阶段引用的角色或子工作流。 |
| `WorkflowRegistry` | 按标识和版本注册、发现和解析工作流，使不同任务可以复用同一份定义。 |
| `RoleDefinition` | 声明角色的 Prompt、所需工具与权限、模型偏好和输出契约。权限受 `WorkerArchetype` 与运行时策略约束，模型选择沿用 `ModelRouter`。 |
| `RoleRegistry` | 注册和发现可复用角色。不同工作流可以引用同一角色，如 `Investigator`、`Architect`、`Implementer` 或 `Reviewer`。 |
| `WorkflowInvocation` | 表示一次具体调用，绑定已解析的定义版本，记录父子调用关系、输入、可见上下文、执行进度、输出与终止原因。 |

同一份调查工作流既可以独立运行，也可以由实现工作流在遇到未知依赖时调用。两次调用复用定义和角色，各自保留调用记录。子调用只接收显式传入的上下文，按输出契约向父调用返回结果和证据引用。

#### 工作流如何组合

**Investigation、Analysis、Design、Implementation、Verification、Synthesis 是能力分类，不是 6 个必经阶段。** 修复简单 Bug 可以跳过设计，架构研究可以止于分析和综合，数学证明则可能在分析与验证之间往返多轮。

工作流用有向无环图（DAG）表达阶段间的依赖、分叉与汇合，用条件转换选择下一步。循环和递归调用显式声明退出条件，由运行时限制迭代次数和调用深度。例如，实现过程中发现接口行为与假设不符，可以嵌套调用 Investigation；若新证据澄清了接口约束，就带着证据继续实现，若证据推翻了原路线，则交由 `ReorganizationGate` 判断是修复还是换路。

#### 接入 Heraclitus

Workflow Runtime 是 Heraclitus 内部解释工作流定义、推进调用的执行层。它从两个注册表解析定义，将当前可执行的步骤映射到 `PlanNode`，沿用 Host 私有的 `ReasoningTree` 和现有 Gate，不另建规划器或维护第二份任务状态。

- **调度与生命周期**：依赖满足只表示步骤可以参与调度。是否并行委派仍由 `DelegationGate` 判断，Worker 由 `SubagentSupervisor` 监管。父调用取消时，取消信号向子调用传播，运行时回收资源并保留失败记录与必要产物。
- **预算与权限**：子调用从同一份 `BudgetLedger` 分配预算，保留独立验证所需的额度。工具权限以父调用授权范围、角色声明和运行时策略的交集为限。注册一个名为 `Reviewer` 的角色不会自动获得签发通过结论的权限。
- **结果与验收**：所有阶段和子调用的结果都通过 `ModuleResult` 提交，由中心引擎调用 `SharedState::apply_module_result` 执行 §4.2 的 6 条 Fail-Fast 不变量检查。工作流不能直接写入 `SharedState`。即使定义中没有单列 Verification 阶段，也不能跳过任务要求的独立验证。子调用返回只表示本次调用结束，整项任务能否完成仍由 §5 的 `VerifierGate` 和 `TerminationGate` 判定。

### 4.6 Concept-Ledger Boost（`work` 深度探索工作流 — 待实现设计）

在 §4.5 工作流与角色注册体系之上，规划内置的 **Concept-Ledger Boost**（面向开放难题、深度架构研究、复杂故障定位与数学探索的 `work` 深度探索工作流），以“关键词账本 + 先遣持续填词 + 后续轮次强行找新关键词 + 独立审批线程流式去重/热剪枝/动态决定轮次 + 跨维度关键词组合增深”打破单线推理的局部最优：

- **共享概念账本（`ConceptLedger`，挂载于单写 `SharedState`）**：
  - `ConceptNode`：记录规范词（`canonical_term`）、同义别名簇（`aliases`）、结构维度标签 `ConceptFacet`（`Entity` / `Mechanism` / `Constraint` / `FailureMode` / `Method`）、与 `ImmutableGoal` 的因果桥接说明（`goal_bridge`）、定点 `u16` 评分（`relevance_bps`、`novelty_bps`）、关联回执/计划节点及状态（`Proposed` / `Active` / `Expanded` / `Saturated` / `Pruned` / `Merged`）。
  - `ConceptCombination`：记录排序归一的 $k \in \{2, 3\}$ 元跨维度关键词组合、交叉深挖问题（`depth_question`）及协同预估分（`synergy_bps`）；通过**跨维度优先配对 + 每轮 Top-K 限流**避免 $O(N^k)$ 组合爆炸。
- **最小权限专用角色（仅限关键词，严禁越权）**：
  - **`ConceptScout`（先遣与后续发散关键词线程）**：注册在 `RoleRegistry` 的专用只读关键词角色（`read_only_only: true`）。先遣阶段围绕任务持续思考并往账本回填相关关键词；后续发散轮次注入账本已有与已剪枝条目作为排除集（Tabu Set），强制发掘正交新视角。该线程**可自行判断并新增关键词**，但权限严格限定在只读观察与轻量宿主工具 `propose_concepts`（仅能提交 `Proposed` 条目，**不能选择其他执行动作、不能修改工作区、不能裁决账本或批准任务结论**）。
  - **`ConceptReviewer`（独立关键词审批 Agent 线程）**：通过 `RoleRegistry` 中独立配置的审批 `RoleDefinition.prompt` 驱动（审查标准、去重与偏题判断均由专属 Prompt 表达，不硬编码脆弱词典规则），统一负责三项动态判断：
    1. **语义去重归并（`MergeAlias`）**：将换皮同义词合并至已有 `ConceptNode.aliases`，防止“强行找新词”退化为凑数；
    2. **偏题即剪（`Prune`）**：识别与 `ImmutableGoal` 无有效因果关联的偏题关键词与探索分支，记入 `NegativeMemory` 防复活，由中心引擎调用 `SubagentSupervisor::cancel` / `steer` **盘中及时关停偏题线程**；
    3. **动态发散轮次与组合决策**：**不写死固定发散轮次数**，由该审批线程依据当前概念覆盖度、有效新词产出与收敛态势动态决定继续强行发散（`ContinueDivergence`）、转入跨维度 Top-K 组合增深（`ShiftToCombination`）或收敛进入执行与验证（`ConvergeToExecution`）；底层仅以 `BudgetLedger` 的验证保底额度（`verifier_reserve_bps`）与工作流安全上限（`limits.max_steps` / `limits.max_depth`）作为不可绕过的物理熔断。
    - 该审批线程同样受 `RolePolicyTable` 与 `ToolAccessScope` 硬约束：**仅限关键词账本审批、组合筛选与发散轮次裁决，不得修改代码、不得执行写命令、不得替代 `IndependentVerifier` 签发最终结论**。
- **单写流式入账与证据闭环**：
  - `ConceptScout` 通过 `propose_concepts` 经 `HostControlSignal` 流式上报，中心引擎在 `await_next_event()` 中单写落地 `StatePatch::ProposeConcepts`；`ConceptReviewer` 通过 `adjudicate_concepts` 提交裁决，由中心引擎统一应用 `StatePatch` 并热停偏题 Worker。
  - 被选中的高价值关键词组合在 `ReasoningTree` 中转化为具体 `PlanNode`，可经由 §4.5 的 `WorkflowInvocation` 按需嵌套调用内置 `Investigation` / `Analysis` / `Implementation` / `Verification` 子工作流；任何组合产出的结论仍须绑定真实 `ExecutionReceipt`，并通过任务级 `IndependentVerifier`、`VerifierGate` 与 `TerminationGate` 后方可交付。

---

## 5. 执行流程总览

```text
User Prompt / Op::BoostTurn
  -> IntakeTriage (ImmutableGoal + Complexity + VerificationMode)
     ├─ [TrivialAtomic & allow_fast_path_for_trivial] -> FastPathSingleAgent (run_turn_with_hooks)
     └─ [Structured / Complex / Explicit --workflow]
          -> WorkflowRuntime (§4.5 已实现；§4.6 Concept-Ledger Boost 待实现：ConceptScout ⇄ ConceptReviewer 动态发散/热剪枝/跨维组合)
          -> DecompositionGate (Planner / Workflow -> ReasoningTree & ProblemMap)
          -> DelegationGate (BranchingPressure + BudgetLedger -> WorkPackets + WorkspaceLeaseManager)
          -> SubagentSupervisor (Workers + ReceiptTurnHook + Host Control Tools)
          -> SharedState::apply_module_result (6 Fail-Fast Invariants)
          -> Independent Verification (Verifier Worker / CodeTestVerifier / InvestigationCitationVerifier / MathDomainVerifier)
          -> ReorganizationGate (NoRepeatGuard + StagnationDetector)
             ├─ Continue / RepairPlanner / ForkNewRoute (archive diff + rollback) -> 回到执行轮
             └─ Ready for Synthesis
          -> Synthesizer -> Post-Synthesis VerifierGate -> TerminationGate
          -> CheckpointStore + EventMsg::TurnComplete / TurnAborted
```

---

## 6. 实施状态矩阵（随代码与测试验证更新）

| 阶段 | 范围 | 状态 |
| --- | --- | --- |
| 基线 | `protocol` / `apply-patch` / `tools` / `core` / `cli`（原 24 项测试） | 已实现并验证 |
| Phase 0 | 协议扩展、共享路径锁与验证 Shell 策略、单次截断、无竞态审批、`TurnHook`、非破坏性压缩、Chat 映射修复、非阻塞 CLI 审批队列 | 已实现并通过离线单元/集成测试与 Clippy/rustfmt 核验（其中 Unix `killpg` 与真实 TTY 交互式 stdin 审批队列未在目标环境实测） |
| Phase 1 | `crates/heraclitus` 核心状态机、6 条不变量、4 道 Runtime Gate + 综合后 `VerifierGate`、二阶段预算账本、`CheckpointStore` / `ArtifactStore` | 已实现并通过离线单元测试与 Clippy/rustfmt 核验 |
| Phase 2 | `boost/` 编排引擎、`WorkspaceLeaseManager`（含干净与脏工作区的真实 `git worktree` + `MergeGate`）、`SubagentSupervisor`（含 `Pause`/`Resume`/`Steer`/`Cancel` 与同 `call_id` 并发审批消歧）、Host 控制工具、内置验证器（含 LLM Verifier 运行时干净度与指纹强制校验）、CLI `/boost` 与 `--profile` | 已实现并通过离线单元与端到端集成测试（Mock 模型 + 真实本地文件系统与 Git worktree）；尚未在真实外部 LLM API 上做线上评测 |
| Phase 3 | `MathDomainVerifier`（AST 白名单沙箱化 SymPy / 禁用 `sorry`/`axiom` 的 Lean4 适配器）与 Direct / Standard / Boost 可复现 Benchmark Harness | 已实现并通过真实本地 SymPy 1.13.1 与 Lean 4 (`v4.36.0`) 子进程验证测试及离线 scripted benchmark；尚未连接真实外部 LLM 跑正式基准集 |
| §4.5 | 版本化工作流、角色注册、DAG、条件、循环、嵌套与递归调用、CLI 定义包 | 已接入 Heraclitus。2026-12-16 离线核验：17 项工作流引擎集成测试、3 项 CLI 进程测试通过，含本机回环模拟模型服务与真实文件读写；未调用外部 LLM。 |
| §4.6 | Concept-Ledger Boost（`ConceptLedger`、只限关键词权限的 `ConceptScout`、`ConceptReviewer` 独立审批线程动态去重/热剪枝/发散轮次与跨维度 Top-K 组合） | **已采纳设计，待实现**（尚未编写对应代码与测试） |

> 2026-12-16 核验记录（针对基线、Phase 0–3 及 §4.5）：`cargo fmt --all -- --check`、`cargo test --offline --workspace`（108/108 通过，覆盖 6 个 crate）与 `cargo clippy --offline --workspace --all-targets -- -D warnings` 全部通过。§4.6 尚未实施；任何关于真实模型能力提升的结论，仍须在运行带真实模型、配置、轨迹与基线的 Benchmark 后才能成立。
