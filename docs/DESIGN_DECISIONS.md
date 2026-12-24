# OpenO1 桌面前端设计决策（实现自由度记录）

**状态** 草案，随实现演进<br>
**日期** 2026-12-18<br>
**依据** [FRONTEND_SPEC](./FRONTEND_SPEC.md)、[PRD](./PRD.md) 第 3/7/8 章、[API_V1](./API_V1.md)、Rune `d1bc8097…` 实际公开 API、成熟 agent harness 前端惯例调研

本文件只记录**规格留给实现模型自行决定**的部分，以及为了不跑偏而主动对齐的成熟惯例。它不修改任何产品契约：凡是 [FRONTEND_SPEC](./FRONTEND_SPEC.md) 与 [API_V1](./API_V1.md) 写死的约束，本文件一律不得推翻；两者冲突时以规格与契约为准。

## 0. 边界：什么是硬的，什么是自由的

| 类别 | 内容 | 可否自由发挥 |
| --- | --- | --- |
| 硬约束 | API 端点/载荷、鉴权与发现、`seq` 游标与 `resync_required` 恢复、副作用与 `Idempotency-Key`、急停一键直达、非破坏性会话树语义、思考增量的可见性规则（常态收起可展开、不可重放需如实标注、不落日志、不拼装 Thinking Threads）、模块依赖方向（`app/`·`api/`·`features/` 不导入 Rune；`ui/` 不发 HTTP） | 否 |
| 硬约束 | 动效物理参数（胶囊 275–330ms·bounce 0.12–0.15、容器 305ms·bounce 0、撞击 400ms·bounce 0.30–0.34、弹层快壳慢芯 ≤200ms、柔焦 4px ≤220ms、按压 0.97、失败 7.5Hz 衰减抖动、等宽数字按位滚动、可中断、减少动态/降低透明度降级） | 否（参数），是（用在哪里） |
| 硬约束 | 三栏结构（左栏 / 中间主舞台 + 贴右缘压缩导航条 / 右栏）、珍珠白暖调、深炭文字、细分割线、低饱和虹彩 | 否（结构与基调），是（具体数值） |
| 自由项 | 具体色值、字号字阶、间距与圆角数值、控件尺寸、消息排版、组件样式、空/错/加载态、快捷键绑定、文案措辞、图标、插画式细节、动效的具体落点 | 是 |

## 1. 视觉系统

### 1.1 颜色（珍珠/暖白主题）

所有颜色用 `Color::oklch / oklcha / srgb_u8` 构造，主题以 `tok::theme(false)` 为基底覆盖公开字段。Windows 默认按 sRGB 混合，主题 alpha 需按 sRGB 调校，必要时 `App::srgb_blend(true)`。

| 角色 | 取值（目标） | 用途 |
| --- | --- | --- |
| `bg` | `oklch(0.985, 0.004, 85)` ≈ `#FBFAF7` | 窗口与主舞台底 |
| `sidebar_bg` | `oklch(0.972, 0.005, 85)` ≈ `#F6F4EF` | 左栏、右栏底 |
| `card` | `#FFFFFF`（极轻暖偏） | 消息卡、审批卡、Diff 文件块 |
| `text` | `#1E1F22`（深炭） | 正文 |
| `text_secondary` | `#4D5059` | 次级说明 |
| `text_tertiary` | `#5B5E66` | 时间戳、meta、占位 |
| `separator` | `rgba(30,31,34,0.10)`，0.5–1px | 发丝分割线 |
| `accent` | `#6E6FB5`（低饱和鸢尾） | 主操作、焦点环、选中态 |
| `accent_text` | `#50518D` | 强调文字（高对比度） |
| `accent_soft` | `accent` @ 0.12 | 选中胶囊底 |
| `diff_add` | 前景 `#1F7A4D` / 底 `#EAF6EF` | 新增行 |
| `diff_del` | 前景 `#B3261E` / 底 `#FCEDEC` | 删除行 |
| `warn` / `error` / `success` | `#815500` / `#B3261E` / `#14663D` | 状态 |
| `focus_ring` | `accent` @ 0.35，2px，外偏 1px | 键盘焦点 |

