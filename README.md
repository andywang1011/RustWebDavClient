# WebDAV Client (Rust + cpui)

基于 [saguiitay/WebDAVClient](https://github.com/saguiitay/WebDAVClient) 的功能设计，用 Rust 复刻的轻量级 WebDAV 桌面客户端。图形界面使用 [DEEIX-AI/cpui](https://github.com/DEEIX-AI/cpui) 即时模式框架构建，CPU 渲染、无 GPU 依赖。

## 功能对应关系

| 上游 .NET `DavClient` | 本 Rust 实现 | 界面入口 |
| --- | --- | --- |
| `PropFindAsync` 列出集合 | `DavClient::list` (PROPFIND, Depth: 1) | 文件表格、双击进入目录 |
| `DownloadAsync` | `DavClient::download` (GET, 流式 + 进度) | 下载按钮 / 双击文件 |
| `UploadAsync` | `DavClient::upload` (PUT, 流式 + 进度) | 上传按钮 / 拖放文件 |
| `CreateDir` | `DavClient::mkdir` (MKCOL) | 新建文件夹 |
| `DeleteFile` | `DavClient::delete` (DELETE) | 删除（二次确认） |
| `MoveFile` / `MoveFolder` | `DavClient::move_to` (MOVE) | 重命名 |
| `CopyFile` / `CopyFolder` | `DavClient::copy` (COPY) | 协议 API（保留） |
| `GetServerOptions` | `DavClient::capabilities` (OPTIONS) | 协议 API（保留） |
| 匿名 / Basic / Bearer 认证 | `AuthKind` | 连接页认证方式选择 |
| `WebDAVException` | `DavError` | 状态栏与提示 |

## 项目结构

```
WebDavClient/
├── Cargo.toml                  # 依赖与发行配置（edition 2024, MSRV 1.89）
├── README.md
├── .gitignore
├── assets/
│   ├── app.ico                 # 程序图标（6 个 PNG 图层，24～256px），由 build.rs 嵌入 exe
│   ├── app.png                 # 窗口/任务栏图标（48×48 图层）
│   └── tray.png                # 托盘图标资源（32×32 图层），待 UI 重构阶段接入
└── src/
    ├── main.rs                 # 入口：主题、窗口选项、启动 App
    ├── app.rs                  # App trait 实现：服务列表、配置表单、浏览器、菜单、对话框、状态轮询
    ├── config.rs               # 服务配置 JSON 持久化（迁移、稳定 id、盘符分配）
    ├── diag.rs                 # GUI 子系统诊断：错误弹窗 + app.log
    ├── worker.rs               # 后台线程 + mpsc 任务/事件通道 + Waker 唤醒
    ├── ui/
    │   ├── mod.rs
    │   └── theme.rs            # 清爽主题：Slate 灰阶 + 单一蓝色强调色
    ├── mount/                  # 网络磁盘后端（WinFsp 部分由 feature = "winfsp" 隔离）
    │   ├── mod.rs              # run_mount 状态生命周期、spawn_mount / unmount 控制、按 feature 分发
    │   ├── status.rs           # 状态文件读写、心跳、PID 真伪校验、stale 清理
    │   ├── winfsp.rs           # WinFsp 文件系统：目录枚举、Range GET、spool 写回
    │   └── writeback.rs        # 写回失败队列、日志与指数退避重试
    └── webdav/
        ├── mod.rs              # 模块导出
        ├── client.rs           # PROPFIND / GET / PUT / MKCOL / DELETE / COPY / MOVE / OPTIONS
        ├── error.rs            # 带语义的 DavError 与 From 转换
        ├── model.rs            # ConnectionProfile / AuthKind / DavItem
        ├── path.rs             # 路径规范化、百分号编码、父子路径计算
        └── xml.rs              # RFC 4918 multistatus 解析（按 local name 匹配命名空间）
```

## 程序图标

图标由用户提供（`favicon_multi.ico`），图案为红色地球（远程 WebDAV 服务）+ 黑色服务器机架（本地挂载），契合「多服务管理台 + 网络磁盘」的定位。三个用途共用同一图标：

| 资源 | 用途 | 接入方式 |
| --- | --- | --- |
| `assets/app.ico` | **程序图标**（资源管理器、任务管理器） | `build.rs` 调用 SDK 的 `rc.exe` + `cvtres.exe` 生成 COFF 对象并链接进 exe，含 6 个尺寸图层（24/32/48/64/128/256px） |
| `assets/app.png` | **任务栏 / 窗口图标** | 48×48 图层，`main.rs` 在启动时经 `Options::icon(Bitmap)` 交给 cpui |
| `assets/tray.png` | **托盘图标**（预留） | 32×32 图层，供 UI 重构阶段接入 `Shell_NotifyIcon` |

程序图标在 GNU 与 MSVC 两条工具链下都会嵌入：GNU 侧通过 self-contained 的 ld 链接 `cvtres` 产出的 COFF 对象（已实测）。若构建机未安装 Windows SDK / VS Build Tools 的资源工具，`build.rs` 会打印警告并跳过嵌入，其余功能不受影响。

## 关键实现

### 1. 线程模型（不阻塞 UI）

cpui 是即时模式框架，界面是状态的纯函数。所有网络 I/O 在单个 `webdav-worker` 线程上执行：

```
UI 提交 Job ──mpsc──> Worker 线程 ──send(Event)──> mpsc ──> Waker::wake()
                                                             │
                    下一帧 App::ui 开头 drain 事件并更新状态 <─┘
```

`Worker` 持有 `Sender<Job>` / `Receiver<Event>`，UI 侧不共享任何可变内存，无需 `Arc<Mutex<…>>`。cpui 0.1.3 没有 `App::update` 钩子，因此 worker 在首帧用 `ui.waker()` 初始化。

### 2. WebDAV 路径与 XML

- 远端路径统一规范化为 `/a/b` 形式，输出时用 `percent-encoding` 仅编码保留字符，`/` 保持原样。
- PROPFIND 响应按元素 local name 解析，兼容 `d:` / `D:` / 默认命名空间；`href` 经 URL 解码后转换为相对于集合根目录的路径。
- 列表结果过滤掉集合自身，按“目录优先 + 名称排序”呈现。

### 3. 传输与进度

- 下载：`GET` 响应式流式读取 64 KiB 缓冲区，逐块写文件并上报 `(done, total)`。
- 上传：≤ 32 MiB 读取到内存以获得精确进度；更大文件用 `reqwest::blocking::Body::from(File)` 流式发送，避免 OOM。
- 进度事件携带单调 `id`，UI 只接受与当前传输匹配的事件。

### 4. 界面风格

- Slate 灰阶基底 + 单一蓝色强调色，圆角 8px，字号 14px。
- 启动即进入**服务列表**：表格列 = 名称 / 地址 / 自动挂载开关 / 盘符 / 状态徽章 / 操作；空列表显示添加引导。
- 配置页为居中卡片（含认证、盘符下拉、自动挂载开关）；浏览器为“工具栏 + 筛选行 + 文件表格 + 状态栏”四层布局。
- 文件操作提供工具栏、右键菜单两条路径；删除服务与文件均有二次确认。
- 系统文件对话框异步选取上传/下载路径；支持直接拖放文件到窗口上传。

## 构建与运行

```bash
# 需要 Rust >= 1.89（edition 2024）
cargo fmt --check
cargo clippy --all-targets
cargo test
cargo run --release
```

Windows 上若使用 MSVC 工具链，需先安装 Visual Studio Build Tools 的「C++ 构建工具」工作负载；也可使用 `x86_64-pc-windows-gnu` 工具链配合 MinGW-w64。

程序以 **GUI 子系统**链接，直接双击或从资源管理器启动时不会出现控制台窗口。启动/挂载失败会弹出错误对话框，运行信息写入 `%TEMP%\webdav-client-spool\app.log`；`cargo test` 仍保留控制台子系统，测试输出不受影响。

## 多服务管理台

启动后主界面是已保存的 WebDAV 服务列表，配置存「意图」（`%APPDATA%/WebDAVClient/connections.json`），状态文件存「现状」（`%TEMP%/webdav-client-spool/mounts/<id>.json`），挂载进程全权写现状，GUI 只读。

| 操作 | 行为 |
| --- | --- |
| 添加服务 | 工具栏「添加服务」或空列表引导；填写地址/认证/名称，选择盘符，可勾选自动挂载 |
| 配置 | 行内「配置」打开表单；盘符下拉自动过滤系统占用和其他服务已配置的盘符 |
| 浏览 | 行内「浏览」进入文件浏览器；「服务列表」按钮或菜单可原路返回并高亮来源服务 |
| 挂载 / 卸载 | 行内按钮。卸载通过终止挂载进程实现，WinFsp 随进程退出自动卸载；强杀不会丢写回数据（`pending.json` 会恢复） |
| 删除 | 二次确认；若服务已挂载会先卸载再删配置 |
| 自动挂载开关 | 行内 switch 即时写回配置。启动 GUI 时自动挂载；开机场景需配合计划任务使用 `--autostart`（见下节） |
| 开机挂载开关 | 工具栏的全局 switch（标签「开机挂载」），控制任务计划/Run 项的创建与删除。状态取自配置的 `autostart_enabled`，默认关闭；**打开程序不会自动创建任务**，只有切换开关才注册/卸载。提示简化为「开机自动挂载---启用」/「开机自动挂载---取消」，详细后端信息不显示在状态栏 |

状态徽章来自状态文件（每 5 秒心跳 + PID/创建时间防复用校验）：`已挂载` / `启动中` / `挂载失败（含原因）` / `未挂载` / `服务器不可达`。GUI 每秒扫描一次，崩溃后最多 15 秒自动判定；「刷新状态」立即重扫并重新探测各服务可达性。挂载失败后进程退出，错误文本会保留在界面内存中，直到点「刷新状态」才清除。

挂载前做三级盘符冲突检测：**其他服务配置 → 其他挂载状态 → 系统占用**，任一冲突则拒绝并提示。编辑已挂载服务的盘符后保存，会自动卸载旧盘符并按新盘符重挂。

配置中的凭据以明文保存，仅适合本机受信任环境；生产使用建议接入系统凭据管理器。

## 开机自动挂载（`--autostart`）

`auto_mount` 只是「需要挂载」的意图，程序本身不会开机自启。要让系统重启后自动挂载，有两种等价方式（普通权限用户即可，不需要管理员）：

1. **推荐：服务列表页工具栏的「开机挂载」switch**。打开 = 注册登录自启，关闭 = 删除；状态持久化在配置的 `autostart_enabled`，默认关闭。启动程序**不会**自动注册，只有手动切换开关才会写系统。状态栏只显示「开机自动挂载---启用」或「开机自动挂载---取消」，详细后端信息不展示；注册失败时开关自动弹回原位并提示简短原因。
2. **命令行**（便于脚本化/验证）：

```powershell
.\scripts\build-winfsp.ps1                            # 默认 Release，产物在 target\release
.\target\release\webdav-client.exe --install-task     # 注册/覆盖
.\target\release\webdav-client.exe --uninstall-task   # 删除
```

安装采用**双轨策略**：

1. 优先用 Windows 任务计划程序 COM 接口（`ITaskService`）注册名为 `WebDAV Client AutoMount` 的「登录时」任务；触发器的 `<UserId>` 明确写为当前用户（`DOMAIN\NAME`），这是普通权限注册成功的关键——未指定用户的 LogonTrigger 表示「任何用户」，需要管理员权限；
2. 仅当计划任务服务整体不可用时，才降级写入当前用户的 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 启动项。本机拦截 `schtasks.exe` 不影响此路径，因为程序不再启动子进程。

两条路都指向**当前运行的 exe** + `--autostart`（重建或移动程序后重跑一次即可同步路径），都**不需要设置延迟**——编排进程自己会等网络就绪。弹窗会明确告知实际用了哪种方式；`--uninstall-task` 会同时清理两处。构建脚本默认 Release，与上面示例一致；需要快速调试时可用 `-DebugBuild`，此时启动项会指向当时运行的 `target\debug` 中的 exe。无论哪种配置，DLL 都需与 exe 同目录。

> 本机实测：早期 COM 注册返回 `0x80070005` 并降级到 Run 项，根因是 LogonTrigger 未指定 `<UserId>`（等于「任何用户」）。补上当前用户限定后，`--install-task` 直接通过 COM 创建/覆盖计划任务，Run 项保持为空；`--uninstall-task` 能删除，重复安装仍为 `Ready`。普通权限下可在「任务计划程序库」看到 `WebDAV Client AutoMount`。

`--autostart` 启动一个无窗口进程：不弹窗、不进 GUI，只写 `%TEMP%\webdav-client-spool\autostart.log`（JSONL，每行含 `ts/event/id/attempt/pid/message`）。流程：

| 阶段 | 行为 |
| --- | --- |
| 单实例 | `Local\WebDavClient-AutoStart` 命名 Mutex，重复启动立即退出 |
| 筛选 | 只处理 `auto_mount=true` 的服务，空列表直接退出 |
| 网络探测 | 每服务独立线程，6 秒短超时的 WebDAV PROPFIND 握手（不是单纯 TCP 通） |
| 退避重试 | 5→10→20→40→60s 封顶，总预算 10 分钟 |
| 幂等 | 已有 live 的 `mounted`/`starting` 状态则跳过，不重复挂载 |
| 盘符冲突 | 复用 GUI 的三级检测：其他服务配置 → 其他挂载 → 系统占用 |
| 拉起确认 | 复用 `spawn_mount`，轮询状态文件最多 30 秒确认 `mounted` |

编排进程处理完所有服务即退出（退出码恒为 0）；失败信息写入日志与状态文件，由 GUI 展示。

> 注意：`DavClient::connect()` 的 HTTP 超时是 120 秒，不适合开机探测；`--autostart` 走 `DavClient::probe()` 的短超时入口。

## 验证记录（2026-12-05）

- 默认构建：`cargo fmt --check` 通过；`cargo clippy --all-targets -D warnings` 0 警告；`cargo test` **44/44** 通过（含 2 个 cpui 离屏渲染测试）。
- WinFsp 构建：`scripts/build-winfsp.ps1 test`（默认 Release）**47/47** 通过；clippy 0 警告；默认 `build` 产出的 release exe 与 DLL 复制通过。
- 自动挂载验证：不可达地址实测退避 5s→10s→20s，第二个实例被单实例保护拒绝（日志 `skip`）；真实服务实测 `probe_ok → spawned → mounted → finish`，状态文件 `state=mounted`，Y: 盘可访问。
- UI 状态验证：服务列表、空列表引导、配置表单、状态徽章均有离屏渲染测试覆盖；三级盘符冲突检测与失败状态保留有单测覆盖。
- 冒烟测试：GUI 持续运行无崩溃；`--mount Z:` 在无已保存连接时弹窗报错并退出；exe 的 PE 子系统为 GUI（2），启动无控制台窗口。
- 写回可靠性：X 盘实测创建/写入/回读/重命名/删除成功；失败后 spool 保留并进入重试队列，日志与弹窗上报路径已接通。
- 启动注册：修复 LogonTrigger 用户限定后，普通权限 `--install-task` 通过 COM 创建 `WebDAV Client AutoMount`（State=Ready，Run 项为空），`--uninstall-task` 可删除并重建。
- 开机开关：状态存 `Config::autostart_enabled`（`#[serde(default)]`，默认关闭），GUI 启动不查系统、不创建任务；工具栏全局 switch 切换时才调用注册/卸载。实测删除任务后启动 GUI 仍为 `<none>`，注册/卸载链路分别产出 `Ready` / `<none>`。默认 `cargo test` 46/46，WinFsp Release 49/49。
- 自动挂载确认：确认阶段校验状态文件的 `pid` 必须等于本次 `spawn_mount` 返回的 PID，且心跳新鲜；`mounted` 还要求进程存活，`failed` 允许进程已退出。实机复测 `spawned` / `mounted` / 状态文件 / 进程 PID 四者一致。

## 可选：映射为网络磁盘（实验性）

代码已加入 WinFsp 网络磁盘后端（支持读写），使用 Cargo feature 隔离，默认构建不受影响：

```powershell
# 前置：WinFsp 驱动 + VS Build Tools（C++ 构建工具 + Windows 11 SDK）
.\scripts\build-winfsp.ps1                                              # 默认 Release，产物在 target\release
# .\scripts\build-winfsp.ps1 -DebugBuild                      # 调试构建（target\debug）
.\target\release\webdav-client.exe --mount X:                          # 最后保存的连接
.\target\release\webdav-client.exe --mount X: --profile svc_a1b2c3     # 按服务 id 精确挂载
```

`--mount X:` 使用图形界面里最后保存的连接；加 `--profile <id>` 则按服务 id 精确选择（`id` 可在 `%APPDATA%\WebDAVClient\connections.json` 查看）。盘符由 WinFsp 在当前用户会话中创建，进程结束即卸载。

**挂载状态文件**：挂载进程会在 `%TEMP%\webdav-client-spool\mounts\<id>.json` 写出状态并每 5 秒刷新心跳，状态为 `starting → mounted`，失败则写 `failed` 与错误原因：

```json
{ "profile_id": "svc_a1b2c3", "drive": "X:", "pid": 12345, "state": "mounted",
  "error": null, "heartbeat": 1796448708, "started_at": 1796448700 }
```

文件系统启动成功后状态才转为 `mounted`；进程退出后心跳停止并残留文件，GUI 扫描以「心跳过期 > 15s + PID 不存活 + 创建时间不符」判定为 stale 并清理。可用 `scripts/test-mount-status.ps1` 复现完整的状态与心跳验证：

```powershell
.\scripts\test-mount-status.ps1 -Drive X: -HeartbeatSeconds 8
```

阶段 7 实机复测通过：`state=mounted`、状态 PID 与进程一致、心跳 8 秒内前进 5 秒、强杀进程后等待 16 秒心跳不再变化（stale 判定成立）。

当前支持：目录浏览（PROPFIND Depth:1 + 元数据缓存）、文件读取（Range GET）、新建文件/文件夹、写入并 PUT 写回、删除、重命名、缓存失效。写入采用本地 spool（`%TEMP%\webdav-client-spool`），关闭句柄时上传；这样能兼容 Windows 应用常见的「打开 → 写入 → 关闭 → 改名覆盖」流程。

写回失败处理（不会静默丢数据）：

- `flush` 失败时把 `DavError` 映射为 NTSTATUS 回传调用进程，应用会立即看到 I/O 错误。
- `cleanup` 无法向 Windows 返回错误，因此失败时**保留 spool 文件**，写入 `pending.json` 并弹出一次（同一路径 5 分钟节流）提示；`%TEMP%\webdav-client-spool\writeback.log` 以 JSON 行记录每次失败与重试。
- 后台线程每 2 秒检查队列，按 5s → 10s → 20s → 40s → 80s → 160s → 300s 指数退避重试，成功后清缓存并删除 spool。进程重启会从 `pending.json` 恢复队列。
- 重试前若发现 spool 文件内容变化，重置退避并重新计时，避免上传半截数据；远端文件被删除时取消对应待重试项。

**可复现的故障注入测试**：挂载进程读取 `WEBDAV_WRITEBACK_FAIL_SECONDS=N`，启动后 N 秒内所有 PUT 会被强制失败（正常使用时无此环境变量则无影响）。`scripts/test-writeback.ps1` 用它模拟服务器不可达：

```powershell
.\scripts\test-writeback.ps1 -FailSeconds 20 -WaitTimeoutSeconds 120
```

脚本会启动挂载 → 写入临时文件 → 检查 spool/pending → 等待自动重试 → 回读校验 → 打印 `writeback.log`，最后停止进程并删除测试文件。实测输出：失败 3 次（含 cleanup 与两次重试），第 35 秒重试成功，回读一致。

构建脚本会把 `winfsp-x64.dll` 复制到可执行文件同目录（运行时依赖它）。若要把 exe 复制到别处运行，必须连同该 DLL 一起复制。

前置条件：

1. 安装 WinFsp（Core 组件即可，安装驱动需管理员）。
2. 安装 VS Build Tools 的「C++ 构建工具」**和 Windows 11 SDK**；缺 SDK 时 `link.exe` 会报找不到 `kernel32.lib`。`winfsp-sys` 的构建脚本只支持 `msvc` 与 `gnu-llvm`，不支持 gnu-gcc。
3. `winfsp-sys` 依赖 `bindgen`，构建期需要 `libclang.dll`。可从 PyPI 的 `libclang` wheel 中取出 `clang/native/libclang.dll`，放到 `%LOCALAPPDATA%\WebDavClient\libclang\libclang.dll`；脚本会自动设置 `LIBCLANG_PATH`。
4. 构建脚本直接设置 MSVC 的 `PATH` / `INCLUDE` / `LIB`，**不需要**把 rustup 默认工具链切到 MSVC，也不依赖 VS DevShell；默认构建仍使用 GNU 工具链。`winfsp-sys` 使用 crate 内置的 WinFsp 头文件与导入库，无需安装 WinFsp SDK。
5. 启用该 feature 后，二进制依赖 GPL-3.0 的 `winfsp-rs` 与 WinFsp，授权义务与默认 MIT 构建不同；闭源分发需评估商业授权。

## 已知限制

- 未实现 RFC 4918 锁（LOCK / UNLOCK）与 RFC 6578 集合同步——上游库的这些功能尚未映射到 GUI。
- 网络磁盘写入没有 ETag 条件写与冲突检测；同一路径并发写入采用「后写覆盖」，且不保留时间戳/ACL/备用数据流。
- 未实现断点续传下载（Range 请求）和带条件头的写入。
- 未实现 Windows 集成认证（NTLM/Negotiate），仅匿名 / Basic / Bearer。
- COPY 已实现协议层，但未暴露为界面操作。
- 连接配置中的密码/令牌为明文存储，见上文说明。
