# 参考视频丝滑动效深度复核 × 苹果风动效 Skill 全面横评与 OpenO1 落地规格

- **日期**：2026-12-17
- **状态**：深度调研归档 / 权威 Apple 动效 Skill **`openo1-fluid-motion`** 已按本规格落地（`%USERPROFILE%\.agents\skills\openo1-fluid-motion\`）
- **唯一准绳（Ground Truth）**：用户上传参考视频 `X_guanmo_2130566869258010817_(1).mp4`（`1080×1080`，`60.0 fps`，`2281` 帧，`38.017s`，H.264 High，单视频轨无音轨；原作 Design Engineer Yanis Lebzar `@dev_ya` / `yanislebzar.com`，由 `@guanmo_ai` 整理转发）。一切外部 Skill、经验法则或既有规范与本视频实测存在偏差时，**均以本视频实测为准**。
- **适用范围**　下文的 Web 示例记录早期原型。当前桌面采用 Rust + Rune，实施时以[前端实现规格](../FRONTEND_SPEC.md)为准。
- **关联文档**：
  - `docs/discussions/2026-10-10-generative-ui-native-capability.md`
  - `docs/discussions/2026-08-13-dsh-harness-design-notes.md`
  - `website/frontend-preview/index.html`
  - `temporary frontend/src/App.tsx`

---

## 一、60fps 参考视频全片 16 个切片完整索引

经 OpenCV 全片 2281 帧切点扫描与 60fps 逐帧目检核验，参考视频共包含 **16 个完整交互切片**（含 1 个磨砂玻璃文件夹归档切片 `f1952–2006` 与 Pro Plan 点击暂停后的完整收折态 `f1314–1344`）：

| # | 帧区间（时间） | 界面切片 | 经逐帧目检核实的核心动效机制 |
| :-: | :--- | :--- | :--- |
| 1 | `f0–146`, `f2120–2281` | **Get started 清单** | 勾选绿点弧线飞入进度环 + `Completed (2)→(3)` 位滚 + 标题 `Get started→You're all set` **错峰呼吸柔焦（`blur(4px)`，旧出 +67ms 新入，217ms）** + 黑色 CTA 容器**临界阻尼展开（`+120px, T=305ms, bounce=0`）** |
| 2 | `f146–296`, `f963–1095` | **OTP 验证码** | **输入态光学景深失焦**（`f150` 底部 `Didn't get a code?` 主动 `blur(3–4px)` 退居景深，输入完毕 `f175→200` 自动拉焦清晰）+ 校验失败红染 + 副标题柔焦切换 + **7.5Hz 脉冲激励欠阻尼水平抖动（`-18.9→+11.0→-5.9→+3.2→-2.0→+0.9px`）** |
| 3 | `f296–395` | **SDK 代码卡片** | 点击 `Copy` 触发蓝色高亮逐行扫掠代码（`f352–364`）+ 图标变形 + **`Copy→Copied` Diff 字符变形（`f364–376`：前缀 `Cop` 绝对锚定不动，仅 `y` 退出、`ied` 柔焦增宽滑入）** |
| 4 | `f395–467`, `f1458–1568` | **文件多选与删除 Undo** | 复选框微反馈 + 删除后 **3 行物理压缩折叠成 3 层堆叠卡组（类似 Sonner / Apple Wallet，逐层缩窄）藏入黑色 `3 files deleted \| Undo` 条下方** + 卡片高度 `-221.15px` **带物理撞击回弹（`T=402ms, bounce=+0.339, +7.34% / 16.23px` 过冲）** |
| 5 | `f467–581` | **通勤路线（535 Mission St）** | 单次点击驱动 **6 通道同频**：白胶囊弹簧滑移（`T=328ms, bounce=+0.125`）+ `16→49→15 min` 与 `8:56→9:29→8:55 AM` 遮罩位滚 + 副标题柔焦切换 + 路线实/虚线变形 + 延迟 100ms 的 `Fastest` 徽章 |
| 6 | `f581–732` | **支付卡片 2×2 切换** | 按钮按压微缩 + `Subscribe→Processing` 柔焦 + 拒付后全息虹彩主卡经 **`layoutId` 共享投影缩入 2×2 网格左下格** + 红报错条展开；点击 `Mastercard 8210` 时其余三卡柔焦退场、选中卡飞回主位 |
| 7 | `f732–825` | **封面图导入（Japan, on film）** | 拖入落地时以**弧形/径向遮罩液态铺满**（`f738`）+ 随 `0%→71%` 导入进度条，黑白照片**自上而下渐进显影为全彩** + 左下悬浮半透明 `Importing` 胶囊 |
| 8 | `f825–963` | **天气时间轴拖拽（Seoul）** | 沿温差样条 1:1 拖拽，天空背景色随时间连续过渡，整度跳变（`3°→4°→5°→11°`）走纵向微模糊数字滚轮 |
| 9 | `f1095–1221` | **Plans & billing 手风琴** | 灰底激活表面 `layoutId` 跨行滑移 + 旧正文点击瞬间 `blur(4px)` 快速清空（`~67ms`）+ 双箭头同步 180° 旋转 + 新正文随容器撑开柔焦浮现，零挤压裁切帧 |
| 10 | `f1221–1344` | **Pro plan 订阅暂停（含确认收折态）** | ① 切档（`f1261–1285`）：白胶囊（`T=273ms, bounce=+0.115`）与绿日历框（`T=300ms, bounce=+0.147`）同族滑移 + **`Jan→Feb` 100ms 垂直位移柔焦而 `14, 2027` 纹丝不动** + `$12→$24` 67ms 位滚 + 旧月 `$12` 画删除线 + 黑按钮文案原地 133ms 柔焦；② 确认暂停（`f1314–1344`）：黑按钮先 `scale≈0.973` 按压确认，随后分栏消失、状态标柔焦切为 `Paused until Feb 14`，卡片**临界阻尼收折 `-130.24px`（`T=305ms, bounce=0.000`）**，合成为 `Resume now` |
| 11 | `f1344–1458` | **浏览器多选标签分组** | 标签绿框逐个点亮 + 底部暗色操作条数字位滚（`1→2 tabs selected`）+ `Group ⌘G` |
| 12 | `f1568–1697` | **面包屑 `...` 折叠弹层** | **快壳慢芯典范（总时 200ms）**：白色弹层从 `...` 锚点 `50–67ms`（`f1622–1626`）快速展开，随后 3 个阶梯缩进文件夹项以 **`~33ms` 错峰（`f1626/1628/1630`）+ `blur(4px)→0` + 微位移** 液态浮现，至 `f1634` 全部清晰 |
| 13 | `f1697–1835` | **Kyoto AI 流式回答与内联引用** | **两大原创原语**：① 顶部 `Kept 6 of 9 pages` 的 **6 个彩色来源圆点逐一脱离、弧线空降正文预留槽并展开为内联引用胶囊**，直至顶部池排空；② **按来源着色的流式显影**——每个句子先以对应来源的柔光色（紫/绿/蓝灰/珊瑚/暖金）流式浮现，再渐变为深墨黑 |
| 14 | `f1835–1952` | **API Keys 创建后收折** | 点击 `Done` 后展开态提示与完整 Key 柔焦淡出，容器收口、`sk_live_••••EyDh` 顺滑停驻行尾、底部时间戳柔焦浮现 |
| 15 | `f1952–2006` | **Desk 薄荷绿磨砂玻璃文件夹归档** | 3 张扇形文件卡（带黑色 `3` 角标）从桌面虚线原位飞入**薄荷绿磨砂玻璃文件夹 `Clients`**，物理滑入**更高 z-index 的半透明磨砂前盖板后方**，文件夹右下数字 `4→7` 位滚，顶栏切换为 `3 files moved to Clients \| Undo` |
| 16 | `f2006–2120` | **October update AI 事实感知精简重写** | **4 幕聚光灯编排**：① 冗余词灰隐 + 3 条事实从左到右绘暖琥珀下划线；② **全部存活正文临时压暗至 ~25% 幽灵态（绝对单焦点）**，3 条深色事实短语剥离飞入右侧 `Facts removed · 3` 卡片 + `56→30 words` 位滚；③ 落地后存活词亮回 100% 并执行**词级 FLIP 重排**弥合空隙 + 显现 `Discard/Accept`；④ 悬浮删减项时圆点化为 `↩` 撤销 |

