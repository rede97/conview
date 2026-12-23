# ConView

A lightweight, CPU-rendered Windows terminal for persistent [OpenConsole](https://github.com/rede97/openconsole-rs) sessions. Close the window, leave the process running, and attach again when you need it.

ConView 是面向长期运行的 Shell、TUI 和 Agent 的单窗口客户端。关闭窗口只断开连接，宿主继续维护当前屏幕和应用进程。重新接入不会重启命令。无需 WebView、`conpty.dll`、常驻图形界面或 [ReConsole](https://github.com/rede97/ReConsole) 服务。

## 快速开始

独立客户端需要在同一可信目录放置 `conview.exe` 与**支持 `--persistent` 的 `OpenConsole.exe`**。使用 [ReConsole](https://github.com/rede97/ReConsole) 的 `reconsole-tty-windows-x64.zip` 或 `reconsole-tty-windows-arm64.zip`，架构与客户端一致。解压时保留 `LICENSE-Microsoft-Terminal`。不需要安装服务。系统 ConPTY 和新版 openconsole-rs 默认构建的同名文件都不能托管会话，不要替换系统文件。

```cmd
conview start work -- cmd.exe /d /q
```

在窗口里输入 `set MARK=alive`，关闭窗口或按 **Ctrl+]**，再执行：

```cmd
conview attach work
```

输入 `echo %MARK%`，原来的 Shell 仍会输出 `alive`。要结束会话，请在 Shell 中执行 `exit`，或使用同目录的可选工具 `openconsole-cli kill work`。最后一个控制台进程退出后，会话和内存历史随之消失。不能跨注销、重启或宿主退出恢复。

## 从源码构建

Windows x64 或 ARM64、Rust stable（MSVC，2024 edition）、Git。构建客户端只需 Rust 工具链和 Windows 链接环境，不编译宿主。首次构建需要从 GitHub 和 crates.io 获取依赖。

```cmd
git clone https://github.com/rede97/conview.git
cd conview
cargo build --release --locked
```

产物为 `target\release\conview.exe`。把上述持久宿主放到同目录即可。也可以在 Git Bash 下用本地宿主包生成 `target/dist/conview-windows-x64.zip`（或 ARM64）。脚本不下载宿主；传入可信来源的 ZIP SHA-256，例如同一版本 `SHA256SUMS` 中对应的值。若尚无发布包，可先在 ReConsole 源码根目录运行 `bash packaging/windows/host.sh x64`，然后使用其 `target/dist` 下的本地产物。

```bash
bash tools/package.sh /path/to/reconsole-tty-windows-x64.zip "$HOST_SHA256"
```

ReConsole 0.1.0 的独立宿主包使用 openconsole-rs v0.1.0。**要使用彩色历史分页和活动提示，需直连支持这些协商能力的宿主**；旧宿主只提供其原有能力。若要从源码构建，把 `openconsole-rs`（内核）和 `reconsole-openconsole`（持久宿主和 v1 协议）两份工作树与 ConView 并排放置。安装 Windows SDK、目标架构的 MSVC C++ 工具并从 ConView 根目录执行：

```cmd
git -C ..\openconsole-rs submodule update --init --checkout -- terminal
cargo build --release --locked --manifest-path ..\reconsole-openconsole\Cargo.toml -p openconsole-rs-host --target-dir target\persistent
copy /Y target\persistent\release\OpenConsole.exe target\release\
copy /Y ..\openconsole-rs\LICENSE-Microsoft-Terminal target\release\
cd target\release
conview start work -- cmd.exe /d /q
```

开发检查：`cargo fmt --check`、`cargo test --release --locked`。测试覆盖终端增量帧、主备屏、同步输出、滚动、字形边界、文本选择、输入法和查找。

## 可选：接入 ReConsole SDK 注册会话

`sdk/Cargo.toml` 是隔离的 SDK 构建入口，共用相同窗口、输入和渲染代码。开发版 SDK 源码位于 `..\console_test\crates\reconsole`（ReConsole 检出目录名为 `console_test`），标准客户端和组合版不依赖该路径。SDK 版也需要相邻的持久版 `OpenConsole.exe`。从 ConView 根目录执行：

```cmd
cargo build --release --locked --manifest-path sdk\Cargo.toml
copy /Y target\release\OpenConsole.exe sdk\target\release\
cd sdk\target\release
conview start work --runtime projects --history 1MiB -- cmd.exe /d
conview attach work --runtime projects
```

先关掉第一个窗口再接回。`--runtime NAME` 只访问对应的 SDK 注册空间，不能与 `--namespace` 或 `--key-file` 混用。SDK 保存工作目录、程序和参数并管理凭据，**不要在参数内传入秘密**。`start` 只创建新注册，`attach` 不启动程序。退出程序后需由注册管理方显式调用 `Session::forget` 才能重用名字；关窗只分离。

SDK 0.1 的交互流是原始 VT。`--history` 设置宿主预算，不会让该流提供跨连接的历史分页或活动事件。未指定 `--runtime` 时，SDK 版仍与标准客户端一样直连并协商扩展。标准版或组合版收到 `--runtime` 会报错，不会悄悄改用同名直连会话。

## 独立图形宿主 openconsole-cpui.exe

这是另一种构建，不替换 `conview.exe`。按上节源码构建要求准备 `openconsole-rs` 和 `reconsole-openconsole`。组合版将独立的持久宿主与本地窗口链接到同一份 `openconsole-rs-core`，不依赖外置宿主包即可自托管。从 ConView 根目录构建：

```cmd
cargo build --release --locked --manifest-path openconsole-cpui\Cargo.toml
cd openconsole-cpui\target\release
openconsole-cpui
openconsole-cpui --width 100 --height 32 -- cmd.exe /d
openconsole-cpui node.exe --version
openconsole-cpui start work --history 1MiB -- cmd.exe /d
openconsole-cpui attach work
```

- 直接启动：无参数默认 `cmd.exe`，支持隐式命令或 `-- PROGRAM ...`。本机 ConDrv 与 CPUI 窗口在同一进程，直接读取原生单元格、样式和光标，不启动第二个宿主，不解析第二份 VT。关窗关闭该控制台，`Ctrl+]` 发送给应用。`--` 也可消除名为 `start`、`attach` 的程序与子命令的歧义。
- 托管：`start` 用自身的 `--persistent` 模式创建独立后台进程；`attach` 也可连接同目录既有的 `OpenConsole.exe`。两者共享 ConView 的命名空间、凭据、回滚、字体、选择、查找和任务栏提示。只要使用组合版启动和连接，就不依赖其他程序文件。关窗或 `Ctrl+]` 仅分离。旧版 SDK 仅信任名为 `OpenConsole.exe` 的宿主，连接组合版托管的会话请使用组合版或新版 SDK。
- 无头：`--persistent NAME ... -- PROGRAM` 直接托管，`--headless` 走原有 ConPTY 入口，均不创建 CPUI 窗口。微软 `conpty.dll` 固定启动同目录 `OpenConsole.exe`，要验证组合版可在**独立应用目录**将其复制为此文件名；不要替换系统文件。`-ForceV1` 和 `-Embedding` 不提供旧版控制台或系统 COM 接管。
- 发布组合版时一并保留本仓库许可、NOTICE 及 openconsole-rs 的 `LICENSE-Microsoft-Terminal`。

## 使用与安全

```cmd
conview start coding --namespace dev --history 256KiB --key-file "%LOCALAPPDATA%\coding.rckey" -- omp.exe
conview attach coding --namespace dev --key-file "%LOCALAPPDATA%\coding.rckey" --font "Consolas, 'JetBrainsMono NF', 微软雅黑" --font-size 16
```

第一条命令需要已安装 `omp.exe`，也可以替换为其他程序。两条命令之间先关闭窗口；每个会话同时只允许一个交互连接。

- `start` 创建独立宿主，`attach` 连接已有宿主。每个窗口只接入一个会话。`--namespace` 默认为 `default`，仅用于分组，不是访问凭据。默认直连宿主 v1 管道，不创建或读取 ReConsole SDK 的会话注册记录；命名空间和会话名本身不能代替密钥。
- 默认信任同用户、同登录会话、同完整性级别的本机进程。可选 `--key-file` 使用当前用户的 Windows DPAPI 凭据；创建时指定可信目录中尚不存在的文件，重连时使用原文件。不要提交凭据或通过命令行传明文密钥。能够读取密钥的同用户程序也可能解密它。**终端输入等同于以会话用户身份执行命令。** 不提供远程监听。
- `--history` 在启动时设置宿主内存预算，默认关闭。新版宿主开启历史后，重连先显示当前屏幕，不等待历史下载。向上滚动或拖动滚动条才按需请求更早的主屏行，包括窗口关闭期间的输出。回看时新输出不会把你拉回底部；被宿主淘汰的历史会提示截断。备用屏不混入主屏回滚。
- 历史行保留索引色、真彩色、背景、粗体、暗淡、斜体、反色、闪烁、删除线、上划线和彩色下划线。窗口失焦时闪烁文字保持可见。索引色使用当前主题，不恢复自定义调色板或超链接。历史页不重放旧 VT；只提供文本的宿主仍可回看。
- 每页最多 128 行，窗口缓存最近浏览位置附近的最多 512 行，正文与样式软预算合计 1 MiB（优先保留可见行）。查找、全选和复制只访问当前连续加载的内容，不会自动下载整份历史。复制为纯文本，软换行拼接。历史按记录时的物理行显示，窗口变窄时用 `Shift+←` / `Shift+→` 横移查看旧行。
- 旧版宿主或 `--history 0` 使用本次连接最多 128 行的本地回滚，关窗后不保留。
- `CSI 2 J` 只清当前屏幕，`CSI 3 J` 清除主屏回滚。支持后者的 `clear` 和 `cmd.exe` 的 `cls` 清屏后不能再向上滚到旧内容。备用屏内清除不影响主屏回滚。清屏不是安全擦除：显式开启的宿主历史导出仍按预算保留记录。
- 使用 VS Code Dark+ 配色。`--font` 按顺序指定已安装字体族，缺字时回退。默认使用 Consolas、JetBrainsMono NF、Microsoft YaHei，不捆绑字体。`--font-size` 为 8–36 逻辑像素，默认 16。窗口大小决定应用的字符网格。

| 操作 | 鼠标或快捷键 |
| --- | --- |
| 选择 | 拖选、双击选词、三击选行，`Ctrl+Shift+A` 全选。应用接管鼠标时按住 Shift 可本地选择。 |
| 复制与粘贴 | 右键菜单；`Ctrl+Shift+C` 复制，`Ctrl+V` 或 `Ctrl+Shift+V` 粘贴。`Ctrl+C` 有选区时复制，没选区时发给程序。 |
| 查找 | `Ctrl+Shift+F` 打开，不区分大小写的字面量搜索。Enter / Shift+Enter 循环定位，Esc 关闭。查找框不改变网格。 |
| 回看 | 滚轮、右侧滚动条或 Shift+PageUp / PageDown；Shift+Home / End 到开头或末尾。输入时返回实时画面。 |
| 分离 | `Ctrl+]` 或关闭窗口。 |

## 任务状态

支持状态扩展的宿主会在重连时恢复应用最后上报的状态，不要求开启 `--history`。ConView 在窗口标题、底部细条和 Windows 任务栏显示进度。关闭窗口后不留托盘进程；重连只恢复显示，不重复提醒。

- `OSC 9;4;状态;百分比`：0 清除、1 进度、2 错误、3 进行中（进度未知）、4 暂停。比如 `printf '\033]9;4;1;42\007'` 表示 42%。进度达到 100% 或清除进度不等于执行成功。
- `OSC 133;C` 开始命令，`OSC 133;D;退出码` 报告结果：0 成功、非零失败，未提供退出码仅显示已结束。需要 Shell 或应用主动上报，不能根据输出静默判断。
- 新的错误或完成状态、实时 OSC 9 / 777 通知可以提醒后台窗口，不抢焦点、不弹出应用提供的通知正文。这些状态来自终端应用，不能作为授权或自动执行操作的依据。

## 架构与许可

ConView 源自 ReConsole 的 `reconsole-view` 原型。连接模式通过 [openconsole-rs-protocol](https://crates.io/crates/openconsole-rs-protocol) 直连本机命名管道，在窗口进程中由 [Winc](https://github.com/DEEIX-AI/Winc) 的终端库解析宿主发送的 VT；组合版本地模式直接使用原生屏幕。两者共享输入编码、文字处理和 [CPUI](https://github.com/DEEIX-AI/cpui) 绘制代码，不启动 Winc 编辑器或 `winc-pty` 辅助进程。

ConView is free software licensed under the **GNU General Public License, version 3 or (at your option) any later version** (`GPL-3.0-or-later`). It is provided without warranty. See [LICENSE](LICENSE).

ConView 与 Winc 当前的项目许可一致。当前依赖仍固定在 Apache-2.0 许可的 [Winc v0.1.970](https://github.com/DEEIX-AI/Winc/tree/v0.1.970/crates/winc-pty)，网格、块元素和 Powerline 绘制改编自同一版本的[终端视图](https://github.com/DEEIX-AI/Winc/tree/v0.1.970/crates/winc-app/src/view/terminal)。保留第三方 [NOTICE](NOTICE) 和 [Apache-2.0 许可](LICENSE-Apache-2.0)。持久宿主由独立项目构建，打包时保留其许可。