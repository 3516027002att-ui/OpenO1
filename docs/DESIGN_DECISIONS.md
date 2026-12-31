# OpenO1 桌面前端设计决策

**状态** 单行导航、首页与 Work 输入栏已在 Rune 桌面核对，验证范围见[前端审查记录](./FRONTEND_REVIEW.md)。<br>
**日期** 2026-12-26<br>
**依据** [PRD](./PRD.md) 第 3、5、7、8 章、[前端实施规格](./FRONTEND_SPEC.md)、[API 契约](./API_V1.md) 及 Rune `d1bc8097…` 公开 API。

本文记录 OpenO1 的桌面交互、视觉与布局决策。产品范围以 PRD 为准，传输语义以 API 契约为准。历史截图、旧版布局检查和其他产品的研究仅供追溯，不能替代当前版本验收。

## 0. 边界：什么是硬的，什么是自由的

| 类别 | 内容 | 可否自由发挥 |
| --- | --- | --- |
| 硬约束 | API 端点/载荷、鉴权与发现、`seq` 游标与 `resync_required` 恢复、副作用与 `Idempotency-Key`、急停由守护进程全局热键触发且桌面端只呈现与复位、非破坏性会话树语义、思考增量的可见性规则（常态收起可展开、不可重放需如实标注、不落日志、不拼装 Thinking Threads）、模块依赖方向（`app/`·`api/`·`features/` 不导入 Rune；`ui/` 不发 HTTP） | 否 |
| 硬约束 | 动效采用第 6 节的指示器、容器、撞击和错误反馈参数，支持打断及辅助功能降级。 | 参数固定，按用途选取 |
| 硬约束 | 单行导航、三栏布局、初始页与正文版心、Work 档位说明及手动请求的预算模式、默认配色和组件圆角。 | 按下文与 PRD 落实 |
| 自由项 | PRD 和实施规格未指定的间距、图标细节、插画构图和动效落点。 | 以阅读舒适、操作可达和一致性为准 |

## 1. 视觉系统

### 1.1 颜色（珍珠/暖白主题）

以下为默认配色目标，由 `ui/tokens.rs` 统一提供 sRGB 值。松绿用于功能强调，虹彩限于焦点和选中反馈。状态同时提供文字或形状提示。

| 角色 | 默认值 | 用途 |
| --- | --- | --- |
| `bg` / `sidebar_bg` | `#FBFAF7` / `#F2F1EB` | 导航行和舞台用珍珠暖白，左栏用暖灰 |
| `card` | `#FFFFFF` | 输入区、工作面板、审批与浮层 |
| `text` / `text_secondary` / `text_tertiary` | `#242925` / `#4F5652` / `#696E69` | PRD §7.1 的正文、说明和辅助文字层级 |
| `separator` | 主文字色 10% | 细分割线 |
| `accent` / `accent_text` | `#37685B` / `#27574B` | 功能强调与强调文字 |
| `diff_add` / `diff_del` | `#1F7A4D`、`#EAF6EF` / `#B3261E`、`#FCEDEC` | 增删行的前景与背景 |
| `warn` / `error` / `success` | `#815500` / `#B3261E` / `#14663D` | 状态 |

浓郁流光的舞台与侧栏分别用 `#FCFBFA` 和 `#F2F1F4`，纯白模式用 `#FFFFFF` 和 `#F7F7F7`。减少透明度时分割线和选中底色预先混为实色。

### 1.2 字体与数字

- 界面与用户消息使用无衬线字体。正文 14 / 20，说明 12 / 17，分组 15 / 21，标题 17 / 24。
- 助手正文使用衬线字体，默认字号 15、行高 24，段后留 12。小号为 14 / 22，大号为 18 / 28。默认一级标题 22 / 30，二级标题 19 / 27。西文优先 Georgia，中文按可用性选择 Noto Serif SC、思源宋体、宋体等字体。表格使用界面正文和对齐数字。
- 代码块与 Diff 使用等宽字体，代码块字号 13、行高 19。变化中的计数使用等宽数字。

