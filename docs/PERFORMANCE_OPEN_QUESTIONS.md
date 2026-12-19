# 性能与算法开放问题清单

2026-12-18 核对了 `crates/` 中的 Rust 后端和 `apps/desktop/` 中的 Rune 桌面端。下文分开记录源码已实施的改动、指定负载的实测和仍待验证的问题。单组基线只能说明该环境下的成本，前后对照也只适用于给定的输入、构建模式和测量边界。

后端的独立基准放在各 crate 的 `examples/` 下，桌面固定场景在 `apps/desktop/src/perf/` 下。文中注明了额外实验的测量方法。对照历史数据时要核对计时起止和版本，尤其要区分 EventBus 单操作、SSE 响应体和客户端实际收到并绘制的耗时。

## 从源码能确认哪些变化

这里的“已实施”仅表示实现已经写入仓库。下方的历史数据保留当时的构建和负载。各节另列已执行的功能检查和待测的性能问题。负责整理样例的实施者可以按[后端任务清单](./BACKEND_LIGHTWEIGHT_AGENT_TASKS.md)核对输入和结果。改变调度、持久化或回滚语义的工作由模块负责人处理。

- Memory recall 的多实体类型路径按类型批量 `IN (...)` hydrate；仅 Memory 查询则在 FTS 候选扫描中直接 JOIN 活跃记忆，保留原始 BM25 顺序、过滤、去重和候选上限语义。
- Chat 历史分页只保留窗口内的 ID，一次 `IN (...)` 查询读取节点详情，再按分支顺序重组。生成和 Work 汇报另用分支上下文缓存，尚无命中与重建的耗时对照。
- SQLite 通过部分索引 `idx_project_memories_previous_version` 加速项目记忆版本链的外键查找。已有内存库删除对照，完整删除事务仍需测量。
- 工具批次执行已改为最多 32 个 Tokio 任务同时在途，完成一个再补下一个，保持原始 `call_idx` 顺序、取消语义和 panic fallback。
- FTS 分词已改为 `char_indices` 增量扫描；连续 CJK run 以原文切片表示，bigram 通过迭代器生成，避免每个 bigram 单独分配 `String`。索引与查询分词规则保持不变。
- `list_dir` 按页尾需要的项数分块筛选同级目录项，页外子树只计数。精确的 `total` 仍要遍历指定深度。页码越深，候选项可能越多。
- EventBus、订阅者和 SSE 待发送队列共享事件。HTTP 响应体被读取时才编码，降低慢读者积压时的额外内存。大批量恢复读取时的排空耗时在实测中上升。
- 桌面消息列表和大纲为 Rune 虚拟行提供版本信息。离屏合成流式文本与 Diff 的每帧分配下降，滚动耗时未获得稳定改善。
- Daemon 的 Zone-1 空闲刷新默认值已统一引用 Runtime 常量，避免跨 crate 漂移。
- 持久事件随 SQLite 写入结果发布。写入失败会在实时流和回放中留下恢复边界。运行时关闭前先等待已接纳的工作和完成回调收尾。审批请求、答复和取消按审批 ID 排序，审批状态与对应事件同事务写入。
- Pro 与 Workflow 会在合并隔离工作树前检查整组提案。Supervisor 用每次派发独有的作用域隔离同名执行者。工作树部分写入时保留真实回执，文件审阅与回滚仍需单独确认。
- 工具批次、混合类型 recall 和 Artifact 写入已有合成基线。本文各节说明尚未覆盖的生产负载。

## 已测量的优化与基线

`list_dir` 的历史对照测量了省去普通文件完整路径分配的改动，时间早于分块筛选。基准通过 `ToolRouter` 调用正式 handler，在临时目录预建平铺空文件，计时仅覆盖请求执行，不计建目录成本。每个进程先做 2 次预热，再采集 30 次样本。使用 Cargo release 构建，P50/P95 取单进程样本分位数。

| 平铺文件数 | 旧实现 P50 / P95 | 省去路径分配后 P50 / P95 | 观察结果 |
| ---: | ---: | ---: | --- |
| 10,000 | 两轮为 20.9–22.6 / 23.4–24.8 ms | 两轮为 8.8–9.6 / 11.4–11.8 ms | 两轮方向一致，P50 约下降 54%–61% |
| 50,000 | 98.4 / 106.8 ms | 46.7 / 50.7 ms | 单轮对照，P50 与 P95 均约下降 53% |

测量环境为 Windows 11 build `10.0.26300`、Intel Core i7-13650HX、NTFS 临时目录。结果只代表该主机和这类平铺目录，尚未测量峰值内存，也不代表网络盘、深层目录或其他硬件。复跑命令如下：

```powershell
$env:OPENO1_BENCH_ENTRIES = '10000'
$env:OPENO1_BENCH_SAMPLES = '30'
cargo run --offline --release -p openo1-tools --example list_dir_bench
$env:OPENO1_BENCH_ENTRIES = '50000'
$env:OPENO1_BENCH_SAMPLES = '30'
cargo run --offline --release -p openo1-tools --example list_dir_bench
Remove-Item Env:\OPENO1_BENCH_ENTRIES,Env:\OPENO1_BENCH_SAMPLES
```

这组结果与跳过每个文件项的完整路径分配相符。现在复跑命令会同时经过分块筛选。要单独衡量筛选收益，需用相同输入对照分块前后的实现。

### Memory recall 的单类型 JOIN 对照

`crates/storage/examples/memory_recall_bench.rs` 生成全部活跃且同层的记忆记录，可以调节命中密度和返回上限。每个独立进程建库后预热 2 次，再按交错顺序采集 100 次样本；计时使用 Cargo release 构建，表中为热缓存下单进程 P50/P95，单位为 ms。建库时间不计入查询延迟，冷缓存结果、峰值内存与跨机器表现未测；100,000 条记录的建库耗时约 91–107 秒。计时前逐项比较生产路径、批量 hydrate 参考路径和 JOIN 参考 SQL 的完整 `RecallHit` 序列。存储单元测试还覆盖 FTS 残留的失效记录、scope/layer 过滤、预先命中集合及结果顺序。

测量环境为 Windows 11 build `10.0.26300`、Intel Core i7-13650HX 和 NTFS 临时目录。命中密度约 10% 的结果如下。

| 记录数 | 返回上限 | 批量 hydrate 参考 | 生产 Memory-only JOIN | 默认实体类型 | 单连接逐条查询参考 |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 12 | 0.554 / 0.676 | 0.430 / 0.584 | 0.568 / 0.659 | 0.520 / 0.616 |
| 1,000 | 100 | 0.987 / 1.181 | 0.709 / 0.936 | 1.030 / 1.185 | 2.106 / 2.406 |
| 10,000 | 12 | 3.660 / 4.386 | 1.903 / 2.297 | 3.753 / 5.047 | 1.940 / 2.364 |
| 10,000 | 100 | 5.013 / 6.173 | 2.182 / 2.564 | 5.099 / 6.091 | 3.520 / 4.059 |
| 100,000 | 12 | 33.307 / 37.927 | 16.773 / 18.893 | 34.273 / 38.727 | 17.055 / 18.982 |
| 100,000 | 100 | 44.840 / 50.979 | 17.167 / 18.950 | 46.041 / 53.569 | 18.439 / 21.261 |