外观模式提供三档：`Soft`（`#FBFAF7` / `#F6F4EF`）、`Vivid`（`#FAF9FD` / `#EEEDF8`）、`White`（`#FFFFFF` / `#F7F7F7`），与 `apps/desktop/src/ui/tokens.rs` 严格一致。

虹彩只做**焦点级**点缀，色度 ≤ 0.05：`oklch` 色相在 275 / 200 / 330 之间缓动，用于活动分支指示、运行中 Work 阶段条、选中胶囊、急停态。**虹彩永远不是状态的唯一编码**——每个状态同时有文字或形状标记。

### 1.2 字体与数字

- 无衬线：Rune 内置 Inter（Regular/Medium/SemiBold）。
- 等宽：原生平台系统等宽（`TextStyle::mono()`）；代码、token、预算、计数一律等宽。
- 等宽数字对齐：`.features("'tnum' 1")`，所有会变化的数字（token、预算、耗时、计数）必须开启。
- 字阶：正文 13（`type_::BODY`）、meta 11、章节 15、标题 17；消息正文行高约 1.55，聊天文本最大行宽约 68ch。

### 1.3 间距、圆角、材质

- 间距基数 4pt：4 / 8 / 12 / 16 / 24 / 32。
- 圆角：SM 6、MD 10、LG 14、胶囊 999；大面板用 `continuous_corners()`。
- 阴影：极轻，仅浮层与卡片使用（`Shadow::core_animation`，alpha ≤ 0.18）。
- 材质：压缩导航条与浮层用 `backdrop_blur`（sigma 8–20）+ 暖白 tint；降低透明度时自动降级为不透明底色，不保留模糊。
- 分割线统一发丝，不用粗边框表达层级。

## 2. 布局与尺寸

| 区域 | 尺寸 | 行为 |
| --- | --- | --- |
| 窗口 | 默认 1280×820，最小 1040×680 | — |
| 左栏 | 260pt | 可折叠（`Ctrl+B`），折叠后保留 0 宽与快捷键 |
| 中间主舞台 | 弹性，最小 520pt | 唯一滚动主列 |
| 压缩导航条 | 44pt，贴主舞台右缘 | 可折叠；窗口 < 1180pt 自动收起为图标条；带 tooltip 与键盘跳转 |
| 右栏 | 360pt | 标签：Work / Diff / 审批；窗口 < 1100pt 变为抽屉 |

布局规则（防止 flex 塌陷，已按 Rune README 验证）：根节点 `.h_full()`；每一层中间列 `.min_h(0.0)`；滚动列 `.grow(1.0).min_h(0.0).scroll(..)`；侧栏定宽 + `.shrink()`，中间列 `min_w(0.0)`。

## 3. 组件与信息密度

