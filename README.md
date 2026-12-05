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
└── src/
    ├── main.rs                 # 入口：主题、窗口选项、启动 App
    ├── app.rs                  # App trait 实现：连接页、浏览器、菜单、对话框、事件处理
    ├── config.rs               # 连接配置 JSON 持久化
    ├── worker.rs               # 后台线程 + mpsc 任务/事件通道 + Waker 唤醒
    ├── ui/
    │   ├── mod.rs
    │   └── theme.rs            # 清爽主题：Slate 灰阶 + 单一蓝色强调色
    └── webdav/
        ├── mod.rs              # 模块导出
        ├── client.rs           # PROPFIND / GET / PUT / MKCOL / DELETE / COPY / MOVE / OPTIONS
        ├── error.rs            # 带语义的 DavError 与 From 转换
        ├── model.rs            # ConnectionProfile / AuthKind / DavItem
        ├── path.rs             # 路径规范化、百分号编码、父子路径计算
        └── xml.rs              # RFC 4918 multistatus 解析（按 local name 匹配命名空间）
```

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
- 连接页为居中卡片；浏览器为“工具栏 + 筛选行 + 文件表格 + 状态栏”四层布局。
- 文件操作提供工具栏、右键菜单两条路径；删除使用 `AlertDialog` 二次确认。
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

配置文件位于 `%APPDATA%/WebDAVClient/connections.json`。点击「连接」时会先把当前表单写回配置（新建连接会追加，已有连接会覆盖），也可点击「保存连接」只保存不连接；「连接 → 新建连接…」会清空表单并进入新增模式。其中凭据以明文保存，仅适合本机受信任环境；生产使用建议接入系统凭据管理器。

## 验证记录（2026-12-05）

- 默认构建：`cargo fmt --check` 通过；`cargo clippy --all-targets` 0 警告；`cargo test` 5/5 通过；`cargo build --release` 生成约 7.8 MB 可执行文件。
- WinFsp 构建：`scripts/build-winfsp.ps1 --release` 通过；`cargo clippy --features winfsp --all-targets` 0 警告。
- 冒烟测试：GUI 持续运行 6 秒无崩溃；`--mount Z:` 在无已保存连接时正确报错退出。

## 可选：映射为网络磁盘（实验性）

代码已加入 WinFsp 网络磁盘后端（支持读写），使用 Cargo feature 隔离，默认构建不受影响：

```powershell
# 前置：WinFsp 驱动 + VS Build Tools（C++ 构建工具 + Windows 11 SDK）
.\scripts\build-winfsp.ps1 --release
.\target\release\webdav-client.exe --mount X:
```

`--mount X:` 使用图形界面里最后保存的连接；盘符由 WinFsp 在当前用户会话中创建，进程结束即卸载。

当前支持：目录浏览（PROPFIND Depth:1 + 元数据缓存）、文件读取（Range GET）、新建文件/文件夹、写入并 PUT 写回、删除、重命名、缓存失效。写入采用本地 spool（`%TEMP%\webdav-client-spool`），关闭句柄时上传；这样能兼容 Windows 应用常见的「打开 → 写入 → 关闭 → 改名覆盖」流程。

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