命中密度约 1% 的结果如下。

| 记录数 | 返回上限 | 批量 hydrate 参考 | 生产 Memory-only JOIN | 默认实体类型 | 单连接逐条查询参考 |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 10,000 | 12 | 2.223 / 3.066 | 0.466 / 0.700 | 2.263 / 2.794 | 0.560 / 0.877 |
| 10,000 | 100 | 3.609 / 4.518 | 0.791 / 1.011 | 3.697 / 4.362 | 2.222 / 2.935 |
| 100,000 | 12 | 19.897 / 22.842 | 2.458 / 3.037 | 20.253 / 22.580 | 2.634 / 3.118 |
| 100,000 | 100 | 31.028 / 33.834 | 2.865 / 3.336 | 30.906 / 35.502 | 4.374 / 5.310 |

直接 Memory 查询的 CTE 先按 BM25 排序并限制候选，再 JOIN 记忆记录。与已修正为 BM25 排序的批量 hydrate 参考相比，所有已测组合的 P50/P95 都更低。密集命中时 P50 改善约 22%–62%，稀疏命中时约 78%–91%。相对单连接逐条查询参考，密集命中下差距较小，稀疏命中且返回上限较大时改善更明显。默认实体类型路径仍使用按类型批量 hydrate，在只含记忆的样本中与批量参考接近。四类实体同时命中的合成负载见下文“混合实体类型 recall 基线”。逐条参考是在一个只读连接内顺序执行主键点查，不涉及多次异步或网络往返，不能据此推断远程数据库的 N+1 表现。

复跑命令如下：

```powershell
$env:OPENO1_BENCH_SAMPLES = '100'
$env:OPENO1_BENCH_MATCH_STRIDE = '10'
foreach ($records in '1000','10000','100000') {
  foreach ($limit in '12','100') {
    $env:OPENO1_BENCH_RECORDS = $records
    $env:OPENO1_BENCH_LIMIT = $limit
    cargo run --offline --release -p openo1-storage --example memory_recall_bench
  }
}
$env:OPENO1_BENCH_MATCH_STRIDE = '100'
$env:OPENO1_BENCH_RECORDS = '10000'
$env:OPENO1_BENCH_LIMIT = '12'
$env:OPENO1_BENCH_SAMPLES = '100'
cargo run --offline --release -p openo1-storage --example memory_recall_bench
$env:OPENO1_BENCH_LIMIT = '100'
cargo run --offline --release -p openo1-storage --example memory_recall_bench
$env:OPENO1_BENCH_RECORDS = '100000'
$env:OPENO1_BENCH_LIMIT = '12'
cargo run --offline --release -p openo1-storage --example memory_recall_bench
$env:OPENO1_BENCH_LIMIT = '100'
cargo run --offline --release -p openo1-storage --example memory_recall_bench
Remove-Item Env:\OPENO1_BENCH_RECORDS,Env:\OPENO1_BENCH_SAMPLES,Env:\OPENO1_BENCH_LIMIT,Env:\OPENO1_BENCH_MATCH_STRIDE
```

### Chat lineage 窗口选择

`crates/storage/examples/chat_window_bench.rs` 在 100,000 节点的单链上交错比较完整 spine 参考实现和有界窗口选择器，再独立测量存储层 `get_chat_nodes_window`。窗口大小为 30，每种方法各采集 30 次 release 样本，核对节点 ID、顺序和 lineage 总数。数据在 Windows 11 build `10.0.26300`、Intel Core i7-13650HX、NTFS 临时目录上采集，建库耗时不计入查询。下表的正式 API 只测存储层分页，不经过 HTTP 或 `ChatEngine` 的分支上下文缓存。

| 游标 | 完整 spine 参考 P50 / P95 | 有界选择器 P50 / P95 | 正式 API P50 / P95 |
| --- | ---: | ---: | ---: |
| tail | 137.322 / 169.842 ms | 102.836 / 122.046 ms | 96.685 / 117.252 ms |
| before | 130.986 / 162.925 ms | 106.811 / 124.005 ms | 99.990 / 122.876 ms |
| after | 131.918 / 164.516 ms | 104.182 / 125.670 ms | 95.703 / 116.848 ms |

有界选择器相对完整 spine 参考的 P50 在这三个游标下约低 19%–25%，P95 约低 24%–28%。这是单机合成深链场景，不代表普通短对话或高分叉会话。实现仍遍历 lineage 全部 `H` 个节点以精确保留总数和分页标志，但 Rust 侧只保留至多 `limit` 个 ID，并将窗口节点 hydrate 合并为一次 `IN (...)` 查询。

复跑命令如下：

```powershell
$env:OPENO1_BENCH_RECORDS = '100000'
$env:OPENO1_BENCH_SAMPLES = '30'
$env:OPENO1_BENCH_LIMIT = '30'
cargo run --offline --release -p openo1-storage --example chat_window_bench
Remove-Item Env:\OPENO1_BENCH_RECORDS,Env:\OPENO1_BENCH_SAMPLES,Env:\OPENO1_BENCH_LIMIT
```

### SQLite 项目记忆版本链删除

`crates/storage/src/sql/v3_project_memory_previous_version.sql` 在 `project_memories(previous_version_id)` 上创建部分索引 `idx_project_memories_previous_version`，只索引非空引用。删除项目时，`crates/storage/src/repo/projects.rs` 的 `delete_project` 在事务内先清理目标项目的 FTS 文档，再将本项目各版本的前驱引用置空，最后删除项目并级联清理版本。SQLite 仍须检查 `ON DELETE RESTRICT` 自引用，索引使其能按前驱 ID 查找引用方。`crates/storage/src/migrations.rs` 的迁移测试同时核对历史链内容、部分索引和 `EXPLAIN QUERY PLAN` 中的外键查找。

历史微测使用 SQLite 内存库，另一个项目保留 5,000 个版本。仅计时解除引用的 `UPDATE` 和触发删除的 `DELETE`。下表记录该次对照值，没有足够的分布数据标注 P50 或 P95。

| 目标项目版本数 | 无索引 | 有索引 |
| ---: | ---: | ---: |
| 250 | 139.51 ms | 0.88 ms |
| 1,000 | 502.39 ms | 5.24 ms |