### 1.3 间距、圆角、材质

- 间距以 4 点为基础，常用 4、8、12、16、24、32。
- 控件、列表行和浮层的圆角依次为 8、10、12 点。书写区与用户气泡使用 16 点圆角。
- 导航行与工作区共用底色，分区使用留白和细分割线。书写区与浮层使用克制的柔影。用户消息靠右，助手正文直接铺在舞台上。

## 2. 布局与尺寸

| 区域 | 逻辑尺寸 | 行为 |
| --- | --- | --- |
| 窗口 | 默认 1280 × 820，最小 900 × 640 | 启动进入新 Chat，左栏展开，右栏关闭。 |
| 窗口导航 | 单行高 52 | 左侧为 OpenO1 标志、侧栏开关、后退和前进、当前上下文。标志打开应用菜单，整合文件、编辑、视图与帮助。Chat / Work 对齐中栏中心，工作面板开关靠近系统窗口按钮。 |
| 左栏 | 默认 248，可拖至 520 | 双击恢复默认宽度。展开宽度保存在本机。左下角为设置和快捷键，不展示头像、账户名、登录入口或服务地址。 |
| 新 Chat | 版心最大宽 704 | 当地日期、问候、留白山水线稿和输入区共用版心。长草稿、附件或错误提示需要空间时先隐藏插画。 |
| 已有会话 | 正文和输入区同宽，最大宽 768 | 扣除可见的压缩导航条，再在左右各留 16 点后居中。标题旁保留会话树入口。 |
| 压缩导航条 | 44 或 28 | 已有对话中，窗口低于 1180 点或工作面板开启时用图标条。任务列表或审批停靠且中栏低于 828 点时先收起，可从顶部展开。 |
| 工作面板 | 页签行高 48 | 页签为任务、更改、审批、工作区和画布。任务列表与详情分别记忆宽度。 |

Chat / Work 胶囊始终对齐正文区域中心。开合或换边时重新计算。标题、历史按钮与窗口控件不得挤偏切换器。返回时保留草稿与阅读位置。

### 2.1 工作面板的宽度计算

按 Rune 提供的逻辑窗口宽度 `W` 计算。展开的左栏默认占用 248 点，主动收起后保留 56 点图标栏。工作面板关闭时占用 0 点。

| 内容 | 任务列表 | 任务详情 | 审批 | 更改 | 工作区 | 画布 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 默认宽 | 320 | 400 | 340 | 520 | 600 | 560 |
| 最小宽 | 300 | 360 | 300 | 392 | 392 | 392 |

1. `W < 1000` 时面板占用整宽，用户通过「返回正文」或快捷键切回。
2. 其余宽度中，若减去实际左栏后无法同时容纳 460 点中栏与面板最小宽度，则临时隐藏左栏。面板宽上限为剩余宽度减 460 点。
3. 手动设置优先，窗口缩窄时只临时限制宽度。双击分隔条恢复当前内容的默认值，设置页可恢复全部。旧版统一宽度作为各类型的初始手动值。

下表给出未设置手动宽度时的布局。中栏包含可见的压缩条和正文留白。

| 窗口逻辑宽度 | 左栏偏好宽度 | 内容 | 面板形态 | 面板宽 | 可见中栏宽 |
| ---: | ---: | --- | --- | ---: | ---: |
| 900 | 248 | 任务列表 | 聚焦 | 900 | 0 |
| 1000 | 248 | 任务列表 | 停靠 | 320 | 680 |
| 1100 | 248 | 更改 | 停靠 | 392 | 460 |
| 1280 | 248 | 任务列表 | 停靠 | 320 | 712 |
| 1280 | 248 | 审批 | 停靠 | 340 | 692 |
| 1280 | 248 | 工作区 | 停靠 | 572 | 460 |
| 1600 | 248 | 工作区 | 停靠 | 600 | 752 |

