# Windows 桌面热重载

改界面时双击仓库根目录的 [OpenO1-Dev.cmd](../OpenO1-Dev.cmd)，等开发窗口打开，编辑 `apps/desktop/src/` 下的源码并保存。关闭开发窗口或在启动终端按 `Ctrl+C` 即可结束这次开发。平时使用 [OpenO1.cmd](../OpenO1.cmd)。

**原地更新能保留未发送的草稿，自动重启会丢弃草稿。** 改动数据结构、启动代码或多个模块前，请先保存重要输入。开发窗口连接真实的 `openo1d`，发消息、启动 Work 和审批都会实际生效。需要隔离时请使用单独的数据目录。

## 启动

在仓库根目录打开 PowerShell，按需要选一条命令。

```powershell
# 默认模式，与双击相同
.\OpenO1-Dev.cmd

# 使用独立的真实数据目录，首次打开时需要单独配置模型
.\dev-desktop.ps1 -DataDir 'D:\OpenO1 Dev'

# 兼容模式，保存后自动重建并启动桌面窗口，无需 dx
.\OpenO1-Dev.cmd -Mode restart

# 端口有冲突或可用内存较少时
.\dev-desktop.ps1 -Port 18746 -Jobs 2
```

- 需要 Windows、Git、Rust 的 MSVC 工具链、Visual Studio C++ 构建工具和 Windows SDK。已验证的组合为 Windows x64、Rust/Cargo 1.100.1、`x86_64-pc-windows-msvc` 和 Windows PowerShell 5.1。首次安装需要访问 GitHub 和 Cargo 依赖源。
- 首次启动会按需编译 Rune CLI、Windows 版 dx、缺失的守护进程和开发桌面。本机首次编译 dx 约 8 分 35 秒，桌面依赖另计。工具和依赖会缓存，后续启动仍需建立本次热补丁使用的基础程序。保留启动终端即可看到进度。
- 数据目录依次取 `-DataDir`、`OPENO1_HOME`、`%USERPROFILE%\.openo1`。相对路径以仓库根目录为准。启动器复用同目录的守护进程，必要时启动一个。退出开发窗口后服务继续运行。开发入口不监听后端源码，也不会替换正在运行的服务。
- `-Port` 默认使用本机回环地址 `127.0.0.1:18745`，只供热补丁使用。守护进程端口独立。默认并行编译数取逻辑处理器数与 5 中的较小值。普通桌面按数据目录复用窗口，指定另一目录时会打开独立窗口。开发入口独立于普通桌面，同一工作树一次只运行一个开发会话。

## 保存后会发生什么

| 改动 | 默认 `hot` 模式下的行为 |
| --- | --- |
| [workdesk.rs](../apps/desktop/src/ui/workdesk.rs) 中的档位说明、视图函数内的间距、[tokens.rs](../apps/desktop/src/ui/tokens.rs) 中的配色 | 先由 Rune 校验改动。兼容时编译并加载补丁，原窗口继续运行，当前草稿、焦点和选项留在内存中。 |
| 视图文件中的类型、函数签名、影响内存布局的常量或宏 | Rune 判定需要重启时，自动重建桌面端并重新打开窗口。 |
| `main.rs`、`app/`、`api/`、`ui/adapter/`、`ui/state.rs`、依赖清单、增删文件，以及不在允许列表的其他桌面改动 | 自动重建并启动桌面端。一次保存涉及多个文件时，只要其中一个需要重启，整批就会重启。 |
| 允许列表中的界面文件暂时有语法错误 | Rune 等待修正并再次保存。编译或链接失败时检查终端错误，必要时重新启动开发入口。 |

允许尝试原地更新的文件由 [rune.toml](../apps/desktop/rune.toml) 的 `[dev].patch` 列出。Rune 会检查 Rust 语法树和跨文件引用，最后由 dx 编译、链接和加载补丁。**保存后仍有编译步骤**，兼容的界面改动可以省去桌面程序重启。热重载仅用于开发，发布给使用者的 EXE 仍需正常构建。

同一轮开发中的受控重启会尝试恢复当前页面、左右栏开合和右栏标签。[状态交接代码](../apps/desktop/src/dev_reload.rs)只序列化这四项。Work 模式与权限从本机偏好读取，普通文件编辑稿由独立的草稿目录恢复。草稿、附件、会话正文、身份标识、凭据、待发请求和审批操作均不进入重启快照。新进程重新连接真实服务，不重放任务。关闭后重新启动开发入口仍从新 Chat 开始。