这组结果未计入 FTS 清理、真实文件库的写入与提交、锁等待及新增索引的日常维护成本。复核时固定两项目的记录和外键配置，只改变该索引是否存在。分别记录上述两条语句和完整 `delete_project` 事务的耗时，并确认其他项目的版本链保持原样。

### FTS 分词分配与延迟

`crates/storage/examples/fts_tokenizer_bench.rs` 测量 `normalize_for_fts_index` 与 Strict AND / Relaxed OR 查询编译。它按样本统计分配次数、分配字节和耗时。以下为约 131 KiB 输入的归一化结果。最终实现每种输入采集 30 次 release 样本，每次计时前预热 3 次。各版本在同一台 Windows 11 / Intel Core i7-13650HX 主机上分进程运行，存在系统调度与缓存噪声。表中的“前一实现”是本轮惰性代码标识符分词前的实测结果，不等同于初始旧实现。最终结果在更新文档前再次复跑，表中 P50/P95 为最新一轮 30 样本结果。

| 输入 | 前一实现 P50 | 最终实现 P50 / P95 | 前一实现分配次数 / 字节 | 最终实现分配次数 / 字节 |
| --- | ---: | ---: | ---: | ---: |
| 纯 CJK，131,076 B | 0.250 ms | 0.2475 / 0.2612 ms | 3 / 786,648 B | 3 / 786,552 B |
| 纯代码，131,100 B | 4.065 ms | 0.6749 / 0.8299 ms | 44,174 / 3,225,912 B | 14 / 1,048,536 B |
| 中英混合，131,120 B | 2.970 ms | 0.6349 / 0.7976 ms | 23,854 / 2,524,782 B | 14 / 1,048,576 B |

CJK bigram 和代码标识符拆分词现在都通过原文借用切片处理，避免逐词创建 `String`。前一实现与最终实现分进程运行，且纯代码与混合文本前一实现数据来自本轮中间代码状态。应将结果视为本机、该输入下的方向性对照。上表只列归一化结果，不包含 SQLite FTS 查询、索引写入、查询编译或 recall。分配字节含输出与基准采样期间的分配，不能直接等同于峰值内存。

复跑命令如下：

```powershell
$env:OPENO1_FTS_BENCH_SAMPLES = '30'
cargo run --offline --release -p openo1-storage --example fts_tokenizer_bench
Remove-Item Env:\OPENO1_FTS_BENCH_SAMPLES
```

### EventBus 单操作基线

`crates/runtime/examples/event_bus_bench.rs` 默认在容量为 8,192 的 ring 上测量发布、订阅和回放。下表为历史 release 单操作基线。普通临时发布每个 writer 采集 1,000 个样本，回放每组 100 个样本，持久化发布每组 200 个样本。回放使用返回独立事件的 `replay_since`，没有 SSE 编码和网络传输。

| 场景 | P50 | P95 | P99 |
| --- | ---: | ---: | ---: |
| 16 KiB ephemeral publish，单 writer | 4.1 µs | 16.5 µs | 20.4 µs |
| 16 KiB ephemeral publish，4 writers | 7.1 µs | 37.1 µs | 76.5 µs |
| 16 KiB replay，512 条无过滤事件 | 1.606 ms | 2.220 ms | 2.327 ms |
| 16 KiB replay，512 条中约 1/16 scope 命中 | 19.5 µs | 28.1 µs | 33.3 µs |
| 单 writer publish 与 4 个 replay 线程竞争 | 2.3 µs | 6.1 µs | 15.4 µs |

示例的 `--delivery` 模式另用容量 512 的 ring、8 个读者及 64 B 和 16 KiB 两种正文。每种尺寸交替执行 100 轮，计时范围为读取每人 16 条实时事件或开流并回放每人 128 条事件。它比较同一实现中的 `recv` / `recv_shared` 和 `open_stream_with_epoch` / `open_shared_stream_with_epoch`，排除了发布、HTTP 编码与套接字传输。下面两条命令分别对应单操作基线和消费接口对照。

```powershell
cargo run --offline --release -p openo1-runtime --example event_bus_bench
cargo run --offline --release -p openo1-runtime --example event_bus_bench -- --delivery
```

### SSE 共享事件与按需编码对照

`crates/runtime/src/event_bus.rs` 让实时订阅和 ring 回放共享 `Arc<DaemonEventEnvelope>`。跨启动读取的 SQLite 历史前缀仍先生成独立对象。`crates/daemon/src/sse.rs` 让每个连接的 256 槽待发送队列保存共享引用，在读取 HTTP 响应体时才用 `serde_json::to_writer` 把一帧写入字节缓冲区。旧路径提前生成 JSON 字符串并排队已编码的事件。每个连接仍需编码，未消费的回放和等待发送的事件也可能延长正文存活期。

历史对照用单线程 Tokio 执行器直接调用 `events_sse_handler`，预填 512 条消息增量，ring 容量 512，8 个订阅者。实时组从发布计到所有订阅者读完，回放组从打开带游标的流计到全部读完，逐帧核对序号与事件类型。每种实现独立运行六轮 release，取每轮整批 P95 的中位数。该实验包含 SSE 编码，不包含套接字、真实客户端或绘制。上面的 `--delivery` 命令只覆盖其中的 EventBus 消费部分，不能直接复现下表。

| 每个订阅者收到的负载 | 每轮样本数 | 旧路径 | 共享事件并按需编码 |
| --- | ---: | ---: | ---: |
| 实时 16 × 64 B | 200 | 182 µs | 93 µs |
| 实时 16 × 16 KiB | 100 | 2.22 ms | 0.687 ms |
| 回放 128 × 16 KiB | 35 | 20.86 ms | 5.29 ms |

慢读组每次发布 256 × 64 KiB，8 个订阅者暂停 120 ms 后全部读完。单独启用分配计数器时，暂停结束、尚未开始读取的额外在用堆内存从 269,268,736 B 降到 16,128 B。此数是相对预填后的净增量，不能用作进程峰值或累计分配量。关闭计数器后，每轮只取一次慢读样本，六轮总耗时的中位数从 **137 ms 增至 159 ms**，包含发布、暂停和排空。按需编码减少了等待期间的内存占用，恢复读取时仍有编码工作要完成。

### Rune 桌面离屏渲染对照

`apps/desktop/src/ui/stage.rs` 按有序节点 ID、翻页行和实时行生成虚拟行版本。`apps/desktop/src/ui/compress.rs` 使用大纲修订信息。普通历史行在 `apps/desktop/src/ui/message.rs` 按展示内容与偏好复用，编辑、悬停、异步图片等动态状态走即时构建。仍需遍历窗口中的 ID，不能把版本检查当作常量开销。

