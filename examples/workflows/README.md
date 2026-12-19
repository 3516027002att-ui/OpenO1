# 在 Heraclitus 中运行工作流

[source-review.json](source-review.json) 定义了一次只读源码核查。第一轮调查有证据缺口时，调用内置的 `Investigation@1` 补查；没有缺口就直接复核。两条路径都返回 `review` 阶段的结果。最后，Heraclitus 仍要独立核验引用，再决定能否交付。

在仓库根目录运行，模型配置沿用 OpenO1 CLI：

```powershell
cargo run --offline -p openo1-cli -- --workflow examples/workflows/source-review.json --sandbox read-only --prompt "调查 Heraclitus 如何判断工作区指纹已经过期，给出文件和行号"
```

这里的 `--offline` 只限制 Cargo。实际调用模型需要配置提供方。下面的测试改用本机回环服务，无需提供 API Key：

```powershell
cargo test --offline -p openo1-cli --test workflow_cli
cargo test --offline -p openo1-heraclitus --test workflow_integration
```

## 定义包

入口 `entry` 必须给出精确的 `id` 和正整数 `version`。顶层 `inputs` 是入口参数名到字符串的映射，名称要与定义中的 `inputs` 全部匹配。可选的 `roles`、`workflows` 注册到本次运行使用的注册表，不会改写其他会话。重复注册同一版本或引用未注册的角色、版本均会被拒绝。

内置的 Investigation、Analysis、Design、Implementation、Verification、Synthesis 各自都是可直接调用的版本 1 工作流，均接收一个 `task` 输入。它们没有预设执行顺序。

每个阶段指定 `role` 或 `invoke`，二选一。`depends_on` 只声明先后关系，不会自动传递上下文。工作流内的依赖必须构成 DAG，能否并行仍由 `DelegationGate` 和工作区租约决定。

- **传值**：`{"input":"name"}` 取调用参数，`{"literal":"text"}` 传常量，`{"stage":"inspect"}` 取直接依赖的结果。若条件分支可能被跳过，用 `{"first_available":["follow_up","inspect"]}` 取第一份可用输出。必需输入缺失时停止。
- **分支**：省略 `when` 表示无条件执行。可用 `has_gaps`、`no_gaps`、`passed`、`failed` 查询直接依赖，也可用 `{"input_equals":{"input":"mode","value":"deep"}}` 或 `{"input_has_gaps":"task"}` 判断调用参数。
- **循环**：例如 `"repeat":{"until":"no_gaps","max_iterations":3}`。要将上轮结果传回同一阶段，可在其 `inputs` 中写 `{"previous":{"feedback":"seed"}}`，首轮取调用参数 `seed`。也可用 `until: "passed"` 等待局部验证通过。达到迭代上限仍未满足条件，调用失败。
- **递归**：允许有显式条件出口的自调用和互相调用。根调用深度为 1；`limits.max_depth` 默认 8，`limits.max_steps` 默认 256。步骤上限跨嵌套、重试和重组轮次累计。所有调用共用一个预算账本，局部验证和局部综合不能挪用最终验证的预留额度。
- **返回**：`outputs` 依次列出对外返回的阶段。只合并实际产出的摘要、缺口、证据和回执引用、局部判定。所有指定输出都被跳过时不能成功。调用记录和中间证据由 Host 留存。

## 角色与权限

自定义角色声明 `id`、`archetype`、`prompt`、`scope`、`output`，可另给出 `model` 偏好。显式路由配置优先于角色偏好，未指定则用默认模型。角色名不决定权限：例如 `Reviewer` 使用 `adversarial_critic` 原型，只能提交审查报告。

| 原型 | 输出契约 | 提交方式 |
| --- | --- | --- |
| `investigator`、`implementer`、`math_prover`、`adversarial_critic` | `report` | `submit_worker_report`，包含 `remaining_gaps` |
| `planner` | `problem_map` | `submit_problem_map`，局部问题图不替换根问题图 |
| `verifier` | `verdict` | `submit_verification_verdict`，只控制局部分支 |
| `synthesizer` | `summary` | 非空文本，不代表整项任务通过 |

顶层与阶段的 `scope` 都可进一步收窄工具和路径。写权限下的空 `writable_paths` 表示不额外限制路径；需要只读时请显式设 `read_only_only: true`。指定有限写路径后，不能通过全局 shell 写入。审批、沙箱和运行时原型策略仍然生效。

Rust 接入时，将 `WorkflowRuntime::from_json` 的结果包装为 `Arc`，赋给 `HeraclitusEngineConfig.workflow`。也可以分别构造 `WorkflowRegistry` 和 `RoleRegistry`，用 `WorkflowRuntime::new` 绑定入口。运行结束后，`HeraclitusRunOutcome.shared_state` 中的 `workflow_invocations` 可用于回查版本、父子关系、每次迭代和终止原因。