---

## 二、动效丝滑舒适的五层底层机制与像素级标定

### 1. 物理层：四模型拟合对比与语义分层阻尼

在 60fps 原始视频像素上，围绕 Apple WWDC23 参数化弹簧公式 $k=(2\pi/T)^2$、$c=(1-b)\cdot 4\pi/T$、$\zeta=1-b$，对自由二阶弹簧、临界弹簧（`bounce=0`）、Emil 强 `ease-out (0.23, 1, 0.32, 1)` 与屏内位移 `ease-in-out (0.77, 0, 0.175, 1)` 做同台像素曲线拟合：

| 实测交互对象 | 跨度 | 自由弹簧 `(T, bounce)` | 自由弹簧 RMSE | 临界弹簧 (`b=0`) RMSE | Emil `ease-out` RMSE | `ease-in-out` RMSE | 物理角色与真实手感 |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| **Route 胶囊 `Walk→Bike`** (`f558–580`) | `+195.0px` | **`328ms, +0.125`** | **`0.00236`** | `0.01132` (4.8×) | `0.01671` (7.1×) | `0.03979` (16.9×) | 高频指示器：平滑起步 + 0.25% 不可见微张力紧致落位 |
| **Pause 胶囊 `1m→2m`** (`f1261–1285`) | `+245.2px` | **`273ms, +0.115`** | **`0.00217`** | `0.00939` (4.3×) | — | — | 同族高频指示器：0.16% 亚像素过冲，极脆无拖尾 |
| **Pause 绿框 `Jan→Feb`** (`f1261–1285`) | `+126.4px` | **`300ms, +0.147`** | **`0.00414`** | `0.01344` (3.2×) | `0.01726` (4.2×) | `0.03708` (9.0×) | 同族共享 `layoutId` 弹簧（抗干扰 `(G-R)` 通道质心测量），与主胶囊同步共振 |
| **Checklist CTA 展开** (`f2232–2265`) | `+120.0px` | **`305ms, 0.000`** | **`0.01216`** | `0.01216` | `0.01669` | — | 常规表单/容器展开：零过冲临界阻尼，不晃动文字 |
| **Pro Plan 暂停收折** (`f1318–1343`) | `-130.2px` | **`305ms, 0.000`** | `0.02483` | `0.02483` | — | — | 常规表单大跨度收折：**同样零过冲 `bounce=0`** |
| **删除 3 行压入堆叠叠层** (`f1462–1495`) | `-221.2px` | **`402ms, +0.339`** | **`0.01157`** | `0.04062` (3.5×) | `0.04244` (3.7×) | — | 高能物理撞击（3 卡猛压进 Undo 叠层）：`+7.34%`（`16.23px`）缓冲回弹 |
| **OTP 校验失败抖动** (`f230–265`) | 峰 `-18.9px` | **`7.5Hz`, $\zeta\approx 0.19$** | 衰减比 `0.54` | — | — | — | 脉冲初速激励谐振（如 `stiffness: 2200, damping: 18, velocity: -1200`） |
| **按钮按压触觉反馈** (`f1314–1321`) | 线性 `0.973` | **`scale(0.97)`** | — | — | — | — | 释放触发转场前先在 `pointerdown` 即刻微缩确认 |