在 Windows x86_64、RTX 4060 Laptop GPU、DX12 上使用 debug + `perf` 进行离屏测量。固定 `chat-long`、240 个节点、1280 × 820、缩放 1、虚拟 60 Hz 和 `--openo1-paint=copy`。每个场景以旧、新、新、旧的顺序运行，每次排除首帧后采集 240 帧。表中每个值取同一实现两次运行各自 P50 的平均值。分配量为每帧 `ui_alloc_bytes`，View 为 `exclusive_ms.view`，整帧 CPU 工作为 `cpu_work_ms`。

| 场景 | 每帧分配，旧 → 新 | 分配变化 | View 耗时，旧 → 新 | 整帧 CPU 工作，旧 → 新 |
| --- | ---: | ---: | ---: | ---: |
| stream | 411,463 → 354,175 B | −13.9% | 4.002 → 3.204 ms | 32.04 → 31.14 ms |
| diff | 338,620 → 280,846 B | −17.1% | 3.735 → 2.922 ms | 30.15 → 30.07 ms |

两个场景的 View 耗时约降两成，整帧 CPU 工作变化较小。`scroll` 两个版本的每帧分配 P50 均为 30,128 B，CPU 工作 P50 在两对复核中的变化方向相反，滚动提速未得到证实。该实验使用合成文本和预览 Diff，没有真实 SSE、窗口呈现或跨屏 DPI 切换。虚拟 60 Hz 是输入条件，不能据此声称稳定达到 60 fps。

`apps/desktop/src/perf/workload.rs` 提供固定场景，`apps/desktop/src/perf/report.rs` 分批汇总。下面命令用于复跑同一负载。`check` 会重绘核对保留内容，`copy` 在调试构建中模拟发布版的复制路径。验证正确性时另跑 `check`，性能对照必须固定绘制模式和其他参数。

```powershell
foreach ($workload in 'stream','diff','scroll') {
  cargo run --locked -j 1 --manifest-path apps/desktop/Cargo.toml --features perf -- "--openo1-perf=$workload" --openo1-paint=copy --size 1280x820 --scale 1 --fps 60
}
```

### ArtifactStore 哈希与持久化路径基线

`crates/storage/examples/artifact_store_bench.rs` 分别测量内存中自实现 SHA-256、写入唯一内容的新 blob 路径，以及对已存在内容再次写入的去重路径。完整写入路径包含 SHA-256、staging 写入、flush、`sync_all` 与提交或去重检查。每个尺寸每项采集 10 次 release 样本；测试数据在计时外生成，唯一内容通过尾部样本编号区分。新 blob 与去重每次使用相同 payload，先后顺序固定，因而结果是这台主机的本地热缓存/文件系统方向性基线，不能拆分出 `sync_all` 的独立耗时，也不能外推到网络盘。

测量环境为 Windows 11 build `10.0.26300`、Intel Core i7-13650HX、`%TEMP%` 下的 NTFS。P50/P95 单位为 ms。

| 输入 | 内存 SHA-256 P50 / P95 | 新 blob P50 / P95 | 已有 blob 去重 P50 / P95 |
| ---: | ---: | ---: | ---: |
| 64 KiB | 0.177 / 0.190 | 1.328 / 1.648 | 1.028 / 1.375 |
| 1 MiB | 2.860 / 2.993 | 5.517 / 5.987 | 5.096 / 5.182 |
| 32 MiB | 95.564 / 97.473 | 126.446 / 132.562 | 123.222 / 131.608 |
| 64 MiB | 190.345 / 192.034 | 254.849 / 284.031 | 243.046 / 261.809 |

单独的内存哈希约为 335–353 MiB/s。64 MiB 的完整新写入路径 P50 约 255 ms，去重路径约 243 ms；这显示非哈希路径有显著成本，但本基准没有将数据写入、flush、`sync_all` 分项，也没有冷缓存或多并发上传测量。样本量为 10，适合筛查和复测，不代表跨设备性能承诺。当前不因该结果放宽 `sync_all` 或原子提交。

复跑命令如下：

```powershell
$env:OPENO1_ARTIFACT_BENCH_SAMPLES = '10'
cargo run --offline --release -p openo1-storage --example artifact_store_bench
Remove-Item Env:\OPENO1_ARTIFACT_BENCH_SAMPLES
```

### 工具批次滑动窗口并发基线

`crates/tools/examples/tool_batch_bench.rs` 通过生产 `ToolCallRuntime::execute_batch` 调用合成只读 handler，验证当前 32 个在途任务上限下的批次完成时间、吞吐与观测到的 handler 并发。每种负载先预热一次，再交错执行规模为 1、8、32、128、512 的批次，各 30 次 release 样本。`yield` 负载仅让出 Tokio 任务；`sleep_2ms` 负载调用 Tokio 计时器。计时从提交整批到结果按序返回，包含真实 runtime / orchestrator / 锁调度成本。

测量环境为 Windows 11 build `10.0.26300`、Intel Core i7-13650HX。结果如下，耗时单位 ms。

| 负载 | 批次 | P50 / P95 | 观测最大 handler 并发 | P50 完成吞吐 |
| --- | ---: | ---: | ---: | ---: |
| yield | 1 | 0.271 / 0.371 | 1 | 3,687 calls/s |
| yield | 8 | 1.346 / 1.561 | 4 | 5,945 calls/s |
| yield | 32 | 6.410 / 7.319 | 14 | 4,992 calls/s |
| yield | 128 | 26.903 / 29.531 | 17 | 4,758 calls/s |
| yield | 512 | 94.650 / 109.465 | 18 | 5,409 calls/s |
| sleep 2 ms | 1 | 15.316 / 16.033 | 1 | 65 calls/s |
| sleep 2 ms | 8 | 15.461 / 15.945 | 8 | 517 calls/s |
| sleep 2 ms | 32 | 15.518 / 16.039 | 32 | 2,062 calls/s |
| sleep 2 ms | 128 | 61.724 / 62.909 | 32 | 2,074 calls/s |
| sleep 2 ms | 512 | 248.396 / 250.261 | 32 | 2,061 calls/s |

`yield` 场景下 handler 没有触及 32 的上限，表明该类极短任务受调度开销与机器并行度影响；`sleep_2ms` 下达到 32，批次时间随 32 个调用一组近似线性增长。Windows 计时器粒度使标称 2 ms sleep 的单调用 P50 约为 15 ms，因此该负载不代表网络工具的延迟，也不能把 2 ms 作为其服务耗时。这个合成结果未覆盖审批等待、不同资源域竞争、取消、panic、文件与网络 I/O；暂不据此更改并发上限。

复跑命令如下：

```powershell
$env:OPENO1_TOOL_BATCH_BENCH_SAMPLES = '30'
cargo run --offline --release -p openo1-tools --example tool_batch_bench
Remove-Item Env:\OPENO1_TOOL_BATCH_BENCH_SAMPLES
```

### 混合实体类型 recall 基线