在 1000 点任务列表示例中，左栏临时隐藏。在 1280 点任务列表示例中，压缩导航条收起，扣除左右各 16 点后，正文可用 680 点。

## 3. 组件与信息密度

- **新对话**　启动时不创建空会话。只有新 Chat 草稿为纯文字且 Work 草稿为空，用户才能显式复制到 Work。保留原稿，不自动发送、启动或覆盖已有内容。普通切换保留两份独立草稿。
- **消息**　用户消息气泡最大宽度为正文列的 70%，附件随气泡靠右。助手回答采用可选中的增量 Markdown，已稳定的块可复用。
- **节点操作**：hover 出现（复制 / 编辑 / 分叉 / 撤回 / 回应）；同时提供常驻 `⋯` 展开按钮确保触控与键盘无 hover 可达。
- **划词批注确认**：在助手消息中选中文本结束后不再直接塞入待发队列，而是显示确认条（加入批注 / 复制 / 取消），避免误伤常规复制。
- **分支可见性**：分叉后在节点上方显示“2 个分支 · 切换”胶囊，顶部提供会话分支树弹窗一键切换；不在原地替换消息。
- **撤回**：目标与后代节点标注为已隐藏，插入虚线分割线“N 条后续已隐藏 · 撤销”；嵌套撤回组非根项提示“由上层撤回组管理”，编辑与撤回提供“同时取消关联运行中 Work”开关。
- **工具调用**　Chat 和 Work 始终提供角色与权限允许的工具。设置只展示工具就绪状态，不设开关。Chat 的实时和历史调用使用可展开单行卡片，按实际回执显示工具名、状态、预览行数和耗时。中止后显示已收到的回执，未确认结果单独标明。Work 用阶段和里程碑组织事件，突出核验结论、审批与受阻原因。展开后可查阅原始调用。
- **思考折叠条**：**条件渲染——该回合确实收到推理增量才出现，没有就完全不渲染**。有数据时**常态收起**（带 `.expanded()` 无障碍状态），展开区限高 260pt 可滚动，收折走 `ACCORDION_BLUR_CLEAR_S`（67ms）柔焦清空再收拢。数据不完整时标注“思考过程不完整”。外部导入的历史 `imported_reasoning` 指针以独立“历史思考归档”折叠卡按需懒加载，与实时 `recent_reasoning` 严格隔离。
- **外部导入附件（schema v5）**：`FileArtifact` 显示文件名、MIME、可读大小并支持系统保存对话框流式下载；`ExternalMediaPlaceholder` 显示可读大小与音频 `transcription` 转写文本；会话侧栏标记 `★`（标星）与 `⊘`（不写入记忆）。
- **Work 编写区**　选择当前会话、项目或独立任务，填写任务指令。输入框底部并排放置档位、模型、思考强度和权限小菜单，启动按钮居右。模式和权限各自支持记住上次选择或固定值。可选 Standard「普通任务」和 Boost「兼顾预算和质量」。Pro 显示锁定状态。默认按角色分配模型，单次覆盖仅影响当前任务与续跑。切换归属和前进、后退保留任务草稿及所选档位，恢复原项目或会话。恢复会话期间暂停发送和启动。
- **手动启动**　可用档位均显式提交 `budget_mode: {"mode":"unlimited"}`，桌面不提供预算选择、不显示预算上限。「Token 统计」只影响用量显示。Chat 可按用户要求在派发 Work 时指定该任务的 Token 上限。新建 Work 省略 `budget_mode` 或传 `null` 时不限制累计 Token、工具调用次数和整项时长。显式有限预算、已有任务和恢复检查点保留原值。独立任务、会话子任务和 `spawn_work` 各自决定档位，省略时先读固定偏好，再读上次选择，首次使用 Standard 和完全权限。
- **Work 追踪**　右栏支持「当前会话 / 项目全部 Work」，展示实际档位、中文阶段、用量、执行者与公开证据。右栏已有任务列表时，中间只保留编写与启动操作。切换范围清除旧详情、Diff 和确认。迟到的创建回执不改变用户后来选择的页面。运行中纠偏的附件仅发送 ID 引用。
- **Diff**：按文件分块（支持折叠与多选勾选）、+N/−M 统计、增删配色 + 符号；混入只读文件时提供“回滚其余合格文件”；行级带稳定 `.key()`、响应 `tokens::Display` 偏好，超 200 行默认折叠并支持一键展开。
- **审批**　右栏展示待审批请求，提供允许一次、本会话允许、拒绝和中止。桌面控制的急停状态另行显示。
- **附件与截图**：输入区上方胶囊（缩略图 / 文件名 / 大小 / X 移除）+ 底部 `+` 文件选择按钮（`native-file-dialog`）；截图菜单提供主屏、全虚拟桌面与指定区域（并明示 GDI 会包含当前屏幕可见窗口）。
- **记忆与模型**　记忆页仅管理“用户指令”和“希望 Agent 记住的”。模型页先接入供应商并选择 Chat 默认模型，角色绑定放在高级选项。确认缺少语言模型时，在用户输入后提供“设置模型”，返回保留草稿。
- **浮层与提示**：`overlays` 为真 `.pin()` 浮层（不顶动三栏与输入区，空区域点击穿透），Toast 按类型 4s/6s/8s 自动消失并显示超出 4 条的计数提示。
- **空态/加载/错误/离线**：永不留白。出错后重试优先保留当前阅读窗口位置。