- **消息**：不用气泡。用户消息为珍珠卡；助手消息为文档式正文（Markdown，代码块带语法高亮与语言标签）。节点 meta 行：本地智能日期时间（当日 `HH:MM` / 当年 `MM-DD HH:MM` / 跨年 `YYYY-MM-DD HH:MM`）· 模型名 · token 与缓存命中（等宽）。
- **节点操作**：hover 出现（复制 / 编辑 / 分叉 / 撤回 / 回应）；同时提供常驻 `⋯` 展开按钮确保触控与键盘无 hover 可达。
- **划词批注确认**：在助手消息中选中文本结束后不再直接塞入待发队列，而是显示确认条（加入批注 / 复制 / 取消），避免误伤常规复制。
- **分支可见性**：分叉后在节点上方显示“2 个分支 · 切换”胶囊，顶部提供会话分支树弹窗一键切换；不在原地替换消息。
- **撤回**：目标与后代节点标注为已隐藏，插入虚线分割线“N 条后续已隐藏 · 撤销”；嵌套撤回组非根项提示“由上层撤回组管理”，编辑与撤回提供“同时取消关联运行中 Work”开关。
- **工具调用**：历史与实时工具调用均渲染为可展开单行卡片（工具名 + 状态 + 输出行数 + 耗时），展开态本地记入 `expanded_tool_calls`，显示 `arguments_preview` / `output_preview`。
- **思考折叠条**：**条件渲染——该回合确实收到推理增量才出现，没有就完全不渲染**。有数据时**常态收起**（带 `.expanded()` 无障碍状态），展开区限高 260pt 可滚动，收折走 `ACCORDION_BLUR_CLEAR_S`（67ms）柔焦清空再收拢。数据不完整时标注“思考过程不完整”。外部导入的历史 `imported_reasoning` 指针以独立“历史思考归档”折叠卡按需懒加载，与实时 `recent_reasoning` 严格隔离。
- **外部导入附件（schema v5）**：`FileArtifact` 显示文件名、MIME、可读大小并支持系统保存对话框流式下载；`ExternalMediaPlaceholder` 显示可读大小与音频 `transcription` 转写文本；会话侧栏标记 `★`（标星）与 `⊘`（不写入记忆）。
- **Work 阶段条与纠偏**：高层阶段（中文化）+ 状态 + 预算（等宽滚动数字）+ `work.prompt` + 实时 `WorkerLifecycle` 列表（暂停/继续/停止/引导）+ 公开证据；提供“当前会话 / 项目全部 Work”范围切换以展示独立 L2 Work 与“新建 Work”表单。纠偏附件目前明确提示执行侧仅将 `artifact_id` 拼入引用文本，不自动读取文件内容。
- **Diff**：按文件分块（支持折叠与多选勾选）、+N/−M 统计、增删配色 + 符号；混入只读文件时提供“回滚其余合格文件”；行级带稳定 `.key()`、响应 `tokens::Display` 偏好，超 200 行默认折叠并支持一键展开。
- **审批卡**：展示具体动作（工具名、路径、摘要）+ 来源会话/Work 可读标题（隐藏裸露 ID）+ 四选一（批准 / 本会话批准 / 拒绝 / 中止）；顶部栏常驻待审批角标，面板内提供正常态“刷新”按钮。
- **附件与截图**：输入区上方胶囊（缩略图 / 文件名 / 大小 / X 移除）+ 底部 `+` 文件选择按钮（`native-file-dialog`）；截图菜单提供主屏、全虚拟桌面与指定区域（并明示 GDI 会包含当前屏幕可见窗口）。
- **记忆中心与模型池**：记忆中心支持层级/状态筛选、不闪现加载态、完整详情与来源锚点、召回空态/清空/点击跳转、新增/编辑/恢复历史版本、思考线编辑与合并、Dream 运行态禁用与配置编辑、项目记忆 CRUD；模型池支持创建 LLM/Search/Image 供应商、切换视觉/推理/工具/启用开关、测试中占位、选择器与参数化角色绑定表单。
- **浮层与提示**：`overlays` 为真 `.pin()` 浮层（不顶动三栏与输入区，空区域点击穿透），Toast 按类型 4s/6s/8s 自动消失并显示超出 4 条的计数提示。
- **空态/加载/错误/离线**：永不留白。出错后重试优先保留当前阅读窗口位置。

## 4. 交互与快捷键