**核心物理与数学真相**：
1. **$v(0)=0$ 的 $C^1$ 平滑起步 + 中段疾速**：绝大多数前端常用的强 `ease-out`（`cubic-bezier(0.23, 1, 0.32, 1)`）在第 1 帧存在速度阶跃（初速高达均速的 4.35 倍），产生瞬间跳帧突兀感；而 `ease-in-out` 前 100ms 过慢显得发黏。二阶弹簧从 $v(0)=0$ 平滑加速（第 1 帧仅推进约 3%–6%，Route 胶囊首帧仅推进 `4.6%`），并在 50–80ms 内快速冲刺，同时在高频指示器上用 `bounce≈0.12`（视觉不可见的亚像素过冲 <0.5%）把稳态拖尾砍掉 ~30%。
2. **阻尼严格按“物理隐喻 / 语义能量”分层，而非按位移大小**：常规表单展开（`+120px`）与大跨度收折（`-130.2px`）一律守住 `bounce=0`；只有把 3 张实体文件卡猛压进 `Undo` 叠层这类高能物理撞击才释放 `bounce≈0.30–0.34`。

### 2. 光学层：3 种 `filter: blur(4px)` 语法与 `+67ms` 呼吸窗

在 `f2232–2247`（`Get started → You're all set`）上对二维高斯核点扩散函数（PSF）参数 `(alpha, sigma)` 直接反演：纯 `opacity` 交叉淡变拟合失败（`RMSE=8.75–14.90`），加入高斯模糊模型后误差下降 10 倍至 `0.95–2.69`，精确锁定 2× 视频像素峰值 **`σ≈7.7–8.0px` = 1× CSS `blur(4px)`**。视频将模糊发展为三层统一光学语法：

