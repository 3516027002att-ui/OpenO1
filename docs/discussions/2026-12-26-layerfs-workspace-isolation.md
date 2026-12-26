# LayerFS 适合 OpenO1 的哪些工作区

2026 年 12 月 26 日 · 技术选型评估 · 待决策

**建议 Windows 桌面端优先复用 Git 工作树，普通文件夹使用独立文件副本。** 先让单个 Work 和跨 Work 的写入可隔离、可审阅、能从中断恢复。对于本来就在 Linux 或 WSL2 中构建、经常从同一份大工程派生许多可写分支的项目，再试点 LayerFS。当前[产品约定](../PRD.md)已加入目录来源复核，尚未引入新的隔离后端。

设想你正在编辑一个还没提交的文件，两个 Work 又同时在改它。其中一个通过 Shell 运行格式化工具，另一个改到一半被取消。你最关心的可能是，自己的修改还在吗？能不能只接纳第一个任务的成果？守护进程重启后，还能看清第二个任务写了什么吗？

LayerFS 可以降低创建私有文件分支的成本。要回答这几个问题，OpenO1 还得知道任务从哪一版文件开始、用户此后改过什么、哪些写入已经抵达主目录。这里讨论的是 Work 的文件版本。Chat 的个人记忆、项目记忆、Dream、模型上下文与工具回执仍各自遵循原来的权限和恢复规则。

## 现有实现能保护什么