`crates/storage/examples/mixed_recall_bench.rs` 在同一 FTS 表中构造 `Memory`、`ChatNode`、`ProjectMemory` 和 `ThinkingEntry` 四类活跃实体，并让每类按相同 stride 命中同一个严格 AND 查询。数据通过单个 SQLite 写事务建立，计时只覆盖正式 `MemoryRepo::recall` 读取路径；每组先预热 2 次，再采集 30 次 release 样本。每个实体类型的匹配密度相同，`limit` 是四类合计返回上限。该基准用于观察当前按实体类型批量 hydrate 的真实混合负载，不包含旧实现对照。

测量环境为 Windows 11 build `10.0.26300`、Intel Core i7-13650HX、NTFS 临时目录。结果如下，耗时单位 ms。

| 每类记录数 | 匹配 stride | 返回上限 | P50 / P95 | 备注 |
| ---: | ---: | ---: | ---: | --- |
| 1,000 | 10 | 100 | 1.185 / 1.296 | 密集命中，四类合计最多 100 条 |
| 10,000 | 10 | 100 | 6.686 / 8.094 | 密集命中，候选表规模增长 |
| 100,000 | 10 | 100 | 53.515 / 64.859 | 密集命中，四类合计最多 100 条 |
| 10,000 | 100 | 12 | 0.758 / 0.835 | 稀疏命中，小窗口 |
| 100,000 | 100 | 12 | 6.993 / 7.803 | 稀疏命中，小窗口 |

当前实现随 FTS 候选扫描和实体类型分组 hydrate 共同增长。该数据不能单独证明多表 JOIN 会更快，也没有测量大量失效候选、scope/layer 过滤或不同类别命中比例。后续对照应保持同一候选顺序、失效项计数和结果上限，再比较分类型批量方案与带候选 CTE 的多表 JOIN。

复跑命令如下：

```powershell
$env:OPENO1_MIXED_RECALL_RECORDS = '100000'
$env:OPENO1_MIXED_RECALL_SAMPLES = '30'
$env:OPENO1_MIXED_RECALL_LIMIT = '100'
$env:OPENO1_MIXED_RECALL_MATCH_STRIDE = '10'
cargo run --offline --release -p openo1-storage --example mixed_recall_bench
Remove-Item Env:\OPENO1_MIXED_RECALL_RECORDS,Env:\OPENO1_MIXED_RECALL_SAMPLES,Env:\OPENO1_MIXED_RECALL_LIMIT,Env:\OPENO1_MIXED_RECALL_MATCH_STRIDE
```

## 使用规则

1. 先建立代表性输入和基线，再改实现。
2. 每项至少记录 p50、p95、吞吐量或分配量，并区分冷缓存与热缓存。
3. 优化必须保留现有协议、排序、隔离、去重、恢复和安全不变量。
4. 单项收益没有在目标场景中复现前，不要把“复杂度更低”写成用户体验已改善。

## 候选问题

### 1. Memory recall 混合实体类型的候选 hydrate

- **位置**：`crates/storage/src/repo/memory.rs` 的 `run_fts_search`、`run_fts_search_batch` 和 `hydrate_recall_hits_batch`。
- **现象（部分优化）**：显式仅请求 `Memory` 时，FTS 候选与活跃记忆在单条查询中 JOIN；混合类型请求仍先读候选，再按命中实体类型各做一次批量 hydrate。旧的逐条 hydrate 已不在生产路径。
- **待测问题**：混合 `Memory`、`ChatNode`、`ProjectMemory`、`ThinkingEntry` 且每类都有命中时，分类型批量查询的延迟、分配和 SQLite 计划如何变化；若改成多表 JOIN，能否在保留失效候选计数和全局 BM25 顺序的同时带来稳定收益。
- **基准场景**：1k、10k、100k 条索引；limit 12、50、100；严格 AND 命中、OR fallback、重复候选和大量失效候选各一组。
- **指标**：总延迟 p50/p95、SQLite statement 次数、每类 hydrate 次数、返回命中数、分配字节数。
- **当前实现与探索方向**：单类 Memory JOIN 已按 `seen` 状态和原候选上限处理失效项；混合路径按实体类型批量查询并恢复候选顺序。后续可以比较带候选 CTE 的多表 JOIN 与当前批量方案，只有在混合命中基准和失效候选测试都通过后才替换。
- **不变量**：`seen` 去重、scope/layer 过滤必须在返回前保持；结果顺序和 BM25 排序不能静默改变；Chat recall 不能跨入 Work-only ProjectMemory。

### 2. Chat 历史分页与分支上下文缓存

**历史分页**　`crates/storage/src/repo/chats.rs` 的 `get_chat_nodes_window` 对每次读取都扫描可见祖先链，精确计算 `total_in_lineage` 和翻页标志。上方 100k 深链对照测到了选择器的收益。还需比较深度 100、1k、10k、100k 的单链和高分叉树，窗口大小取 30 和 200，区分尾页、向前和向后翻页。记录递归行数、窗口详情读取耗时、查询计划和内存。保持可见性、当前分支、同深度顺序、互斥游标和精确总数。

**生成与汇报**　`crates/runtime/src/chat_engine/branch_context.rs` 按 `(chat_id, branch_id)` 保留最多 256 个上下文槽。满时按最近触碰时间淘汰最旧项，槽位数量不限制单项字节数。新一轮只在缓存叶子等于本次用户节点或其父节点时取走上下文，同一用户节点不会重复追加。完成并成功写入助手答复，且能取得上下文的唯一所有权时才回填。Work 汇报要求叶子匹配，只取提示词视图，可能触发压缩时使用私有副本。

**冷路径**　`crates/runtime/src/chat_engine.rs` 的 `rebuild_lineage_context` 从最新可见节点向前每页读至多 200 个节点，最多读 1,000 个，每页仍需遍历整条可见祖先链。它核对总数、叶子、跨页父子关系和撤销边界，发现不一致时返回 `chat_branch_changed`。编辑、分叉、撤销、撤销恢复和删除会使该 Chat 的缓存失效。迟到的回填只能写入已脱离索引的旧槽。

**待测**　固定相同分支和输入，分别测连续命中、重启后冷读、切换分支、失效后重建、超过 256 槽后回访和汇报跨压缩阈值。从准备上下文计至模型调用前，记录 P50/P95、命中率、分页次数、持有字节、上下文复制量和锁等待。先验证同一历史下的消息顺序、附件、压缩边界和 Zone 1 刷新，确认失败或取消产生的半成品不会进入下一轮。现有 `crates/runtime/src/chat_engine/branch_context/tests.rs` 和 `crates/runtime/src/chat_engine/branch_context/tests/reports.rs` 覆盖行为，尚无该缓存的延迟或内存收益数字。

### 3. 工具批次并发上限与容量选择