1. **错峰呼吸柔焦换字**：旧文案 `0→150ms` 失焦淡出，新文案刻意延迟 **`+67ms`**（如 `f2238`）才入场，此时旧文案不透明度已跌至 `0.23`，中点帧总不透明度仅 `0.23 + 0.15 = 0.38`，刻意留出短暂的**光学呼吸槽**，彻底根治 50/50 叠影，全程 `217ms`。且按语义区分原地切换（如 `Pause 1→2 months`，133ms）与垂直序数微移（如 `Jan→Feb`，100ms 上出下入）。
2. **光学景深焦点门控（Depth-of-Field）**：`OTP`（`f150`）输入过程中主动将底部非焦点的 `Didn't get a code?` 施以 `blur(3–4px)` 退居景深，输入完成后（`f175→200`）自动拉焦清晰。
3. **前缀锚定 Diff 字符变形**：`Copy→Copied`（`f364–376`）绝对锚定共同前缀 `Cop` 不重绘，仅让 `y` 退出、`ied` 柔焦增宽滑入。

### 3. 空间因果与注意力管理层

- **对象恒常性（Object Permanence）**：界面元素不凭空闪现或蒸发——勾选绿点飞入进度环；6 个彩色来源圆点飞入正文空槽；被删 3 行压成 3 层叠卡收在 `Undo` 条下方；被删 3 条事实剥离飞进右侧审计栏；Desk 3 张扇形文件卡物理滑入磨砂玻璃文件夹前盖板后方。
- **聚光灯降噪（Attention Spotlight Dimming）**：跨区域复杂飞行时（`October update`），系统先将所有静止存活正文临时压暗至 ~25% 幽灵态，保证屏幕任何时刻只有**唯一主焦点**，落地后再点亮并执行**词级 FLIP 重排**弥合空隙。
- **快壳慢芯（Fast-Shell / Liquid-Content）**：弹层外壳在 `50–67ms` 内从锚点迅速撑开（零迟滞），内部子项随后以 `~33ms` 极短错峰 + `blur(4px)` 液态浮现，总长严控在 `200ms` 以内。
- **按位数字遮罩滚轮**：金额、分钟、温度、计数一律使用 `tabular-nums` + 按位独立纵滚（React 生态对应 `@number-flow/react`）。
- **AI 原生两原语**：Kyoto 的**来源圆点物理空降成内联引用胶囊** + **按来源色柔光流式显影再沉淀为墨黑**。

### 4. 低眩光暖白光学底座

全片 15+ 场景采样画布底色全部收敛在低眩光暖纸灰 **`#EBE9E5` / `#EDEDEA` / `#EEEAE0` / `#F2F2EF` / `#F4F2F0`** 配纯白 `#FFFFFF` 卡片与同心圆角，与 OpenO1 的珍珠白暖底（`#FAFAF8` / `vec3(.986, .985, .978)`）高度同源。

---

## 三、苹果动效理论体系与市面主流 Agent Skill 源码审计

### 1. 苹果动效理论与 Web 工程标杆

- **Apple 官方三部曲**：
  - **WWDC18 Session 803《Designing Fluid Interfaces》**：零延迟响应、1:1 直接操控、随时可打断、速度继承，以及官方动量投影 `project(v, 0.998)` 与橡皮筋公式 `rubberband(x, dim, 0.55)`；
  - **WWDC23 Session 10158《Animate with Springs》**：以 `perceptualDuration + bounce` 统一弹簧直觉参数；
  - **WWDC25 HIG Motion & Liquid Glass（2025-09）**：明确要求玻璃材质层级与动效强度**依据输入设备自适应**（直接触控反馈更明显，鼠标/触控板更克制）。
- **Web Design Engineering 标杆体系**：Rauno Freiberg（《Invisible Details of Interaction Design》）、Emil Kowalski（`animations.dev` / Sonner / Vaul）、Jakub Krehel（`jakub.kr`）、Matt Perry（Motion FLIP 投影与反畸变）、Maxwell Barvian（`NumberFlow`）、Lochie Axon（`torph` Diff 文本变形）、Ibelick（`motion-primitives`）。

### 2. GitHub 主流 Skill 与本机 Skill 逐仓源码核验

以下均直接拉取原始 `SKILL.md` 及核心规则文件逐行核验：