| 键 | 行为 |
| --- | --- |
| `Enter` | 发送 |
| `Shift+Enter` | 换行（使用 Rune 默认多行语义，**不**开 `return_inserts_newline(true)`） |
| `Esc` | 优先关闭浮层/弹窗/查找栏/待确认选区，否则中断当前流式生成 |
| `Ctrl+F` | 会话内查找（限已加载的 node window，支持上/下跳转） |
| `Ctrl+B` / `Ctrl+\` | 折叠左栏 / 右栏 |
| `?` | 快捷键面板 |
| `Ctrl+Alt+S` | 全局截图（主窗口未聚焦可用；**避开 daemon 占用的 `Ctrl+Alt+Esc`**） |

非开发场景（无 `--scene`/`--perf`/`--headless`/`--tree` 参数）启用 `rune::single_instance("com.openo1.desktop")`，使 Windows 启动参数经 `App::on_open_args` 投递到已运行实例。流式期间允许继续输入：发送时先中断当前 turn 再发（无 chat 注入端点）。急停按钮独立于上述任何确认流程，一键直达。

## 5. 文案与标签

- 主标签用常规词：Chat / Sessions / Review / Approvals / Memory / Settings。
- 产品自造词作次级说明：Work → "Work · 运行"，Dream → "Dream · 记忆整合"，Mesh → "Mesh · 记忆关联"，Lease → "桌面控制权"。
- 不使用夸张或营销语气；错误文案给出原因与下一步；缺口能力显示"当前 API 未提供"而不是假界面。

## 6. 动效角色表

**参数是硬约束，落点是自由项。** 所有动效只在 `ui/motion.rs` 里声明，组件不得散落版本敏感参数。数值以 `openo1-fluid-motion` skill 的 Ground Truth 为准（已按其覆盖本表早期的近似值），Rune 的 `Spring::new(duration, bounce)` 与 WWDC23 参数化一致（ω₀ = 2π/duration，ζ = 1 − bounce）。

| 语义角色 | Rune 表达 | 用在哪 |
| --- | --- | --- |
| `IndicatorSpring` | `Spring::new(0.290, 0.12)` | 选中胶囊、指示条、压缩导航高亮、标签切换 |
| `ContainerSpring` | `Spring::new(0.300, 0.0)` | 面板展开收折、工具调用展开、Diff 文件块展开（零文字抖动） |
| `ImpactSpring` | `Spring::new(0.390, 0.32)` | 物理压叠：消息插入挤压、抽屉接管、卡片落位 |
| `PopoverShell` | 壳 `Spring::new(0.060, 0.0)`；子项 `.enter_delay(0.030 * i)`，总时长封顶 200ms；表面从 `scale(0.96)` 起 | 浮层、菜单、快捷键面板、分支树弹窗 |
| `PressScale` | `.press_scale(0.97)` | 所有可按压控件 |
| `FailureShake` | 冲激响应 k=2200 / c=18 / m=1 / v₀=−1200 → 7.32 Hz、ζ≈0.19、半周期衰减 0.54；用 `Sequence` + `Beat::translate` 合成，幅度 6pt 起衰减（幅度可调，频率与衰减是硬约束） | 发送失败、CAS 冲突、审批已处理、401 |
| `LocalSoftFocus` | `.blur(4.0).blur_motion(Curve::tween(0.220, Easing::EASE_OUT))` | 小面积文本/胶囊的状态切换 |
| `BlurSwap` | 出 130ms → 入延迟 +65ms → 入 150ms，`blur(4px)` | 状态文案替换、标签文字切换 |
| `AccordionBlurClear` | 纯文本折叠正文（思考过程 / 历史思考归档）收折前先 67ms 清模糊再收拢；含控件/表单/大段 Diff 的折叠面板改用临界阻尼 `ContainerSpring` 透明度过渡 | 折叠面板、思考过程 |
| `DigitRoll` | 按位滚动 + `'tnum' 1` | token、预算、耗时、计数 |

降级规则：减少动态 → 位移与模糊削减为 120ms 淡入淡出，抖动改为不透明度脉冲，状态变化仍可辨识；降低透明度 → 半透明面改不透明底色，去掉模糊与虹彩辉光。高负载（200–300ms 重过渡）时降低背景虹彩更新频率，保前景交互在 16.7ms（60Hz）/ 8.3ms（120Hz）内。

**硬性否决项**（出现即判不合格）：屏内位移用 `ease-in-out` 或速度阶跃 `ease-out`；容器/表单/侧栏折叠出现 >0.8% 过冲；弹层揭示 >220ms 或从 `scale(0)` 起；`blur` >8px、>220ms 或用于大面积布局容器；动态数字缺 `tabular-nums`；动效期间锁输入；安全关键动作（急停）等动画结束。

> **来源**：`openo1-fluid-motion` skill（`%USERPROFILE%/.agents/skills/openo1-fluid-motion/`）。内容与 PRD 引用的《参考视频丝滑动效物理学与苹果动效 Skill 调研》一致。

## 7. 无障碍

- 会话区 `role="log"`；状态变化用独立的 `role="status"` 区域**礼貌播报一次**（阶段变化、完成、错误），**绝不**把 token 流指向 live region。
- 停止按钮在流式期间常驻且键盘可达；发送后焦点留在输入区。
- 焦点环可见；文本对比度 ≥ 4.5:1；Diff 与状态不只靠颜色（配符号与文字）。
- `widgets::chip()` 使用 `role="button"` + `checked`；`widgets::tab_chip()` 使用 `role="tab"` 且仅用于 `role="tablist"` 内。
- 减少动态 / 降低透明度按第 6 节降级，状态语义不丢失。
- 思考折叠条与工具调用折叠条均带 `.expanded()` disclosure 语义；状态区域只播报状态与完成事件，**不播报推理 token 流**。

## 8. 性能与状态合并

- 消息列表用 `El::virtual_rows`，key 为稳定 node ID；overscan 约 2 个视口；流式期间 `virtual_rows_append_only()`；两端按 node window 分页加载更多。
- SSE 在非 UI 线程读取，按 `seq` 去重与排序；每帧合并批次上限固定（默认 256 条），有界事件队列（默认 4096）满时对网络读取施加背压，再按 `since_seq` 续接；**只有批次成功并入应用状态后才推进已应用游标**。
- 重活（Markdown 渲染、Diff 文件块）用 `memo` / `region` 缓存；派生数据（大纲、分支计数）用 `Selector`。
- 压缩导航条启用 `backdrop_blur(12.0)`（降低透明度时降级为不透明底色），高亮当前视口锚点消息，点击通过 `scroll_center_in` 平滑居中跳转。
- 滚动锚点用 `scroll_anchor` + `Tx::read_anchor`；切换会话时清空旧会话缓冲，旧事件不得写入新会话。

## 9. 明确不做（契约缺口，不做假数据）

`@` 文件提及、`/compact` 与上下文百分比、计划模式、Diff 行内评论（`annotations` 只能挂 chat 节点）、审批附言（无字段）、租约"接管"（无端点）、长会话完整导出、桌面偏好写入 Daemon（无已批准键注册表 → 留在本地偏好模型）、资料空间管理页、Generative UI、新建 Work 时的附件入口。

## 10. 与规格假设的偏差记录

| 规格/假设 | 该 revision 实际 | 处理 |
| --- | --- | --- |
| 优先使用 `App::on_drop_files` / `App::on_open_files` | `App::on_drop_files` 不存在；拖入是元素级 `El::on_drop_files`；`App::on_open_files` 仅 macOS/Linux；Windows 走 `App::on_open_args` | 用真实 API 实现，并回写修正规格该行 |
| 动效模块名 | `rune::motion` 不存在，实际是 `rune::tok::motion`；`SNAPPY` 在两处含义不同 | 统一走自有 `ui/motion` 配置，不直接引用歧义预设 |
| 数字滚动 / Diff / Markdown 位置 | 在 `rune-kit`，只依赖 `rune` 拿不到 | 增加官方 `rune-kit`（同 Git URL + 同 revision），主题用 `Kit::neutral`，不用 OpenCode 品牌主题 |
| 异步 runtime | Rune 无 tokio，`task::*` 为 std 线程 + 阻塞闭包 | 传输层用阻塞式 HTTP 客户端 + `rune::task`，结果经 `AppHandle::update` / `Queue` 回 UI，不引入第二套 runtime |
| 全局截图触发 | Rune 提供 `App::global_shortcut`（Windows `RegisterHotKey`） | 用它实现全局截图；本机截屏本身 Rune 不提供，在 `platform/` 用 Windows GDI 实现 |
| 主线程栈 | Rune 的 debug 帧管线在 Windows 默认 1 MiB 主线程栈上**栈溢出**（用不含 OpenO1 代码的最小 Rune 程序复现）；同时 winit 要求事件循环必须在主线程，不能靠"换线程"绕过 | `apps/desktop/build.rs` 用 `cargo::rustc-link-arg-bins=/STACK:268435456` 只给桌面包的可执行文件加大栈，后端 workspace 不受影响 |
| 虚拟列表前置条件 | `El::virtual_rows` 要求同一元素声明 `.growth(GrowthSpec)`，否则运行期 panic | 消息列表使用 `GrowthSpec::default()` + `.whole_rows()`；行用 `.arrives_whole()` / `.streaming(true)` |
| 中文分词 | 默认构建缺 ICU 中日文分词词典，运行时打印 `No segmentation model for complex script` | 打开 `rune` 的 `segmenter-dictionaries` feature |

## 11. 开工时待确认（已完成）

1. 动效 skill：实际位置 `%USERPROFILE%/.agents/skills/openo1-fluid-motion/`；已按其 Ground Truth 实现并回写第 6 节。
2. 后端 DTO：已按 `crates/storage`、`crates/protocol`、`crates/daemon` 实际代码镜像到 `apps/desktop/src/api/dto.rs`（不依赖后端 crate），差异见第 13 节。
3. `rune-kit`（同 URL + 同 revision，`features = ["markdown"]`）在 Windows + 5 项 patch 下编译通过。
4. 规格偏差已按第 10 节处理；`FRONTEND_SPEC.md` 第 5 节 `App::on_drop_files` 一行已同步回写为 `El::on_drop_files` + Windows `App::on_open_args`。

## 12. 契约变更记录

| 日期 | 变更 | 已同步文档 |
| --- | --- | --- |
| 2026-12-18 | 思考增量改为面向用户可见：常态收起、点击展开；保留"不可重放需如实标注、不落日志与持久化、不拼装 Thinking Threads、Host 内部 `ReasoningTree` 不暴露" | PRD §3.3、FRONTEND_SPEC §3 与 §4 表格、API_V1 §10.3 可见性说明 |

## 13. 后端契约与 `API_V1.md` 的差异（前端按代码实现）

镜像 DTO 时发现文档与 `crates/daemon` 实际行为不一致，前端一律以代码为准：

1. **可空字段 `null` 清除（已支持 merge-patch）**：守护进程 `crates/daemon/src/error.rs` 的 `ApiPatch` 对 `Content-Type: application/merge-patch+json` 允许显式 `null` 清除 `UpdateProject.workspace_path`、`UpdateChat.project_id` / `reasoning_effort` 与 `UpdateMemoryPatch.source_chat_id` / `source_node_range`；传统 `application/json` 仍忽略 `null`。桌面客户端 `client.rs::merge_patch_json` 已对齐该契约，并开放会话移出项目与记忆来源编辑清除入口。
2. **`CreateChat` 的 `title_locked` / `pinned` / `execution_tier` 是必填**（文档写成可选）；前端每次都显式发送。
3. **错误 `details` 缺省时字段被省略**（不是 `null`）；CAS/冲突 details 还带 `reason`，`approval_already_resolved` 带 `{approval_id, previous_decision}`。
4. **未文档化的错误码**：`work_not_running`(409)、`too_many_requests`(429)；resume 漂移 details 为 `{work_id, checkpoint_fingerprint, current_fingerprint}`。
5. **`GET /v1/events` 接受未文档化的 `limit` 查询参数**（前端未使用）。
6. **artifact 上传优先级**：`query.kind` 优先于 `X-Artifact-Kind`，`query.original_name` 优先于 `X-Artifact-Name`；前端统一走 query。
7. **`CreateProjectMemory` 请求体不含 `project_id`**（路径提供）。
8. **思考线 PATCH**：`expected_version` 可选（合并路径不需要），集合 PATCH 把 `patch` 与必填 `id` 平铺。
9. **Diff 的 `kind` 只有 `created|modified|deleted`**（无 `renamed`）。
10. **`PUT /v1/settings` 同时接受 `{settings:{…}}` 与扁平 map**（前端只读，不写）。
11. **`GET /v1/approvals` 只支持 `status=pending`**，其他值返回 400。
12. **`ProviderTestResult.model_used` 缺省时省略；`TurnComplete.last_agent_message` 始终存在（可为 `null`）**。
13. `/v1/ide/complete` 尚未挂载，规格列于 `API_V1.md` 第 11 节，须纳入完整交付工作块。

**已回写规格**：`FRONTEND_SPEC.md` 第 5 节"优先使用 `App::on_drop_files`/`App::on_open_files`"已按该 revision 的真实 API 修正（`El::on_drop_files` + Windows 的 `App::on_open_args`）。