- **位置**：`crates/tools/src/parallel.rs:74-115`
- **现象（已缓解）**：批次执行使用最多 32 个在途 Tokio 任务的滑动窗口，避免将整个批次一次性 spawn。资源域锁仍在更下层限制实际资源，panic fallback 保留结果槽位。
- **待测问题**：32 的并发上限在短内存工具、CPU 工具、I/O 工具和混合批次中的完成延迟、排队与内存开销如何，是否需要按工具类别采用不同上限。
- **基准场景**：批次 1、8、32、128、512；短内存工具、网络工具、混合工具；取消发生在 spawn 前后。
- **指标**：批次完成 p50/p95、活跃 Tokio 任务数、峰值内存、取消响应时间、锁等待时间。
- **当前实现**：采用 32 个在途任务的滑动窗口，完成一个再提交下一个。后续仍可根据基准调节上限，不能把 32 视为所有设备的最优值。
- **不变量**：返回顺序严格按原始 `call_idx`；审批先于锁的现有语义不变；失败和 panic fallback 必须仍有结果槽位。

### 4. FTS 代码标识符与查询编译的剩余分配

- **位置**：`crates/storage/src/fts.rs:76-300`
- **现状**　分词器用 `char_indices` 扫描，CJK bigram 和代码标识符拆分词均借用原文切片。约 131 KiB 的纯代码与混合样本归一化时都只观测到 14 次分配，仍需单独核查短查询的表达式构建成本。
- **待测问题**：代码标识符的 `full` 与拆分词、以及 Strict AND / Relaxed OR 的引号和表达式构造，对常见高频查询的成本占比如何。
- **基准场景**：中文段落、英文代码、snake/camel 混合、表情和非 ASCII 数字；输入长度 64、1k、16k、128k。
- **指标**：归一化与查询编译耗时、分配次数/字节、生成表达式长度、FTS 查询总耗时。
- **当前实现**：CJK bigram 不再单独分配 `String`。后续只考虑减少代码标识符和表达式分配，并须由代表性基准证明收益；不要改变搜索词展开与 FTS 查询语义。
- **不变量**：索引时和查询时必须使用相同归一化规则；CJK bigram、单字符词、代码复合词和 FTS 转义语义不能改变。

### 5. EventBus 发布争用与 SSE 慢读恢复

**现状**　SSE 已使用共享订阅和回放接口。兼容接口仍可返回独立事件，发布者返回值也会在状态锁外复制。六轮对照同时改变了共享方式和编码时机，无法单独归因于 `Arc`。先用 `--delivery` 比较接口开销，再用相同负载比较响应体与真实本机连接。

**待测**　优先复核暂停后排空变慢的问题。保持 8 个订阅者、256 × 64 KiB 和 120 ms 暂停，分别记录暂停结束到首帧、首帧到排空、其他正常读者 P95、进程峰值和在用堆内存。再调整读者数量到 1、8、32，混合多写者、不同作用域、回放与持久事件。拆分状态锁、持久事件串行等待、SQLite 写入、编码和网络耗时，统计吞吐及 lag、resync 次数。

**存储边界**　`crates/runtime/src/event_bus.rs` 的持久发布经 `append_event_then` 进入 SQLite 单写线程。取得队列槽位并提交任务后，等待方断开也由写线程完成事务和发布。提交成功才广播原事件，插入或提交失败则广播全局 `resync_required`，旧游标跨过该缺口时也要重取快照。业务状态可能已经写入，客户端不能据此重发写操作。关停时 `runtime/src/lifecycle.rs` 停止接纳、请求取消、等待已有任务与完成回调释放许可，再关闭存储。`storage/src/db.rs` 拒绝落在关闭指令之后的任务。

**回放边界**　先订阅再取快照，实时部分跳过已覆盖前缀。启动时记录实例曾经运行过，即便上次只有临时事件，下次收到缺少 `epoch` 的正游标也要求恢复。显式 0 仍可请求可用历史。无游标的首次订阅从当前流头开始。广播落后、回放不足或命中本作用域的思考增量缺口时重取快照。思考原文只交给在线读者。SQLite 的事件范围查询拆成独立的 `MIN(seq)` 和 `MAX(seq)` 标量子查询，仍要在真实历史库副本上检查查询计划与耗时。

**审批与恢复**　桌面端按请求编号和队列代次核对审批列表。读取期间分开记录 Work 和直属 Chat 的终态，合计最多 128 个 ID，每个最多 512 字节。结果仍含已结束作用域的审批，或记录超限时，重新读取。无关终态不打断当前读取。

Chat 树在同一次读锁下取得 `streaming_turn_id` 和 `streaming_turn_start_seq`。序号取自本轮 `TurnStarted` 广播回执，只在同一事件流实例内有效。发布在途或持久写入失败时只返回 ID，序号为 `null`。回合终止和后台 Work 汇报时两个字段均为 `null`。恢复时结合快照和流游标核对回合，不能用全局最新序号补空值。

**验证顺序**　先对照 `runtime/src/event_bus/persistence_tests.rs` 的排队前取消、入队后取消、提交失败、插入未生效和关闭时序，再测量。把成功提交、失败恢复和客户端取消分组，分别记录队列等待、事务、回调与恢复耗时。另测多端同时答复、取消与断线。此前 EventBus 基线和桌面 run6 的 24 项结果均早于本轮审批与恢复改动。

### 6. Artifact 写入的自实现 SHA-256、写盘与 `sync_all`

- **位置**：`crates/storage/src/artifacts.rs:95-166`、`crates/storage/src/sha256.rs:20-172`
- **现象**：`put_reader` 在 64 KiB 循环中同时更新自实现 SHA-256 和 staging 文件，随后 `flush`、`sync_all`，再进行原子替换。总耗时可能由哈希、文件系统 flush 或强制落盘主导。
- **待测问题**：不同文件大小和存储介质下，哈希计算、复制、`sync_all` 与重复内容去重检查的占比如何，是否影响上传尾延迟。
- **基准场景**：64 KiB、1 MiB、32 MiB、64 MiB；本地 SSD、网络盘（若支持）；新文件与已存在的重复文件。
- **指标**：端到端延迟、哈希吞吐量、写入吞吐量、`sync_all` 单独耗时、CPU 占用、重复上传命中率。
- **可探索方向**：对比平台加速哈希实现、不同 buffer 大小和可配置 durability 策略。任何放宽持久性都必须单独作出数据安全决策。
- **不变量**：SHA-256 内容寻址、原子提交、崩溃后 staging 清理、重复内容不覆盖已有 blob、64 MiB 上传上限均保持。

### 7. 目录分页仍须付出精确计数的成本

`crates/tools/src/handlers/list_dir.rs` 的 `collect_entries` 把离页尾尚缺的行数记为 K。同级候选积到 2K 时用 `select_nth_unstable` 留下最靠前的 K 项，其余子树由 `count_entries` 只计数。无须递归的目录还可跳过页首之前的排序。只为确需递归的目录项保存路径。内存随各层候选数和名称长度变化，靠后的页仍可能接近整个目录的宽度。返回 1 项也要读完指定深度。