| Skill 仓库（实测 Stars） | 核心定位与已核验内容 | 突出优势 | 局限 / 踩坑点 |
| :--- | :--- | :--- | :--- |
| **`emilkowalski/skills`**（**65,971★**） | 含 `apple-design`(292L)、`emil-design-eng`(679L)、`choreograph`(175L + `RECIPES.md` 288L)、`animate`(214L + `RECIPES.md` 325L)、`gestures`(118L)、`interrupt-ui`(75L)、`review-animations/STANDARDS.md`(189L)、`animation-performance`(227L) 等 23+ 子 Skill。 | 行业含金量最高的流体物理、可打断性、手势与性能审查套件；`choreograph/RECIPES.md` L191 与 L220–235 的 `Carry` 配方已贴近 Desk 磨砂文件夹。 | **有 5 处硬教条与本视频直接冲突**；缺按位数字滚轮、Diff 字符变形、AI 流式着色/引用空降与聚光灯词级 FLIP。 |
| **`ibelick/ui-skills`**（**12,321★**）& **`ibelick/skills`**（**3,406★**） | 含 `baseline-ui`(86L) 与 `fixing-motion-performance`(152L)（注意：二者为不同仓库）。 | `fixing-motion-performance` 提供顶级 60fps 性能护栏（反 layout thrashing、批测量 FLIP、GPU 合成层预算、`blur≤8px` 仅短时小面积）。 | `baseline-ui` L48–56 明文禁止未明示动效、自定义缓动与布局动画，套用会毁掉视频 90% 的精髓，**仅取性能护栏**。 |
| **`dickwu/apple-design-skill`**（**8,513★**） | 含 `SKILL.md`(466L)、`references/hig/motion.md`(56L)、`liquid-glass.md`，面向 Electron / Tauri / Flutter / RN 跨平台审查。 | 权威封装 Apple 2025-09 Liquid Glass 分层、触控 vs 触控板自适应与无障碍规则。 | 偏 HIG 宏观合规审计，无具体弹簧参数与前端组件代码配方。 |
| **`jakubkrehel/make-interfaces-feel-better`**（**4,629★**） | 含 `animations.md`(404L)、`surfaces.md`(257L)。明确提出 `opacity + y + blur(4px)`、`scale(0.96)` 按压、轻快退场、上下文图标 `scale: 0.25→1 + bounce: 0`（L277–281，仅限上下文图标）。 | 光学审美基因最贴近参考视频。 | 覆盖面偏轻量微件，缺手势物理、共享表面编排、数字滚轮与 AI 原语。 |
| **`raphaelsalaja/userinterface-wiki`**（**976★**） | 含 `SKILL.md`(254L) + 152 条规则（ResizeObserver 双 div 容器动画、同心圆角、6 层阴影、`tabular-nums`、Web Audio 程序化微音效）。 | 光学表面规范与微音效合成极具参考价值。 | `easing-exit-ease-in`（L70）与 `timing-no-entrance-context-menu`（L51）与本视频硬冲突。 |
| **`kemiljk/skills`**（**94★**） | 44 文件，含 `dxe-fluid-design/references/motion-recipes.md`(77L) 与 `dxe-ui-motion-polish`(117L)。 | 内置 **FFmpeg 逐帧审查 SOP**（`dxe-ui-motion-polish` L72–79）很有工程验收价值。 | 主体理念为 Emil 套件的精简子集。 |
| **`Armitanemati/liquid-glass-claude-skill`**（**4★**） | 539 行 Liquid Glass 材质层级、边缘高光、透明度与 Web 降级规范。 | 可作毛玻璃组件材质层补充参考。 | 纯材质静态视觉规范，不含动效物理。 |
| **`IskakovDamir/apple-motion`**（**27★**，⚠️避坑） | 实测 `SKILL.md`(185L) 为 **Remotion 苹果发布会宣传片剪辑 Skill**（BPM、切点、LUFS 响度），非 UI 交互 Skill。 | 其“从参考视频逐帧反演 + `check_render.py` 自动化体检”方法论可借鉴。 | 领域完全不同，不可用于前端 UI。 |
| **⚠️ 本机陷阱：`frontend-design-review/SKILL.md`** | 位于 `%USERPROFILE%/.agents/skills/frontend-design-review/SKILL.md` L42：`CSS-only preferred. One well-orchestrated page load with staggered reveals > scattered micro-interactions`。 | 管视觉走查与 WCAG 基础。 | **与参考视频哲学完全背道而驰**！后续开发 OpenO1 前端时必须明确禁用其第 42 行动效条款。 |

