# WebDAV Client

基于 Rust 构建的轻量级 WebDAV 桌面客户端，支持将 WebDAV 服务映射为 Windows 网络磁盘。图形界面使用 [DEEIX-AI/cpui](https://github.com/DEEIX-AI/cpui) 即时模式框架构建，CPU 渲染、无 GPU 依赖。

## 核心功能

| 能力 | 实现 | 界面入口 |
| --- | --- | --- |
| 浏览远程目录 | `DavClient::list`（PROPFIND, Depth: 1） | 文件表格、双击进入目录 |
| 下载文件 | `DavClient::download`（GET，流式 + 进度） | 下载按钮 / 双击文件 |
| 上传文件 | `DavClient::upload`（PUT，流式 + 进度） | 上传按钮 / 拖放文件 |
| 新建文件夹 | `DavClient::mkdir`（MKCOL） | 新建文件夹 |
| 删除 | `DavClient::delete`（DELETE） | 删除（二次确认） |
| 重命名 / 移动 | `DavClient::move_to`（MOVE） | 重命名 |
| 复制 | `DavClient::copy`（COPY） | 协议 API（保留） |
| 服务探测 | `DavClient::capabilities`（OPTIONS） | 协议 API（保留） |
| 认证方式 | `AuthKind` | 连接页选择匿名 / Basic / Bearer |
| 错误处理 | `DavError` | 状态栏与提示 |
| 网络磁盘 | WinFsp 挂载 + 写回队列 | 服务卡片的「挂载 / 卸载」 |

## 项目结构

```
WebDavClient/
├── Cargo.toml                  # 依赖与发行配置（edition 2024, MSRV 1.89）
├── README.md
├── .gitignore
├── assets/
│   ├── app.ico                 # 程序图标（6 个 PNG 图层，24～256px），由 build.rs 嵌入 exe
│   ├── app.png                 # 窗口/任务栏图标（48×48 图层）
│   ├── tray.png                # 托盘图标资源（32×32 图层），待 UI 重构阶段接入
│   └── winfsp-x64.dll          # WinFsp 运行库，编译期嵌入 exe，挂载时按需释放
└── src/
    ├── main.rs                 # 入口：主题、窗口选项、启动 App
    ├── app.rs                  # App trait 实现：服务列表、配置表单、浏览器、菜单、对话框、状态轮询
    ├── config.rs               # 服务配置 JSON 持久化（迁移、稳定 id、盘符分配）
    ├── diag.rs                 # GUI 子系统诊断：错误弹窗，转发到统一日志
    ├── logging.rs              # 统一日志：exe 同目录 logs\YYYYMMDD.log，跨天轮转 + 跨进程互斥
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

| 资源                | 用途                    | 接入方式                                                                                            |
| ----------------- | --------------------- | ----------------------------------------------------------------------------------------------- |
| `assets/app.ico`  | **程序图标**（资源管理器、任务管理器） | `build.rs` 调用 SDK 的 `rc.exe` + `cvtres.exe` 生成 COFF 对象并链接进 exe，含 6 个尺寸图层（24/32/48/64/128/256px） |
| `assets/app.png`  | **任务栏 / 窗口图标**        | 48×48 图层，`main.rs` 在启动时经 `Options::icon(Bitmap)` 交给 cpui                                        |
| `assets/tray.png` | **托盘图标**（预留）          | 32×32 图层，供 UI 重构阶段接入 `Shell_NotifyIcon`                                                         |

程序图标在 GNU 与 MSVC 两条工具链下都会嵌入：GNU 侧通过 self-contained 的 ld 链接 `cvtres` 产出的 COFF 对象（已验证）。若构建机未安装 Windows SDK / VS Build Tools 的资源工具，`build.rs` 会打印警告并跳过嵌入，其余功能不受影响。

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

- Slate 灰阶基底 + 单一蓝色强调色；按钮小圆角 4px，卡片 12px 大圆角，浅边框配柔和投影。**强调色边框只用于鼠标悬停**，同时阴影扩散、背景轻微变色；按下时投影收缩。选中项仅用中性稍深的边框标识来源，不使用强调色；整体保持清爽。
- 启动即进入**服务列表**：自适应网格卡片，每个服务一张（图标 + 名称 + 状态徽章、两行地址且悬停可看完整内容、自动挂载开关、操作按钮；盘符显示在状态徽章后）；空列表显示添加引导。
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

程序以 **GUI 子系统**链接，直接双击或从资源管理器启动时不会出现控制台窗口。启动/挂载失败会弹出错误对话框，运行信息写入 **exe 同目录的 `logs\YYYYMMDD.log`**（按本地日期命名）；`cargo test` 仍保留控制台子系统，测试输出不受影响。

**错误提示**：所有提示（命令行操作结果、挂载/连接失败、写回失败）都用 cpui 的 `alert_dialog` 渲染，配色与圆角跟随主窗口主题，不再使用系统原生 MessageBox。主界面内的错误直接在窗口内弹窗；没有主窗口的路径（命令行命令、`--mount` 子进程、`--autostart` 守护、WinFsp 回调）会拉起一个独立的 `--notify` 进程显示同样的 cpui 对话框，避免在非 GUI 线程上跑事件循环。服务卡片的探测徽章会区分「用户名或密码错误」「服务器不可达」「连接失败」，不再把认证失败一概说成不可达。

**统一日志**：GUI、开机编排（`--autostart`）与各个挂载子进程都写入同一份按日期命名的日志文件，格式为 `[本地时间] [pid=进程号] [来源] 内容`，来源为 `APP` / `AUTOSTART` / `WRITEBACK`。文件名在**每次写入时按本地时钟重算且不缓存文件句柄**，长时间运行的挂载进程跨过零点会自动切到新一天的日志；写入全程用 Windows 命名 Mutex 串行化，多个进程并发写不会丢行或相互穿插。日志目录无需预先创建。

## 命令行参数

程序以 GUI 子系统链接，没有控制台；所有结果与错误通过弹窗提示，运行细节写入统一日志（见上文）。

| 参数 | 行为 | 说明 |
| --- | --- | --- |
| （无参数） | 启动图形界面（服务列表） | 默认模式 |
| `--install-task` | 注册「登录时」自启 | 优先用任务计划 COM，失败时降级为 HKCU Run 项；普通权限即可 |
| `--uninstall-task` | 删除上述自启任务 / 启动项 | 两处都清理 |
| `--autostart` | 无窗口常驻守护 | 等网络就绪后拉起所有 `auto_mount=true` 的服务，并持续守护；子进程崩溃会自动重启，由自启项调用，详见「开机自动挂载」 |
| `--mount <盘符>` | 挂载为网络磁盘 | 如 `--mount X:`；未指定 `--profile` 时使用最后保存的连接 |
| `--profile <id>` | 按服务 id 精确挂载 | 需与 `--mount` 同用，顺序不限；id 见 exe 同目录的 `connections.json` |
| `--notify <kind> <标题> <内容>` | 显示独立的 cpui 消息窗口 | 内部使用，供无主窗口的路径弹窗；`kind` 为 `info` / `error` / `warning`。用自定义 `ui.dialog()` 渲染单个「知道了」按钮（不含 Cancel）；窗口尺寸贴合对话框：宽度固定 544（对话框 512 + 两侧各 16 边距），高度按标题/内容长度估算，禁止缩放；内容过长时在对话框内滚动，Esc / 点击遮罩 / 按钮都会关闭窗口 |

**优先级**：`--notify` > `--install-task` > `--uninstall-task` > `--autostart` > `--mount` > 图形界面。同时给出多个参数时只执行优先级最高的那一个；互斥的安装/卸载同时出现时以安装为准。

**容错**：

- `--mount` 后缺盘符，或盘符位置是另一个 `--` 开关 → 视为未指定，退回图形界面。
- `--profile` 后缺 id，或值是 `--` 开关 → 忽略该 id，回退到最后保存的连接。
- 挂载路径找不到指定 id / 没有任何已保存连接 → 弹窗报错并以退出码 1 结束。
- `--autostart` 为常驻进程，正常情况下不退出；重复启动时后一实例立即退出，避免任务计划或手动调用产生多个守护。

示例：

```powershell
.\target\release\webdav-client.exe                                  # 图形界面
.\target\release\webdav-client.exe --mount X: --profile svc_a1b2c3  # 按服务挂载
.\target\release\webdav-client.exe --autostart                      # 供自启项调用
.\target\release\webdav-client.exe --install-task                   # 注册开机自启
.\target\release\webdav-client.exe --uninstall-task                 # 取消开机自启
```

## 多服务管理台

启动后主界面是已保存的 WebDAV 服务列表，配置存「意图」（exe 同目录 `connections.json`，密码/令牌 DPAPI 加密），状态文件存「现状」（`%TEMP%/webdav-client-spool/mounts/<id>.json`），挂载进程全权写现状，GUI 只读。

| 操作      | 行为                                                                                                                                                       |
| ------- | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 添加服务    | 工具栏「添加服务」或空列表引导；填写地址/认证/名称，选择盘符，可勾选自动挂载；勾选后保存会**立即挂载该服务**，并记为下次启动自动挂载                                                                                    |
| 配置      | 卡片内「配置」打开表单；盘符下拉自动过滤系统占用和其他服务已配置的盘符                                                                                                                       |
| 浏览      | 卡片内「浏览」进入文件浏览器；「服务列表」按钮或菜单可原路返回并高亮来源服务                                                                                                                    |
| 挂载 / 卸载 | 卡片内按钮。卸载通过终止挂载进程实现，WinFsp 随进程退出自动卸载；强杀不会丢写回数据（`pending.json` 会恢复）。**卸载会同时关闭该服务的「自动挂载」开关**，需重新开启才会再次自动挂载                                                                                         |
| 删除      | 二次确认；若服务已挂载会先卸载再删配置                                                                                                                                      |
| 自动挂载开关  | 卡片内 switch 即时写回配置，并立即通知守护进程增删服务；启动 GUI 时自动挂载；开机场景需配合计划任务使用 `--autostart`（见下节）                                                                                           |
| 保存新服务   | 仅对当前这一个服务生效：新服务勾选自动挂载后，保存即调用挂载；已有服务若已挂载，仅按新盘符重挂，不重复启动                                                                                                    |
| 开机挂载开关  | 工具栏的全局 switch（标签「开机挂载」），控制任务计划/Run 项的创建与删除。状态取自配置的 `autostart_enabled`，默认关闭；**打开程序不会自动创建任务**，只有切换开关才注册/卸载。提示简化为「开机自动挂载---启用」/「开机自动挂载---取消」，详细后端信息不显示在状态栏 |

状态徽章来自状态文件（每 5 秒心跳 + PID/创建时间防复用校验）：`已挂载` / `启动中` / `挂载失败（含原因）` / `未挂载` / `服务器不可达`。GUI 每秒扫描一次，崩溃后最多 15 秒自动判定；「刷新状态」立即重扫，并**只探测已开启自动挂载的服务**——未开启的服务不会被主动连接、也不会发送保存的凭据，只有用户点「浏览」或「挂载」时才发起请求。挂载失败后进程退出，错误文本会保留在界面内存中，直到点「刷新状态」才清除。

挂载前做三级盘符冲突检测：**其他服务配置 → 其他挂载状态 → 系统占用**，任一冲突则拒绝并提示。编辑已挂载服务的盘符后保存，会自动卸载旧盘符并按新盘符重挂。

已保存的盘符是权威值：配置迁移只在盘符**缺失、非法或与其他服务重复**时才重新分配，不会因为该盘符当前正被本服务挂载占用而改掉它。因此关闭 GUI 后挂载进程仍在运行，再次启动程序也不会把盘符漂移成其他字母。

配置文件 `connections.json` 与 exe 同目录（绿色便携部署）。密码与 Bearer 令牌使用 Windows DPAPI 加密后落盘，密文格式为 `enc:<hex>`，绑定当前 Windows 用户，无需管理密钥；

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
2. 仅当计划任务服务整体不可用时，才降级写入当前用户的 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` 启动项。此路径不启动 `schtasks.exe` 等外部子进程。

两条路都指向**当前运行的 exe** + `--autostart`（重建或移动程序后重跑一次即可同步路径），都**不需要设置延迟**——编排进程自己会等网络就绪。弹窗会明确告知实际用了哪种方式；`--uninstall-task` 会同时清理两处。构建脚本默认 Release，与上面示例一致；需要快速调试时可用 `-DebugBuild`，此时启动项会指向当时运行的 `target\debug` 中的 exe。无论哪种配置，DLL 都需与 exe 同目录。

> 注意：`LogonTrigger` 必须指定 `<UserId>` 为当前用户；未指定时表示「任何用户」，普通权限注册会失败（常见 `0x80070005`）。补上用户限定后，`--install-task` 通过 COM 直接创建/覆盖计划任务，`--uninstall-task` 可删除；普通权限下可在「任务计划程序库」看到 `WebDAV Client AutoMount`。

`--autostart` 启动一个无窗口常驻进程：不弹窗、不进 GUI，只写统一日志中的 `AUTOSTART` 行（JSON 部分每行含 `ts/event/id/attempt/pid/message`）。进程存活期间持续守护每个 `auto_mount=true` 的服务：

| 阶段   | 行为                                               |
| ---- | ------------------------------------------------ |
| 单实例  | `Local\WebDavClient-AutoStart` 命名 Mutex，重复启动立即退出 |
| 配置重载 | 每 5 秒重读配置（GUI 开关变更经命名事件即时唤醒）：新勾选的服务自动纳入守护，关闭自动挂载或删除的服务自动退出守护 |
| 网络探测 | 每服务独立守护线程，6 秒短超时的 WebDAV PROPFIND 握手（不是单纯 TCP 通）   |
| 退避重试 | 网络等待 5→10→20→40→60s 封顶（总预算 10 分钟）；运行期崩溃 5→10→20→40→60s，成功挂载后计数清零 |
| 认证失败不重试 | 探测或挂载返回 HTTP 401/403 时立即挂起该服务、**不做任何退避重试**，避免反复错误密码导致 IP 被封；日志记 `probe_auth_failed` / `auth_suspended`。只有当配置中凭据相关字段（地址、认证方式、用户名、密码、Token）发生变化时才恢复尝试，日志记 `credentials_changed` |
| 幂等   | 已有 live 的 `mounted`/`starting` 状态则接管，不重复挂载       |
| 盘符冲突 | 复用 GUI 的三级检测：其他服务配置 → 其他挂载 → 系统占用                |
| 拉起确认 | 持有子进程句柄，轮询状态文件最多 30 秒确认 `mounted`；确认前退出按启动失败短退避（2→3→5s）快速重试 |
| 崩溃恢复 | 子进程异常退出后按退避重新挂载，日志记 `child_exit` / `backoff` / `spawned` |
| 主动卸载 | GUI 卸载时先写抑制标记，并把该服务的 `auto_mount` 置为 `false` 持久化；守护线程退出该服务守护，不再自动重挂 |
| 空闲退出 | 所有服务都被主动卸载后等待 30 秒，确认无新挂载则守护进程自行退出（`idle_exit`），释放 exe 供替换升级 |

图形界面启动、且存在勾选自动挂载的服务时，会自动确保该守护进程运行：若被手动终止，界面会在数秒内重新拉起，并接管已有挂载而不重复挂载。这样从界面发起的挂载同样处于守护之下，不会出现强杀子进程后无人恢复的情况。

守护进程在全部服务都被主动卸载后会自行退出，并在临时目录留下 `idle.json` 标记；界面的周期性检查读到该标记后不会立刻把它拉回来（避免重新挂载违背用户意图）。用户从界面显式挂载服务、重新勾选单个服务的「自动挂载」开关、或重新开启「开机挂载」开关时，标记被清除，守护进程随之恢复。失败信息写入日志与状态文件，由 GUI 展示。

> 注意：`DavClient::connect()` 的 HTTP 超时是 120 秒，不适合开机探测；`--autostart` 走 `DavClient::probe()` 的短超时入口。

## 验证与自检

- 静态检查：`cargo fmt --check` 通过；WinFsp 工具链下的严格检查用 `.\scripts\build-winfsp.ps1 -Lint`（等价于 `cargo clippy --features winfsp --all-targets --release -- -D warnings`，脚本内部构造 `--` 参数，避免 PowerShell 吞掉裸 `--`）；`cargo test` 覆盖默认构建（含 cpui 离屏渲染测试）。
- WinFsp 构建：`scripts/build-winfsp.ps1 test`（默认 Release）覆盖 feature 相关测试；`scripts/build-winfsp.ps1` 产出 exe 与 DLL。脚本参数可直接透传 cargo 子命令（`build`/`test`/`clippy`）与其选项；需要 rustc 侧参数（如 `-D warnings`）时用 `-Lint`，不要在 PowerShell 里手动传 `--`。
- 自动挂载验证：可用不可达地址验证退避（5→10→20s）与单实例保护（日志 `skip`）；真实服务验证 `probe_ok → spawned → mounted → finish` 链路，状态文件 `state=mounted` 且目标盘符可访问。
- UI 状态验证：服务列表、空列表引导、配置表单、状态徽章由离屏渲染测试覆盖；三级盘符冲突检测与失败状态保留有单测覆盖；探测目标只含 `auto_mount=true` 的服务且跳过在途请求有单测覆盖。
- 冒烟测试：GUI 持续运行无崩溃；`--mount Z:` 在无已保存连接时弹窗报错并退出；exe 的 PE 子系统为 GUI（2），启动无控制台窗口。
- 添加服务即挂载：保存时若该服务勾选自动挂载且尚未挂载，立即挂载该服务（不触发其他服务）；单测覆盖「已挂载不重复启动 / 未勾选不挂载 / 空盘符不挂载」。新建服务 id 由 `persist_form` 生成，保存后从表单读回 id 再挂载。
- 启动注册：`--install-task` 通过 COM 创建 `WebDAV Client AutoMount`，`--uninstall-task` 可删除并重建；LogonTrigger 带当前用户 `<UserId>`。
- 开机开关：`Config::autostart_enabled`（`#[serde(default)]`，默认关闭）决定开关状态；GUI 启动不查系统、不创建任务，工具栏全局 switch 切换时才注册/卸载，状态栏固定提示。
- 自动挂载确认：确认阶段校验状态文件的 `pid` 必须等于本次 `spawn_mount` 返回的 PID，且心跳新鲜；`mounted` 还要求进程存活，`failed` 允许进程已退出。
- 崩溃恢复：启动 `--autostart` 守护后强杀某个挂载子进程，观察日志出现 `child_exit → backoff → spawned → mounted`，状态文件 PID 更新为新进程；连续多次强杀后恢复耗时应稳定（成功挂载会清零退避计数）。
- 卸载抑制：通过 GUI 卸载被守护的服务后，守护线程记录 `suppressed`，配置中该服务 `auto_mount` 写回为 `false`，不再自动重挂；重新挂载或重新勾选自动挂载后自动接管。


## 可选：映射为网络磁盘（实验性）

代码已加入 WinFsp 网络磁盘后端（支持读写），使用 Cargo feature 隔离，默认构建不受影响：

```powershell
# 前置：WinFsp 驱动 + VS Build Tools（C++ 构建工具 + Windows 11 SDK）
.\scripts\build-winfsp.ps1                                              # 默认 Release，产物在 target\release
# .\scripts\build-winfsp.ps1 -DebugBuild                      # 调试构建（target\debug）
.\target\release\webdav-client.exe --mount X:                          # 最后保存的连接
.\target\release\webdav-client.exe --mount X: --profile svc_a1b2c3     # 按服务 id 精确挂载
```

`--mount X:` 使用图形界面里最后保存的连接；加 `--profile <id>` 则按服务 id 精确选择（`id` 可在 exe 同目录的 `connections.json` 查看）。盘符由 WinFsp 在当前用户会话中创建，进程结束即卸载。

挂载后的**卷标**（资源管理器中显示的磁盘名称）取该服务的名称，并自动套用 Windows 卷标约束：过滤 `\ / : * ? " < > |` 与控制字符、修剪首尾空白、按 UTF-16 单元最多保留 32 个字符；名称为空或仅含被过滤字符时回退为 `WebDAV`。

**挂载状态文件**：挂载进程会在 `%TEMP%\webdav-client-spool\mounts\<id>.json` 写出状态并每 5 秒刷新心跳，状态为 `starting → mounted`，失败则写 `failed` 与错误原因：

```json
{ "profile_id": "svc_a1b2c3", "drive": "X:", "pid": 12345, "state": "mounted",
  "error": null, "heartbeat": 1700000000, "started_at": 1700000000 }
```

文件系统启动成功后状态才转为 `mounted`；进程退出后心跳停止并残留文件，GUI 扫描以「心跳过期 > 15s + PID 不存活 + 创建时间不符」判定为 stale 并清理。可用 `scripts/test-mount-status.ps1` 复现完整的状态与心跳验证：

```powershell
.\scripts\test-mount-status.ps1 -Drive X: -HeartbeatSeconds 8
```

可用该脚本复现：状态应为 `mounted`、状态 PID 与进程一致、心跳按 5 秒刷新、进程结束后心跳停止（stale 判定成立）。

当前支持：目录浏览（PROPFIND Depth:1 + 元数据缓存）、文件读取（Range GET）、新建文件/文件夹、写入并 PUT 写回、删除、重命名、缓存失效。写入采用本地 spool（`%TEMP%\webdav-client-spool`），关闭句柄时上传；这样能兼容 Windows 应用常见的「打开 → 写入 → 关闭 → 改名覆盖」流程。

写回失败处理（不会静默丢数据）：

- `flush` 失败时把 `DavError` 映射为 NTSTATUS 回传调用进程，应用会立即看到 I/O 错误。
- `cleanup` 无法向 Windows 返回错误，因此失败时**保留 spool 文件**，写入 `pending.json` 并弹出一次（同一路径 5 分钟节流）提示；统一日志中的 `WRITEBACK` 行以 JSON 记录每次失败与重试。
- 后台线程每 2 秒检查队列，按 5s → 10s → 20s → 40s → 80s → 160s → 300s 指数退避重试，成功后清缓存并删除 spool。进程重启会从 `pending.json` 恢复队列。
- 重试前若发现 spool 文件内容变化，重置退避并重新计时，避免上传半截数据；远端文件被删除时取消对应待重试项。

**可复现的故障注入测试**：挂载进程读取 `WEBDAV_WRITEBACK_FAIL_SECONDS=N`，启动后 N 秒内所有 PUT 会被强制失败（正常使用时无此环境变量则无影响）。`scripts/test-writeback.ps1` 用它模拟服务器不可达：

```powershell
.\scripts\test-writeback.ps1 -FailSeconds 20 -WaitTimeoutSeconds 120
```

脚本会启动挂载 → 写入临时文件 → 检查 spool/pending → 等待自动重试 → 回读校验 → 打印当天 `logs\YYYYMMDD.log` 中的相关行，最后停止进程并删除测试文件。预期结果是失败若干次后重试成功、回读一致。

`winfsp-x64.dll` 已编译期嵌入 exe（`assets/winfsp-x64.dll`）。首次执行挂载时若 exe 同目录没有该 DLL，程序会自动释放一份；已存在的文件不会被覆盖（可能正被运行中的挂载占用）。构建脚本仍会复制一份到目标目录，便于直接运行和测试，但单独分发时只需 exe 一个文件（WinFsp **驱动**仍需单独安装）。

前置条件：

1. 安装 WinFsp（Core 组件即可，安装驱动需管理员）。
2. 安装 VS Build Tools 的「C++ 构建工具」**和 Windows 11 SDK**；缺 SDK 时 `link.exe` 会报找不到 `kernel32.lib`。`winfsp-sys` 的构建脚本只支持 `msvc` 与 `gnu-llvm`，不支持 gnu-gcc。
3. `winfsp-sys` 依赖 `bindgen`，构建期需要 `libclang.dll`。可从 PyPI 的 `libclang` wheel 中取出 `clang/native/libclang.dll`，放到 `%LOCALAPPDATA%\WebDavClient\libclang\libclang.dll`；脚本会自动设置 `LIBCLANG_PATH`。
4. 构建脚本直接设置 MSVC 的 `PATH` / `INCLUDE` / `LIB`，**不需要**把 rustup 默认工具链切到 MSVC，也不依赖 VS DevShell；默认构建仍使用 GNU 工具链。`winfsp-sys` 使用 crate 内置的 WinFsp 头文件与导入库，无需安装 WinFsp SDK。
5. 启用该 feature 后，二进制依赖 GPL-3.0 的 `winfsp-rs` 与 WinFsp，授权义务与默认 MIT 构建不同；闭源分发需评估商业授权。

## 已知限制

- 未实现 RFC 4918 锁（LOCK / UNLOCK）与 RFC 6578 集合同步。
- 网络磁盘写入没有 ETag 条件写与冲突检测；同一路径并发写入采用「后写覆盖」，且不保留时间戳/ACL/备用数据流。
- 未实现断点续传下载（Range 请求）和带条件头的写入。
- 未实现 Windows 集成认证（NTLM/Negotiate），仅匿名 / Basic / Bearer。
- COPY 已实现协议层，但未暴露为界面操作。
- 连接配置中的密码/令牌以 DPAPI 加密后落盘（`enc:<hex>`，绑定当前 Windows 用户），但运行期进程内存中仍是明文；换 Windows 用户或机器后无法解密旧凭据，需重新录入。