**候选项压缩的两次历史测量**　短文件名最多内联 21 字节，长名使用 `Box<str>`，可递归目录另存原始路径。`list_dir_bench` 在 10 万个平铺文件、深度 1、偏移 50,001、每页 50 项下，按完整返回内容和成功状态核对结果。两次 release 运行各预热 2 次、计时 30 次，再单独测 1 次分配。

| 候选项 | 在用堆内存净增峰值 | P50 | P95 |
| --- | ---: | ---: | ---: |
| 压缩前 | 12,086,636 B | 49.446 ms | 51.869 ms |
| 压缩后 | 4,196,109 B | 87.245 ms | 104.135 ms |

峰值按请求开始时的进程级 Rust 分配器在用字节计算，包含同时发生的 Tokio 分配，不能当作进程 RSS。第二次记录的峰值下降，延迟上升。两次运行的机器负载不同，也未在同一进程交替测量，无法将延迟变化归因于候选项压缩。

在 1 千、1 万、10 万个条目下分别取深度 2、4、8 和每页 1、50、500 项，比较首尾页、超出末页和多层宽目录。先与全量稳定排序结果逐项核对，再记录读取次数、候选峰值、排序耗时、首字节时间和峰值内存。保持从 1 开始的偏移、同显示名按枚举序、按目录排序后深度优先遍历、不跟随链接、权限检查及 `.git`、`target`、`node_modules` 不向下递归的规则。

### 8. SQLite 完整项目删除和索引维护成本

固定外键开启和相同版本链，在独立 NTFS 文件库中复核 250、1,000 个版本与另一项目 5,000 个版本的组合，再加入多分支链、不同 FTS 正文大小及其他项目的并发读取。对照前后分别测索引创建、版本追加、完整删除及事务提交的 P50/P95、写队列等待、WAL 增量和文件大小。检查外键、FTS 残留、其他项目内容和中途失败回滚。不得用关闭外键、跳过 FTS 清理或降低持久性来换取删除速度。

### 9. Rune 真实窗口的输入到呈现延迟

先把读取、应用和绘制分开。`apps/desktop/src/api/sse.rs` 增量扫描新字节，单行 JSON 借用原文，多行才拼接。单帧上限 8 MiB，队列按传输帧长度计 16 MiB，另有 4,096 项上限。`ui/adapter.rs` 最多跟踪 2 个读取线程，每次轮询处理至多 256 项。队列字节数没有计入解码后的对象、正在等待入队的帧和 UI 缓存。记录队列满时的取消唤醒、旧连接退出、恢复请求重试和新流首帧，另测进程内存。

此前的桌面测试与独立 run6 联调见[桌面审查记录](./FRONTEND_REVIEW.md)。run6 使用真实回环 HTTP/SSE、隔离库和无窗口 Rune，24 项结果只对应当次源码。它读取了 Diff，没有执行回滚写盘，也没有测真实窗口。窄窗布局测试可核对 1183 与 1184 点边界、缩放和抽屉中途反向切换，不能替代物理输入。

先固定构建模式、场景、绘制模式和尺寸，使用 `--openo1-frames` 分析流式更新、滚动和 Diff 的慢帧。按 View、文本、布局、绘制、CPU 编码和 GPU 分开记录，核对每项有效样本数。再在 Windows 真实窗口中接入守护进程，以相同事件序列复核中英文混排、长历史、滚动中收流、窄窗抽屉和混合 DPI 切换。记录输入与 SSE 到呈现的延迟、帧预算超限比例、队列积压和峰值内存。优化必须保留稳定行身份、同 ID 等长内容更新、分支切换、滚动锚点和减少动效偏好。离屏结果只作定位依据。

### 10. 大型工作区扫描与原文件归档

`crates/heraclitus/src/boost/workspace_lease/snapshot.rs` 对两份有序指纹表做单次归并。已知两份表各有 N、M 个条目时，遍历比较次数为 O(N + M)。目录扫描、内容哈希、账本查询和文件写入另计。`reconcile_snapshot_files` 每批最多处理 64 条差量，归档和 Git 读取放在状态锁外。Standard 通过回执序号和逐项比对拒绝过期扫描。常规文件按需经 `git cat-file --batch` 读取，特殊文件名使用 NUL 分隔的独立通道。旧 Git 无法读取时只保留可验证摘要。扫描差异一律只读。

Workflow 的 `prepare_snapshot_files` 只保留待接纳的变更，跨异步合并时可释放完整文件表。这里会暂存整组差量，不受上述 64 条批量限制。待报告和步骤接纳后，逐项比较原账本再写入。真实补丁和合并回执直接进账，不因这组扫描被丢弃而消失。应分别测量两条路径，特别是整个工作区都发生变化的峰值。

分别构造 1 千、1 万、10 万个条目，改变 0、1、64、65 项及全部条目。比较无 Git、有未提交修改、仓库子目录和大型二进制文件。记录扫描时间、锁占用、启动的 Git 进程数、归档字节、堆峰值和取消延迟。并发真实写入与净零写入都不能被扫描覆盖。现阶段不把复杂度变化折算成实测加速比。

### 11. 多执行者工作树与合并

**普通 Pro 的依赖调度**　`gates.rs` 先按分支 ID 建索引，用非递归拓扑检查拒绝未知依赖和环。`boost/engine/branches.rs` 只在前置报告接纳后释放后继。就绪分支按声明顺序出队，串行时也遵循依赖。同一执行轮可以派发多批，每批按真实消耗结算并保存检查点，全部完成后才进入独立验证。注册 Workflow 继续使用自身的执行图。

普通 Pro 的 9 条定向用例覆盖倒序长链、坏图、低预算串行、恢复、取消、预约结算、工作区漂移、单执行者合成恢复和调研回执归属。用 `cargo test --offline -p openo1-heraclitus --lib boost::engine::branches::tests` 复跑。Heraclitus 全量 148 项检查通过后，又调整了公开验证入口、连续恢复与续跑指导，末次修订待复跑。功能检查不代替性能测量。

分别测量倒序长链、宽层、菱形汇合与分散小图。固定节点数时改变边数，固定边数时改变并发上限和预算余量。单列图校验、就绪队列、前置摘要传递、节点更新与整份检查点序列化的耗时和字节量。长链尤其要观察累计写盘量，避免把图遍历的复杂度当成整轮执行成本。用相同输入核对已完成节点只复用一次、漂移后重新执行、预算不足时不合成，以及取消前置任务时后继从未派发。