---

## 四、以视频为准的 5 处硬冲突覆写 + 8 大缺失原语

> **综合结论**：即使把市面最强的 `emilkowalski/skills` + `jakubkrehel/make-interfaces-feel-better` + `ibelick/fixing-motion-performance` 叠加使用，**不修改规则最多只能复现本视频 55%–60% 的质感**。

### A. 必须以视频为准覆写的 5 处硬冲突

| # | 冲突维度 | 现有主流 Skill 规则（已核验出处） | 本视频 60fps 实测真相（唯一准绳） |
| :-: | :--- | :--- | :--- |
| **1** | **屏内位移曲线** | `emil/animate` L105、`emil/STANDARDS` L22、`userinterface-wiki` L71 规定屏内移动/变形用 `ease-in-out`（`cubic-bezier(0.77,0,0.175,1)`）。 | **全部屏内滑块/共享表面均使用真二阶弹簧**（`Route` 拟合弹簧 `RMSE=0.00236` vs `ease-in-out` `0.03979`，精确 **16.9 倍**）。 |
| **2** | **弹层子项错峰** | `emil/choreograph` Hard Rule #1–#2 禁父容器入场同时子项 stagger、禁菜单项 stagger；`userinterface-wiki` L51 禁菜单入场动画。 | **采用“快壳慢芯”**：壳体 `50–67ms` 到位，子项 `~33ms` 极短错峰 + `blur(4px)` 浮现，总长严控在 `200ms` 内。 |
| **3** | **高斯模糊地位** | `emil-design-eng` L284 / `animate/RECIPES` L294 仅将 `blur(2px)` 视作修补尴尬淡变的最后补丁；`baseline-ui` 回避模糊。 | **将 `blur(4px)`（局部文本/胶囊 `≤220ms`）提升为一等光学语法**：错峰呼吸窗（`+67ms`）、光学景深门控、前缀锚定 Diff 变形。 |
| **4** | **阻尼分层策略** | `emil/apple-design` L85–96 默认非手势 UI 一律 `bounce: 0`；`choreograph` L103 按大小分。 | **按物理语义分层**：高频指示器 **`T=275–330ms, bounce≈0.12–0.15`**；常规展开/收折 **`T=305ms, bounce=0`**；高能物理撞击（删 3 卡压叠）**`T=400ms, bounce≈0.30–0.34`**。 |
| **5** | **退场曲线与时机** | `userinterface-wiki` L70 规定 `easing-exit-ease-in`；部分 `popLayout` 配方让新旧 50/50 同框叠影。 | **退场全部起步即快、极短（`67–130ms`）+ 柔焦先清空再合拢容器**，新文案延迟 `+67ms` 入场留出呼吸槽。 |

### B. 现有 Skill 普遍缺失的 8 大核心拼图

1. **按位数字遮罩滚轮原语（Per-Digit Slot Roller）**：`tabular-nums` + 独立位纵滚 + 边缘柔焦（`@number-flow/react`）。
2. **前缀锚定 Diff 字符变形原语（Diff-Aware Character Morph）**：保留共同前缀不重绘，仅局部变形增量字符（`torph` 范式）。
3. **带 `+50–67ms` 呼吸槽的 `BlurSwapText` 与光学景深焦点门控（DoF Blur）**。
4. **快壳慢芯（Fast-Shell / Liquid-Content）弹层协议**：壳体锚点撑开（`50–70ms`）与内部错峰柔焦（`25–33ms/项`，总长 `≤200ms`）解耦。
5. **AI 时代原生微交互三件套**：
   - 来源池→内联引用物理空降变形 + 按来源色流式墨水显影（Kyoto 模式）；
   - 聚光灯降噪（存活词压暗至 ~25% 幽灵态）+ 变更项飞出审计栏 + 存活词级 FLIP 重排（October 模式）；
   - 因果微粒 / 3 层卡片压叠 / 磨砂前盖板遮挡收纳（Checklist / Delete / Desk 模式）。
6. **单事件多通道同频契约**：1 次点击联动 4–6 个异构元素时强制共用主弹簧族与时钟，最多 1 个主运动 + 1 个轻量迟到徽章（如 `+100ms`）。
7. **Motion `layoutId` 反畸变守卫 + 桌面×移动双端自适应**：显式内联 `borderRadius` 防共享投影圆角拉扁、`layout="position"` 防文字拉伸，以及遵循 Apple HIG 2025 的移动端 1:1 拖拽 + 速度继承 + 动量投影 + 橡皮筋 vs 桌面鼠标克制反馈。
8. **60fps/120Hz 自动化逐帧体检闭环**：用 Playwright + Chromium 录屏 + FFmpeg 抽帧检查首帧跳变、过冲超标、裁切破绽帧与帧率跌落。