| 场景 | 当前写入位置与边界 |
| --- | --- |
| 项目绑定 | [Work](../../crates/runtime/src/work_manager/workspace.rs#L74) 优先采用显式工作目录。`bound_local_dir` 指向用户目录，`managed_sandbox` 默认使用[项目级目录](../../crates/runtime/src/work_manager.rs#L655)，同一项目的 [Chat](../../crates/runtime/src/chat_engine.rs#L2338) 与 Work 可以共用它。`none` 项目没有显式指定目录时，内部临时目录不对模型开放，文件工具和 Shell 均关闭。 |
| Standard 与 Boost Solo | [单 Agent 循环](../../crates/heraclitus/src/boost/engine.rs#L1508) 在任务目录内运行。普通 Boost 每轮只派 [1 个专员](../../crates/heraclitus/src/boost/engine/branches.rs#L585)，单个写者也在主目录工作。 |
| Pro 与工作流 | [同一批租约](../../crates/heraclitus/src/boost/workspace_lease.rs#L943) 允许只读者共享目录，写入路径互不重叠时按路径加锁。争用写者在有 HEAD 的 Git 仓库里各用一棵临时工作树。非 Git 目录或尚无首次提交的仓库会串行执行这批任务。 |
| 不同 Work 同时操作同一项目 | 每次编排分别创建[租约管理器](../../crates/heraclitus/src/boost/engine.rs#L1643)。共享的[资源协调器](../../crates/tools/src/locks.rs#L805) 按工作目录和路径协调工具调用，两个独立 Work 仍可能在不同步骤读到彼此的修改。 |

现有工作树已处理一个很容易漏掉的细节。它[枚举 Git 跟踪文件和未被忽略的新文件](../../crates/heraclitus/src/boost/workspace_lease/merge_gate/tree.rs#L52)，再从磁盘[复制实际内容](../../crates/heraclitus/src/boost/workspace_lease/merge_gate/tree.rs#L231)。未提交编辑和工作区删除会保留。私有索引从 HEAD 初始化，因此用户暂存区与工作区之间的差别不会原样复现，被忽略的新文件也不会自动复制。

[补丁写入](../../crates/heraclitus/src/boost/workspace_lease.rs#L105)和[工作树发布](../../crates/heraclitus/src/boost/workspace_lease/merge_gate/publish.rs#L379)会记录实际写入前后的内容与摘要。只有写入链连续、恢复材料完整、当前内容通过核对的文件才有[回滚资格](../../crates/heraclitus/src/boost/workspace_lease.rs#L65)。普通 Shell 直接改主目录时，前后扫描可能同时看到编辑器的保存，因此[仅凭扫描发现的变化只供查看](../../crates/heraclitus/src/boost/workspace_lease/snapshot.rs#L137)。脏文件的原文也可能无法从 HEAD 找回。

[SQLite v8](../../crates/storage/src/sql/v8_work_workspace_origin.sql) 记录 Work 目录的来源。[续跑和回滚](../../crates/runtime/src/work_manager/workspace.rs#L120)会重新核对项目、目录和权限。原绑定失效时，不能用允许漂移或强制回滚代替授权。这能防止旧任务写错目录，但两个获准使用同一目录的 Work 仍会互相看到改动。

[现有检查点](../../crates/heraclitus/src/store.rs#L446)保存模型上下文、工作区指纹、工具回执和文件账本。[异常启动](../../crates/runtime/src/work_manager.rs#L544)会标记中断，用户请求续跑时再[核对现场](../../crates/heraclitus/src/boost/engine/resume.rs#L190)。[临时工作树](../../crates/heraclitus/src/boost/workspace_lease/merge_gate/tree.rs#L465)依赖正常释放时的清理。进程突然退出后，检查点不能单独重建尚未发布的文件。

## LayerFS 的收益与代价

本次核对 [v2.0.0 正式提交](https://github.com/Ephemeral-AI-Lab/layerfs/commit/1a8d46c24de70d217fa95e510c85beb2575ecfc6)。这是 [MIT 许可](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/LICENSE)的源码发布。[发布记录](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/release-notes/2.0.0/README.md?plain=1#L184-L218)列出了被豁免的检查，包括完整构建测试及 FUSE、容器运行时验证。上游[性能数据](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/README.md?plain=1#L157-L166)来自另一个提交 `c85cef5569`，每行只有 1 个样本。

LayerFS 把项目导入 Store 后，[派生分支只写入一条分支记录](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/architecture/flows/merge.md?plain=1#L57-L63)，多个分支可以共用已有的文件内容。文件接口能直接操作 Store，普通编译器、脚本与 Shell 则需要挂载工作区。项目越大、分支越多、各分支改动占比越小，越值得验证这种共享能省多少时间和磁盘。

接入时有几处会直接影响用户数据。

| 环节 | 已核对的上游行为 | 对 OpenO1 的影响 |
| --- | --- | --- |
| Windows | [官方 Windows 指南](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/install/windows-wsl2.md?plain=1#L5-L35)说明原生 Windows 构建和挂载驱动尚未提供。WSL2 通过 Linux FUSE 运行，指南验证的是[另一个提交](https://github.com/Ephemeral-AI-Lab/layerfs/commit/11ab049e0542651ce377cc9cb8031eb96976d863)的调试构建。 | Windows 原生 PowerShell、MSVC 和桌面工具不会自动迁入 Linux 环境。WSL2 可以从 Windows 路径导入，SQLite Store 仍需放在[支持的 Linux 文件系统](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/install/README.md?plain=1#L289)上。 |
| 导入 | [默认导入整棵目录树](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/architecture/engine/project-init/README.md?plain=1#L16-L18)，包括 `.git`、被忽略的文件、依赖、缓存与构建产物。 | 先从获准的文件清单生成输入目录，避免把本地凭据、无关历史或大体积缓存复制进可共享的分支。需要复用的依赖单独列明。 |
| 中断与断电 | [挂载层 overlay](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/architecture/engine/overlay/README.md?plain=1#L5)暂存未提交写入。主机模式的守护进程异常结束后，[下次挂载可能清掉这些改动](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/versioned/2.0.0/calls.md?plain=1#L1293-L1299)。SQLite 默认 WAL 加 `synchronous=NORMAL`，[未承诺断电持久性](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/versioned/2.0.0/limitations.md?plain=1#L44-L48)。 | 等待写入结束，将任务分支提交并核对成功，再把完整提交 ID 写入 Work 检查点。重要文件另留可恢复副本。结果未知时先查实际状态。 |
| 冲突 | [分支合并](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/architecture/flows/merge.md?plain=1#L60-L63)遇到未解冲突会拒绝发布，但 [`/.lww` 规则](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/architecture/core/compare-and-merge/merge.md?plain=1#L47-L77)可能优先采用修改时间较新的一方。 | 不能只看命令退出码。核对 `overwritten`、总数和完整变更。按时间选边的结果需要重新审阅，禁止自动强制覆盖。 |
| 导出 | [`project export`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/docs/versioned/2.0.0/calls.md?plain=1#L455-L471)只导出已提交快照，完整目录导出要求目标不存在或为空。 | LayerFS 中的 `main` 与用户正在编辑的目录各有自己的版本。导出到独立暂存目录后，仍要对比原始基线、任务结果与当前主目录，逐项核对发布权限。 |

还有一个 Rust 集成成本。OpenO1 的 [`libsqlite3-sys`](../../Cargo.lock#L844) 锁定在 `0.33.0`，LayerFS [锁定在 `0.38.2`](https://github.com/Ephemeral-AI-Lab/layerfs/blob/1a8d46c24de70d217fa95e510c85beb2575ecfc6/Cargo.lock#L1071-L1073)。这两个版本都声明 `links = "sqlite3"`，按 [Cargo 的原生库链接规则](https://doc.rust-lang.org/cargo/reference/resolver.html#links)，当前依赖组合无法直接放进同一个依赖图。这项判断来自锁文件和依赖声明，未做联合试编。若试点，可先让独立的 Linux 进程调用固定版本的 CLI，用结构化结果返回提交 ID 和变更。这样无需先改动 OpenO1 的数据库依赖。

## 候选设计，尚未实施

**先用 Windows 现有工具跑通私有工作目录。** 对需要隔离的单个 Work，创建一份独立的可写目录，让文件工具、Shell 和验证器看到同一份内容。已有提交的仓库复用 Git 工作树。普通文件夹或没有 HEAD 的仓库用实际副本，基线内容可按摘要去重。没有安装 Git 时，先用现有 Rust 代码[生成结构化 Diff](../../crates/heraclitus/src/boost/workspace_lease.rs#L437)，双侧都改过的文件留给用户审阅。现有[三方合并](../../crates/heraclitus/src/boost/workspace_lease/merge_gate/publish.rs#L251)与[差异归档](../../crates/heraclitus/src/boost/workspace_lease/merge_gate/publish.rs#L99)仍依赖 Git，不能直接假定这条路径兼容无 Git 的电脑。

本机 C、D 盘均为 NTFS，已安装 Git 2.53.0.windows.2。按当前工作树枚举规则，一次只读统计得到 345 个普通文件，共 6,191,711 字节，约 5.90 MiB。按现有实现，1 份共享基线加 2 个争用写者的副本，文件内容合计约 17.71 MiB。这是容量估算，未计文件系统元数据、构建输出和合并暂存，也没有测量耗时。

### Windows 上怎样减少复制

| 方案 | 适用条件与成本 | 建议 |
| --- | --- | --- |
| 独立文件副本 | 本机 NTFS [不支持块克隆](https://learn.microsoft.com/en-us/windows-server/storage/refs/refs-overview)。[硬链接](https://learn.microsoft.com/en-us/windows/win32/fileio/hard-links-and-junctions)共用同一文件，[补丁原位截断](../../crates/apply-patch/src/lib.rs#L456)就会改动原件。 | 只为需要隔离的写者复制，多个写者共用一份冻结基线。缩小清单前要确认完整构建输入，包括编译器只读的依赖。 |
| ReFS 块克隆与 Dev Drive | [块克隆要求同一 ReFS 卷](https://learn.microsoft.com/en-us/windows-server/storage/refs/block-cloning)。主项目可留在 NTFS，首次复制基线到 ReFS 后，任务副本才可共享块，修改时再分离。Windows 11 24H2 起，[Dev Drive 支持的复制操作](https://learn.microsoft.com/en-us/windows/dev-drive/#block-cloning-support)可利用块克隆。 | 适合已有此类卷的用户。[当前复制逻辑](../../crates/heraclitus/src/boost/workspace_lease/merge_gate/tree.rs#L137)逐块读写并计算摘要，需要单独适配，保留内容校验和普通复制回退。新建 Dev Drive 需要管理员权限和至少 50 GB 卷空间，避免作为安装前提。 |
| ProjFS | [可选组件](https://learn.microsoft.com/en-us/windows/win32/projfs/enabling-windows-projected-file-system)在本机未启用。需实现用户态提供程序，按[版本标识读取冻结内容](https://learn.microsoft.com/en-us/windows/win32/api/projectedfslib/nc-projectedfslib-prj_get_file_data_cb)，维护[本地改写与删除标记](https://learn.microsoft.com/en-us/windows/win32/projfs/cache-state)。直接按需读取活动主目录会混入用户后续编辑。 | 仅在大型项目中实际访问的文件很少时考虑。先验证[占位符](https://learn.microsoft.com/en-us/windows-hardware/drivers/ifs/placeholders)与[现有重解析点检查](../../crates/heraclitus/src/boost/workspace_lease.rs#L641)是否兼容。[发布前逐文件校验摘要](../../crates/heraclitus/src/boost/workspace_lease/merge_gate/tree.rs#L417)还可能抵消按需加载的收益。 |
| WinFsp | 需要单独部署驱动并实现挂载、文件锁、重命名及清理等 Windows 文件行为。 | 当前没有能抵消部署成本的实测收益，暂不作为桌面依赖。 |

### 发布与恢复

**让用户看清发布到了哪一步。** 创建私有目录时记录 Work ID、主目录、基线清单与私有目录身份。执行结束后先保存待发布的文件和摘要，核对当前权限、审批与主目录内容。能干净合并的修改沿用现有发布流程，冲突保留提案。多文件发布可能中途失败，逐文件记录成功回执，区分尚未发布、已经写入与结果未知。重启时根据日志、检查点和磁盘实际内容核对，不能凭上一次请求自动重发写入或清理未确认的目录。

[普通 Shell](../../crates/tools/src/handlers/shell.rs#L454)会以指定工作目录启动原生子进程。私有目录便于归属和撤销目录内的变更，无法限制进程访问其他绝对路径、网络、浏览器或桌面。对这些操作仍沿用原有权限与审批。执行过程中确认过的权限也不能自动扩展到主目录发布。

**最后再比较 Linux 后端。** 如果多分支复制已经显著拖慢真实任务，可以在同一 Linux 环境并排评估普通副本、OverlayFS 和 LayerFS。OverlayFS 适合只需要临时写层的任务，历史、合并与恢复仍要由 OpenO1 维护。若多个任务长期共用大基线，还需要查询历史和合并文件分支，LayerFS 更值得试验。

## 何时值得改变默认方案

以下是建议的验证条件，尚未在 OpenO1 中运行 LayerFS，也未做跨后端测速。

- **保护用户文件**　覆盖已暂存和未暂存的同一文件、未跟踪与忽略文件、非 Git 目录、空文件、二进制、中文路径、大小写冲突、硬链接和目录联接。让编辑器在执行与发布之间保存，核对用户修改、主索引和未授权路径均未被意外改变。
- **验证并行与撤销**　同时运行两个独立 Work，再运行同一批争用文件的 Pro 专员。分别通过补丁与 Shell 修改文件，撤销其中一个任务，确认另一个任务及用户的后续编辑仍在。对 `.lww` 选边、过期确认和发布冲突逐一验证审阅流程。
- **验证中断恢复**　在写入未提交、分支已提交但检查点未落盘、主目录部分发布、文件已写入但数据库未记账时分别中断。重启后核对每个文件的实际状态。进程退出测试和断电持久性需要分别给出证据。
- **比较完整任务成本**　固定输入文件清单、构建命令和并发量，分别测首次导入、重复建树、首次可用、编译、提交、合并、清理和恢复的中位数与 P95，同时记录峰值磁盘、内存和跨 Windows／WSL2 传输量。只有在文件保护和恢复条件全部通过，且真实多分支任务的端到端收益足以抵消部署与维护成本时，才建议扩大试点。