恢复用例要覆盖连续两次中断。前置节点必须重跑时，依赖它的旧成果在下一次保存前一并标记失效。即使只重跑完前置节点就再次中断，下一次恢复也不能复用旧后继。显式续跑指导优先交给尚未完成的执行者。若本轮所有分支已经结束，重新核对已完成的成果，并保留明确取消的独立分支状态。单列恢复图校验、失效节点更新和重复读写检查点的成本。

**普通 Pro 的调研证据**　`boost/engine/merge.rs` 根据每次派发实际收到的回执和报告随附的证据，按报告 ID 保存来源。只有整组接纳后才写入 `SharedState.pro_report_sources`。`boost/verifiers.rs` 按本轮有效报告借用证据和回执，按 ID 排序核对，保留首次出现的回执顺序。未被重新提交的历史证据不会触发读盘，旧回执不能替代本次实际读取。旧检查点缺少来源记录时须重跑对应的调研节点。

设本轮报告、证据、回执及其引用共 K 条，历史记录共 H 条。查找本轮来源并建立有序索引的成本为 O(K log(H + K)) 次键比较，额外索引空间为 O(K)。回执去重用哈希集合，平均每个 ID 一次常数时间查找，字符串哈希和相等比较另计。此处不含筛选当前报告、读取文件、校验 Artifact、扫描工作区和序列化检查点。固定本轮报告规模，分别增加 H、重复引用率和单文件引文数，测量验证延迟、读取字节、索引峰值和磁盘检查点增量。多条引文指向同一文件时仍可能反复读取全文。

`crates/heraclitus/src/boost/workspace_lease.rs` 先归一化并排序 P 条写路径，再扫描祖先关系，排序成本为 O(P log P) 次比较。未列出具体写路径的执行者与其他写入者争用。Git 隔离树共享同批主工作区基线，各自有索引和文件。非 Git 重叠写入使用串行租约。`merge_gate/publish.rs` 用 64 KiB 缓冲区搬运文件，复核原件和替换内容，按实际写入结果逐项记账。合并成功时复用发布回执中的指纹。

**报告接纳**　`state/batch.rs` 对每组只核验一次已有目标的完整性，按本组记录建立借用索引，不复制整份历史。每个执行者只能交一份终态结果。证据、主张和阻塞项同 ID 时内容须一致。报告、判决和主张只能引用已提交或自身携带的证据。`boost/host_tools.rs` 按首次出现顺序补齐新证据 ID，越界评分返回可修正的错误。应同时测量大量重复引用、末项冲突和全部合法的长报告，记录索引分配、预检与提交复核的延迟。

**组内失败**　普通 Pro 的 `boost/engine/merge.rs` 与 Workflow 的 `workflow/runtime.rs` 在第一棵隔离树发布前检查整组，发布后按当前状态复核。Workflow 还提前核对阶段、依赖和推理树追加顺序，局部判决不能认证整条路线。达到循环上限可保留失败诊断。整组拒绝时不留下部分成功报告或成功步骤。磁盘上的写入按真实结果保留，部分发布进入人工审阅。普通执行轮单独取消未观察到直接写入的执行者时可保留其余成果。

**退出和取消**　`boost/supervisor.rs` 为每次派发生成独立作用域。两个 Work 的同名执行者各自接收控制、释放审批等待和清理能力资源。最后一个事件生产者退出时才发一次终态。异常退出按钩子已记录的消耗结算。分别观察首次轮询前取消、等待审批、正常结束、超时和异常退出，记录从请求取消到最后一份回执、终态与资源释放的耗时。终态和回执顺序要与预算、租约和最终账本一起核对。

测量 2、4、8 个执行者和只读对照组。区分准备、检出、三方合并、等待主工作区锁、发布与清理，记录临时磁盘峰值、进程堆峰值、主目录锁持有时间及 p95。覆盖同一文件不同行、同一行冲突、未跟踪文件、删除、二进制和取消。部分合并后保留实际回执，冲突建议不能进入文件账本。不要通过自动回滚或跳过最终复核缩短测量时间。

### 12. 检查点预检和恢复

`boost/engine/resume.rs` 在预检中解析一次完整状态，派发前复核检查点身份、摘要和工作区。Diff 与回滚只投影文件账本和审阅标记。绑定同一检查点的部分回滚可累积，重建原指纹时复用已扫描的文件表。比较长历史、小账本与短历史、大账本，分别记录磁盘读取量、解码分配、峰值在用内存、预检到首个模型请求的时间。保留检查点被替换、登记后再次编辑和已完成阶段产物失效的拒绝路径。

### 13. 多文件回滚的耗时和失败范围

`crates/runtime/src/work_manager.rs` 在回滚前独占该 Work 的操作槽。等到工作区锁后，后台任务负责执行文件操作并持有 Work 槽直至 SQLite 记账结束。调用方此时断开不代表文件操作已停止。`rollback_reviewed` 先核对原路径全集和冲突摘要，在目标目录暂存待恢复文件，分块验真并同步，写入前再检查。磁盘成功而 SQLite 记账失败时，按 [API 第 9.2 节](./API_V1.md#92-work-diff--cas-rollback)处理 `work_rollback_bookkeeping_failed`，不得自动重发。

在可丢弃的工作区比较 1、64、1,000 个目标，混合已恢复、删除、新增、同名外部编辑和大文件。分开测锁等待、冲突检查、暂存与同步、替换、最终指纹和记账提交。另测暂存期间已跳过的文件发生变化、写到中途失败、写完后指纹读取失败、连接中断与数据库失败。多文件替换不能假设全部成功或全部撤销。逐项比对实际磁盘、回执与 SQLite，记录无法确定写入范围的情况，留给负责人处理。

## 后续测量顺序

1. 已补混合实体类型 recall 基线，后续仍须覆盖大量失效候选、scope/layer 过滤和不同类型命中比例。工具批次已补合成滑动窗口基线，后续还须覆盖不同资源域、取消和失败路径。
2. 已补 ArtifactStore 端到端路径与哈希基线；后续若要定位瓶颈，再用不改变持久性语义的分阶段仪器化测量写入、flush 和 `sync_all`，并补冷缓存与并发负载。
3. 在同一进程、同一批文件上交替测量 `list_dir` 压缩前后的耗时，另测分配。覆盖递归目录、平铺目录、中文长文件名和目录密集的负载。
4. 拆分 SSE 暂停后排空变慢的成本，补真实连接下快慢读者并存和桌面到帧的测量。离屏与实机数据分表。
5. 分开验证 Chat 分支缓存命中、失效和多页重建。SQLite 在相同数据集上对照两条删除语句与完整项目删除事务，补索引写入成本。
6. 以同一批文件和工作图对照 Standard 快照、Pro 隔离合并与 Workflow 整组预检。单列取消、部分写入、续跑与回滚，核对真实回执后再比较时间。
7. 每项优化单独记录基准输入、环境、前后数据和未改变的不变量。没有代表性收益时保留简单实现。