---

## 五、OpenO1 成品动效映射与性能护栏

调研时的 Web 原型中，`website/frontend-preview/index.html` 与 `temporary frontend/src/App.tsx` 已挂载全屏 5-octave FBM `<IridescentField />` WebGL 着色器；`temporary frontend/package.json` 当时的技术栈为 **Electron 45 + React 19 + Vite 8**，后续需引入 `motion`（`>=14.2` 以支持 `x/y/scale` 硬件加速）、`@number-flow/react` 与 `torph` 思路组件。

### 1. OpenO1 核心交互场景 → 视频基准精准映射

| OpenO1 PRD 场景 | 视频对应标杆切片 | 推荐精确物理与光学配方（视频准绳） |
| :--- | :--- | :--- |
| **三级侧边栏：Chat 下子 Work 丝滑滑出** | FAQ 手风琴 (`f1156–1172`) + 面包屑快壳慢芯 (`f1622–1634`) | 容器展开/收起用 **`T=300ms, bounce=0`**；激活高亮条走 **`layoutId` 共享表面滑移**（**`T=290ms, bounce=0.12`**）；子 Work 列表走**快壳慢芯**（壳体 60ms 撑开后，子项 `25–30ms` 错峰 + `blur(4px)→0` + `y: 6px→0`，总长 `≤200ms`）；收起时先 **67ms 柔焦清空子项**再合拢高度，杜绝裁切挤压。 |
| **磨砂玻璃动态压缩条平滑模糊跳转** | Delete 3 卡压叠 (`f1462–1495`) + Desk 磨砂文件夹 (`f1952–2006`) + Route 多通道 (`f558–580`) | 触发压缩时历史轮次向压缩条收敛（3 层轻薄叠卡 + 磨砂前盖板遮挡收口隐喻）；指示条用 **`T=300ms, bounce=0.12`**；状态文案走**错峰呼吸 `BlurSwapText`（`blur(4px)`, `+60ms` 呼吸窗）**；Token/轮次数强制 **`NumberFlow` + `tabular-nums`**；点击细横线跳转时配合动态模糊与目标消息一次性柔光焦点脉冲（悬停浮现前 7–8 字预览走快壳慢芯）。 |
| **Chat 流式输出、内联引用、划词多点备注与网页点选源码备注** | Kyoto 来源空降+着色显影 (`f1698–1830`) + 面包屑弹层 (`f1622–1634`) + October 聚光灯 FLIP (`f2010–2118`) | 检索/资料空间来源先收敛于顶部池，流式命中时**圆点空降正文展开内联引用胶囊**，句子以极淡**珍珠彩柔光显影后沉淀为深墨黑**；划词多点备注与网页备注浮层按 **快壳（60ms `scale 0.95→1`）+ 慢芯（25ms 错峰柔焦）** 弹出；备注改写采纳/撤销采用**聚光灯降噪 + 词级 FLIP 重排**。 |
| **右侧 IDE / Canvas / Diff / 后台 Work 面板切换** | 支付卡 2×2 共享投影 (`f660–724`) + Pro Plan 胶囊 (`f1261–1285`) | 顶部模式胶囊用 **`T=280ms, bounce=0.12`**；对话内 Work 卡片展开至右侧面板优先用 **`layoutId` 共享投影**（内联 `borderRadius` 防畸变）；面板内切页用 **`blur(4px) + scale(0.985→1) + ±8px` 方向微移（160–200ms）**。 |
| **Mobile Web / App 触控与手势层** | Weather 1:1 拖拽 (`f825–963`) + Apple WWDC18/25 流体手势 | 侧边栏抽屉与右侧面板在移动端走 **Track 相 1:1 跟手（`useMotionValue` 直写 `transform`，零 React 重渲染）+ 边缘橡皮筋 `rubberband(0.55)` + Release 相速度继承与动量投影 `project(v, 0.998)`**；触控端允许稍明显弹性（`bounce: 0.15–0.20`），桌面鼠标端更克制。 |

### 2. Electron + WebGL 帧预算性能护栏