## 4. 交互与快捷键

| 键 | 行为 |
| --- | --- |
| `Ctrl+N` / `Ctrl+K` | 新对话 / 查找会话 |
| `Ctrl+1` / `Ctrl+2` | Chat / Work |
| `Ctrl+,` | 设置 |
| `Enter` | Chat 消息和 Work 指令换行。Work 名称栏转到任务指令。输入法选词时只确认输入。 |
| `Ctrl+Enter` | Chat 发送消息或保存编辑并重新生成，Work 启动任务或发送补充指令。正文编辑器使用 Rune 的 `return_inserts_newline(true)`。 |
| `Esc` | 优先关闭浮层/弹窗/查找栏/待确认选区，否则中断当前流式生成 |
| `Ctrl+F` | 会话内查找（限已加载的 node window，支持上/下跳转） |
| `Ctrl+B` / `Ctrl+\` | 折叠左栏 / 右栏 |
| `?` | 快捷键面板 |
| `Ctrl+Alt+S` | 全局截图（主窗口未聚焦可用；**避开 daemon 占用的 `Ctrl+Alt+Esc`**） |

正常启动使用 `rune::single_instance("com.openo1.desktop")`。Windows 文件参数通过 `App::on_open_args` 传递。原有模拟场景开关已移除。流式期间允许继续输入，停止或回复结束后由用户发送。守护进程处理全局急停，桌面只显示状态并在人工检查后复位。

## 5. 文案与标签

- Chat / Work 对齐中栏中心。右栏使用任务、更改、审批、工作区和画布。设置菜单使用记忆、模型、设置。
- 异常文案提供原因与下一步。隐藏当前没有可用功能的入口。

## 6. 动效角色表

**参数是硬约束，落点是自由项。** 所有动效只在 `ui/motion.rs` 里声明，组件不得散落版本敏感参数。数值以 `openo1-fluid-motion` skill 的 Ground Truth 为准（已按其覆盖本表早期的近似值），Rune 的 `Spring::new(duration, bounce)` 与 WWDC23 参数化一致（ω₀ = 2π/duration，ζ = 1 − bounce）。

| 语义角色 | Rune 表达 | 用在哪 |
| --- | --- | --- |
| `IndicatorSpring` | `Spring::new(0.290, 0.12)` | 选中胶囊、指示条、压缩导航高亮、标签切换 |
| `ContainerSpring` | `Spring::new(0.300, 0.0)` | 面板展开收折、工具调用展开、Diff 文件块展开（零文字抖动） |
| `ImpactSpring` | `Spring::new(0.390, 0.32)` | 成功通知。包含表单的抽屉使用零回弹的容器弹簧 |
| `PopoverShell` | 壳 `Spring::new(0.060, 0.0)`；子项 `.enter_delay(0.030 * i)`，总时长封顶 200ms；表面从 `scale(0.96)` 起 | 浮层、菜单、快捷键面板、分支树弹窗 |
| `PressScale` | `.press_scale(0.97)` | 所有可按压控件 |
| `FailureShake` | 冲激响应 k=2200 / c=18 / m=1 / v₀=−1200 → 7.32 Hz、ζ≈0.19、半周期衰减 0.54；用 `Sequence` + `Beat::translate` 合成，幅度 6pt 起衰减（幅度可调，频率与衰减是硬约束） | 发送失败、CAS 冲突、审批已处理、401 |
| `LocalSoftFocus` | `.blur(4.0).blur_motion(Curve::tween(0.220, Easing::EASE_OUT))` | 小面积文本/胶囊的状态切换 |
| `BlurSwap` | 出 130ms → 入延迟 +65ms → 入 150ms，`blur(4px)` | 状态文案替换、标签文字切换 |
| `AccordionBlurClear` | 纯文本折叠正文（思考过程 / 历史思考归档）收折前先 67ms 清模糊再收拢；含控件/表单/大段 Diff 的折叠面板改用临界阻尼 `ContainerSpring` 透明度过渡 | 折叠面板、思考过程 |
| `DigitRoll` | 按位滚动 + `'tnum' 1` | 实际 Token 用量、耗时、计数 |

减少动态时，页面和抽屉在最终位置淡入淡出，取消菜单错峰与错误摇晃。减少透明度时关闭局部柔焦，使用不透明背景。高负载时优先保留文字可读性与输入响应。

**硬性否决项**（出现即判不合格）：屏内位移用 `ease-in-out` 或速度阶跃 `ease-out`；容器/表单/侧栏折叠出现 >0.8% 过冲；弹层揭示 >220ms 或从 `scale(0)` 起；`blur` >8px、>220ms 或用于大面积布局容器；动态数字缺 `tabular-nums`；动效期间锁输入；安全关键动作等动画结束。

> **来源**：`openo1-fluid-motion` skill（`%USERPROFILE%/.agents/skills/openo1-fluid-motion/`）。内容与 PRD 引用的《参考视频丝滑动效物理学与苹果动效 Skill 调研》一致。

## 7. 无障碍

- 会话区 `role="log"`；状态变化用独立的 `role="status"` 区域**礼貌播报一次**（阶段变化、完成、错误），**绝不**把 token 流指向 live region。
- 停止按钮在流式期间常驻且键盘可达；发送后焦点留在输入区。
- 焦点环可见；文本对比度 ≥ 4.5:1；Diff 与状态不只靠颜色（配符号与文字）。
- Chat / Work 和右栏标签提供可读名称与选中状态。键盘可操作面板开关和关闭按钮。
- 减少动态 / 降低透明度按第 6 节降级，状态语义不丢失。
- 思考折叠条与工具调用折叠条均带 `.expanded()` disclosure 语义；状态区域只播报状态与完成事件，**不播报推理 token 流**。

## 8. 性能与状态合并

- 消息列表使用 `El::virtual_rows`，行由稳定节点 ID 标识。估计行高 118，预取通过 `.virtual_overscan(1.5, 1.0)` 设置。分页或同长度替换时核对窗口版本。
- SSE 在非 UI 线程读取，按 `seq` 去重与排序；每帧合并批次上限固定（默认 256 条），有界事件队列（默认 4096）满时对网络读取施加背压，再按 `since_seq` 续接；**只有批次成功并入应用状态后才推进已应用游标**。
- Markdown 使用 Rune 的增量缓存，同长度替换也校验内容。只对新增片段做短显影，高吞吐或减少动态时直接显示。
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

## 11. 历史技术核对记录

> **历史基线，已过期。** 以下记录对应初次接入 Rune 时的技术核对。单行导航、版心宽度、工作面板和手动 Work 请求以第 1 至 3 节及最新 PRD 为准，需单独验收。

1. 动效 skill：实际位置 `%USERPROFILE%/.agents/skills/openo1-fluid-motion/`；已按其 Ground Truth 实现并回写第 6 节。
2. 后端 DTO：已按 `crates/storage`、`crates/protocol`、`crates/daemon` 实际代码镜像到 `apps/desktop/src/api/dto.rs`（不依赖后端 crate），差异见第 13 节。
3. `rune-kit`（同 URL + 同 revision，`features = ["markdown"]`）在 Windows + 5 项 patch 下编译通过。
4. 规格偏差已按第 10 节处理；`FRONTEND_SPEC.md` 第 5 节 `App::on_drop_files` 一行已同步回写为 `El::on_drop_files` + Windows `App::on_open_args`。

## 12. 契约变更记录

| 日期 | 变更 | 已同步文档 |
| --- | --- | --- |
| 2026-12-18 | 思考增量改为面向用户可见：常态收起、点击展开；保留"不可重放需如实标注、不落日志与持久化、不拼装 Thinking Threads、Host 内部 `ReasoningTree` 不暴露" | PRD §3.3、FRONTEND_SPEC §3 与 §4 表格、API_V1 §10.3 可见性说明 |
| 2026-12-27 | Pro 暂时锁定。手动设置任务预算和 Pro 的后续设想单独维护。「Token 统计」只控制显示方式。 | [后续设想](./ROADMAP.md)、API_V1 §9.1 |
| 2026-12-25 | 左下只保留设置和快捷键。Chat 只提供模型和思考深度。执行档位归 Work 独立选择。初次无偏好时使用 Standard。 | PRD §3、§5.1，FRONTEND_SPEC §3.5、§4.1，API_V1 §7、§9 |
| 2026-12-25 | 单行导航、山水线稿首页、按可用宽度停靠的工作面板、Work 三档单选和手动启动 `unlimited`。本条记录设计决策，验收待完成。 | PRD §3.1、§3.3、§3.4、§5.1、§7.1，FRONTEND_SPEC §3.5、§4.1，API_V1 §9.1 |
| 2026-12-26 | 页签居中于中栏，Work 输入框内使用三个小菜单。Chat 和 Work 工具常驻，按兼容性筛选思考强度，提供调用回执。 | PRD §3、§5、§6，FRONTEND_SPEC §3、§4，[模型设置](./MODEL_REASONING.md) |

## 13. 后端契约与 `API_V1.md` 的差异（前端按代码实现）

镜像 DTO 时发现文档与 `crates/daemon` 实际行为不一致，前端一律以代码为准：

1. **可空字段 `null` 清除（已支持 merge-patch）**：守护进程 `crates/daemon/src/error.rs` 的 `ApiPatch` 对 `Content-Type: application/merge-patch+json` 允许显式 `null` 清除 `UpdateProject.workspace_path`、`UpdateChat.project_id` / `reasoning_effort` 与 `UpdateMemoryPatch.source_chat_id` / `source_node_range`；传统 `application/json` 仍忽略 `null`。桌面客户端 `client.rs::merge_patch_json` 已对齐该契约，开放会话移出项目。桌面记忆表单不编辑来源字段。
2. **`CreateChat` 的 `title_locked` / `pinned` 由前端显式发送**。`execution_tier` 只是旧 Daemon 的兼容字段，当前客户端固定写入 `standard`，新 Daemon 可省略，且不参与 Chat 回合或 Work 调度。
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