## 如何确认更新成功

1. 打开 Work，选择 Boost，展开右栏并选中「更改」。临时修改 `workdesk.rs` 中 Boost 的说明文字并保存。
2. 终端里的 `rune dev: patched` 表示 Rune 已把改动同步给编译镜像。继续看 `Hot-patching: ... took ...ms` 和窗口里的实际文字，检查选中的档位和右栏是否保留。验证后还原文字并保存。
3. 出现 `restart needed` 和 `rebuilding and relaunching` 表示走了重启路径。`-Mode restart` 会显示 `watch-and-restart`，每次检测到源码改动都走重启路径。

接入时用隔离数据目录和真实窗口验证，Work 文案原地更新耗时约 4 至 5 秒，窗口进程、Chat 草稿、所选档位和右栏选择都保留。修改 `main.rs` 后窗口进程更换，布局和档位恢复，草稿清空，守护进程未更换。兼容模式也验证了保存后自动重启和恢复 Boost。耗时受机器、缓存和改动范围影响。

## 常见问题

| 现象 | 处理 |
| --- | --- |
| 双击普通入口，保存后没有变化 | 使用 `OpenO1-Dev.cmd`。开发产物放在 `apps/desktop/target/dev/`，不会同步到仓库根目录的 `OpenO1.exe`。普通构建继续使用 [build-desktop.ps1](../build-desktop.ps1)。 |
| 提示无法取得开发锁 | 先关闭已有的开发窗口或在原终端按 `Ctrl+C`。锁由系统文件句柄持有，目录中留有 `session.lock` 文件不代表仍在运行。 |
| 端口被占用 | 用 `-Port 18746` 等空闲端口重试。兼容模式无需热补丁端口。 |
| 提示 Windows 的原版 dx 存在问题 | 这是 Rune 的通用提示。入口会显式选择项目内修补过的 dx 和 `--mode hot`。直接运行 `rune dev` 在 Windows 上默认选择自动重启。 |
| 安装中断、补丁链接失败或窗口异常退出 | 修复编译报错后重新运行入口。需要继续工作时使用 `-Mode restart`。首次下载失败时检查 GitHub 和 Cargo 源。安装缺失的工具会自动重试。 |
| 守护进程没有就绪 | 检查数据目录下的 `logs/openo1d.err.log`。不要公开 `daemon.json`、完整日志或编译缓存。 |

## 工具链维护

[开发启动器](../dev-desktop.ps1) 调用 [工具安装脚本](../tools/desktop/Install-DevTools.ps1) 和 [OpenO1.ps1](../OpenO1.ps1) 的 `-DaemonOnly` 分支。Windows 作业对象只管理 Rune 及其子进程。启动器不修改系统 PATH，不更换默认工具链。会话内设置 `RUSTUP_AUTO_INSTALL=0`，阻止 dx 为估算编译进度自动安装 nightly。

- Rune CLI 读取 [桌面清单](../apps/desktop/Cargo.toml) 中的 [Rune 固定提交](https://github.com/anomalyco/rune/commit/d1bc8097ac0fc9231a1e20c6ba032f9107046232)，与框架同步。热补丁使用 `hot` 特性和独立的 `rune-hot` profile。兼容模式使用 `dev-reload`。普通构建默认关闭两者。
- dx 基于 [zcg/dioxus 的 0.7.10 固定提交](https://github.com/zcg/dioxus/commit/45e943a5b93e8e9b900c46b7be848b2b5af607d8)，应用 [Windows 补丁](../tools/desktop/dx-windows.patch)，使用锁文件并关闭遥测。补丁处理 Cargo 长参数文件、MSVC 导入库和符号保留、补丁 DLL 的线程局部存储及正常关窗退出。编译参数缓存只保留列出的构建环境字段。
- 工具安装在 `apps/desktop/target/dev-tools/`。dx 安装目录包含源码提交和补丁指纹，补丁改变后下次启动会重装。Rune 的编译镜像默认在 `%LOCALAPPDATA%\rune-dev`，若设置了 `XDG_CACHE_HOME` 则使用该目录下的 `rune-dev`。只编辑仓库源码。
- 升级 Rune 或 dx 后，重新核对正常启动、连续原地更新、结构性重启、兼容模式和关窗后的进程清理。桌面端继续保持独立工作区和真实 HTTP/SSE 边界，详见[前端规格](./FRONTEND_SPEC.md)和 [PRD §3.1](./PRD.md)。