- **竞争风险**：`temporary frontend/src/App.tsx` 全屏运行 5-octave FBM `<IridescentField />`，而 Motion 的 `layout` / `layoutId` 投影在所有版本均运行于主线程；同帧叠加全屏 WebGL + 多块 `backdrop-filter: blur(20px)` + 多个子项 `filter: blur(4px)` 在 Windows 核显或 120Hz 屏上易击穿 16.7ms / 8.3ms 帧预算。
- **工程硬约束**：
  1. 在高负载布局转场/弹层动画的 `200–300ms` 窗口内，动态降低 WebGL Shader DPR 或降频更新背景帧以优先保住交互 60/120fps 满帧；
  2. `filter: blur(4px)` 仅允许用于小面积文本/胶囊且时长 `≤220ms`，严禁大面积持续模糊或父级动画 CSS 变量；
  3. 共享投影一律显式内联 `borderRadius`、文本容器使用 `layout="position"` 防拉伸畸变；
  4. 全端挂接 `prefers-reduced-motion`（保留淡变与静默语义、砍位移与模糊）及 `prefers-reduced-transparency`（毛玻璃降级高不透明实底）。

---

## 六、权威 Apple 动效 Skill 落地架构与待验证盲区

> **实施状态（已落地）**：权威 Apple 流体动效 Skill **`openo1-fluid-motion`** 已创建并安装至全局发现目录 `%USERPROFILE%\.agents\skills\openo1-fluid-motion\`，同步覆盖 **Web / React / Motion (`>=14.2`) 8 套配方**、**OpenO1 Rust + Rune 原生语义弹簧适配**（对齐当前 `PRD.md` 与 `FRONTEND_SPEC.md`）、**Desktop×Mobile 流体手势与帧预算护栏**，以及可执行脚本 `scripts/spring_math.py` 与 `scripts/audit_motion_60fps.py`（Playwright + Chromium + FFmpeg + OpenCV/SciPy 60fps 逐帧体检）。

### 1. 三层合成架构（已落地实现）

1. **底座护栏层**：吸收 `emil/apple-design`、`emil/interrupt-ui`、`emil/gestures`、`ibelick/fixing-motion-performance` 与 `dickwu/apple-design-skill` 的 Liquid Glass / HIG 原则（1:1 跟手、可打断性、速度继承、GPU 合成层纪律、禁 `scale(0)` / 禁 `transition: all` / 禁父级动画 CSS 变量 / 无障碍降级）。
2. **视频基准 Token 与 5 处硬覆写表**：
   - `spring.pill`: `{ perceptualDuration: 0.29, bounce: 0.12 }`
   - `spring.surface`: `{ perceptualDuration: 0.30, bounce: 0 }`
   - `spring.impact`: `{ perceptualDuration: 0.39, bounce: 0.32 }`
   - `spring.shake`: `{ stiffness: 2200, damping: 18, velocity: -1200 }`
   - `press.tap`: `scale(0.97)`
   - `blur.swap`: `{ radius: '4px', outMs: 130, inDelayMs: 65, inMs: 150 }`
   - 显式声明覆写第四节 A 的 5 处冲突，并明确禁用本机 `frontend-design-review` L42 动效条款。
3. **8 套即插即用 React/Motion 配方 + 60fps 自动化抽帧体检闭环**：封装 `BlurSwapText`、`NumberRoller`、`DiffMorphText`、`SharedSurfaceList`、`FastShellPopover`、`SourceDropInkStream`、`SpotlightWordFlip`、`FrostedCarryFolder`，并配套 Electron/Playwright + FFmpeg 抽帧自检脚本。

### 2. 后续实机原型阶段待验证的 4 项盲区

1. **30% / 70% 中途极速强打断压测**：参考视频多为完整单次播放；需在原型阶段对 `BlurSwapText`（含 `+67ms` 延迟窗）与 `FastShellPopover`（含 30ms 子项错峰）做极速连点反向打断压测，防止 `AnimatePresence` 残留双节点。
2. **Windows 核显 / 120Hz 下 WebGL + `backdrop-filter` + `blur(4px)` + `layoutId` 实机帧率基准测试**。
3. **微音效（SFX）与触觉反馈（Haptics）取舍**：参考视频无音轨；需在产品定稿时确定桌面端是否默认静默仅提供可选极轻点击音效，以及移动端 Haptics 触发策略。
4. **Kyoto 预留引用槽防换行抖动排版算法**：需在工程原型中独立设计并验证行内空槽占位与胶囊展开平滑重排方案。
