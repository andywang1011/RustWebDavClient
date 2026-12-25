# RustWebDavClient

> English: [README.en.md](README.en.md)

## 描述

RustWebDavClient 是一个面向 Windows 的轻量级 WebDAV 桌面客户端。它用 Rust 编写，图形界面基于 [cpui](https://github.com/DEEIX-AI/cpui) 即时模式框架，CPU 渲染、无 GPU 依赖。

主要功能：

- 管理多个 WebDAV 服务，支持匿名、Basic、Bearer 三种认证方式。
- 浏览远程目录，上传、下载、新建文件夹、删除、重命名文件与目录。
- 通过 WinFsp 将 WebDAV 服务挂载为 Windows 网络磁盘，并支持写入回传。
- 服务级「自动挂载」与全局「开机挂载」，由常驻守护进程负责崩溃恢复。
- 配置保存在程序同目录的 `connections.json`，密码和令牌使用 Windows DPAPI 加密。
- 图形界面单实例运行：重复启动时第二个进程会静默退出，避免多窗口各自连接同一服务。
- 运行日志写入 `%USERPROFILE%\.RustWebDavClient\logs\YYYYMMDD.log`，便于排查挂载与写回问题；「服务」菜单中的「打开日志」可直接打开该文件夹。
- 界面文案、错误前缀与后台日志通过 cpui 的 Fluent i18n 管理，提供简体中文（`locales/zh-CN/app.ftl`）与英文（`locales/en-US/app.ftl`），可在菜单中切换。

默认构建不包含 WinFsp 网络磁盘功能，仅提供 GUI 与文件浏览能力；启用 `winfsp` feature 后才可挂载网络磁盘。

## 界面预览

服务列表，每张卡片是一个 WebDAV 服务，徽章与边框区分「已挂载 / 未挂载 / 失败」；菜单栏右端可切换浅色与深色。

<p align="center">
  <img src="assets/screenshots/services-light.png" alt="服务列表（浅色）" width="49%" />
  <img src="assets/screenshots/services-dark.png" alt="服务列表（深色）" width="49%" />
</p>

文件浏览与服务配置。表格支持排序、筛选与列宽拖动；配置表单采用两列布局，按地址与认证方式、服务器类型与名称、用户名与密码、盘符与安全选项成对排布。

<p align="center">
  <img src="assets/screenshots/browser-light.png" alt="文件浏览" width="49%" />
  <img src="assets/screenshots/edit-light.png" alt="服务配置" width="49%" />
</p>

## 项目优点

以下数据来自实际构建产物与运行测量（2026-12-24，Windows x64，Release 构建；GUI 配置 3 个服务且均未开启自动挂载，启动 4 秒后采样；挂载进程在盘符可用后采样）：

| 指标                  | GUI 进程（空闲）                      | 挂载进程（挂载） | 守护进程（`--autostart`） |
| ------------------- | ------------------------------- | -------- | ------------------- |
| exe 体积              | 约 10.9 MB                        | 同 GUI 进程 | 同 GUI 进程               |
| 工作集（Working Set）    | 33.0 MB                          | 17.1 MB  | 13.5 MB             |
| 私有字节（Private Bytes） | 5.8 MB                           | 4.4 MB   | 3.1 MB              |
| 句柄 / 线程数            | 280 / 12                         | 188 / 13 | 156 / 1             |

三种进程的职责是分离的：GUI 只在前台运行时占用内存；每个挂载点由一个独立进程承载；只有开启自动挂载时才有常驻守护进程，且它本身极轻（约 3.1 MB 私有字节），负责在网络恢复或子进程崩溃时重新挂载。

- **程序小**：单个 exe 约 10.9 MB，不需要安装器，复制到任意目录即可运行；配置文件放在 exe 同目录，便于绿色部署和多机携带。
- **运行时依赖少**：导入表只含 Windows 系统 DLL 与 MSVC 运行库（`VCRUNTIME140.dll`、`api-ms-win-crt-*`），不需要 Python、.NET、Java 或 Node.js 运行时。程序对 `winfsp-x64.dll` 使用延迟加载——不挂载网络磁盘时不会加载该 DLL，仅浏览文件时无需安装 WinFsp。
- **内存占用低**：GUI 空闲时私有提交内存约 5.8 MB，工作集约 33 MB；工作集包含与系统共享的 DLL 页面，私有字节才是进程独占的提交内存。
- **无 GPU 依赖**：GUI 基于 cpui 即时模式框架，CPU 渲染，在远程桌面、虚拟机等无显卡加速环境下同样可用。
- **按需常驻**：只有开启自动挂载时才注册常驻守护进程；仅做文件浏览不会产生额外后台进程。

## 构建指南

### 环境要求

- Windows 10/11 x64。
- Rust 1.89 或更高版本（项目使用 edition 2024）。
- 默认构建可使用 GNU 或 MSVC 工具链。
- 构建 WinFsp 功能需要 Visual Studio Build Tools 的「C++ 构建工具」工作负载、Windows 11 SDK，以及 `libclang.dll`。

### 默认构建

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

产物路径：`target\release\RustWebDavClient.exe`。程序以 GUI 子系统链接，正常启动不会出现控制台窗口。

### WinFsp 网络磁盘构建

```powershell
.\build-winfsp.ps1                    # Release 构建
.\build-winfsp.ps1 test               # 运行含 winfsp feature 的测试
.\build-winfsp.ps1 -Lint              # 严格 clippy 检查
```

该脚本会自动设置 MSVC 的 `PATH` / `INCLUDE` / `LIB`，不需要切换 rustup 默认工具链。`winfsp-sys` 依赖 `bindgen`；若构建期找不到 `libclang.dll`，可从 PyPI 的 `libclang` wheel 中取出 `clang/native/libclang.dll`，放到 `%LOCALAPPDATA%\RustWebDavClient\libclang\libclang.dll`，脚本会自动设置 `LIBCLANG_PATH`。

### GitHub Actions 自动构建

`.github/workflows/build.yml` 只在推送 `v*` 标签或手动触发时构建；普通 `main` 提交不会触发，避免浪费构建资源。

- 运行器固定为 `windows-2022`（自带 VS 2022、Windows SDK 与 LLVM/libclang）。
- 流程：格式检查 → clippy → 测试 → Release 构建 → 上传 artifact；`v*` 标签额外打包 zip 并发布 GitHub Release。
- `build.rs` 会从 PATH 或常见的 VS/SDK 安装目录定位 `rc.exe` 与 `cvtres.exe`，本地 Build Tools 与 CI 上的 Enterprise 均可嵌入图标。
- 下载的 artifact 解压后只含 `RustWebDavClient.exe`；程序首次挂载时会从内嵌资源释放 `winfsp-x64.dll` 到可执行文件所在目录。

### 版本号来源

程序版本（exe 文件属性中的「文件版本 / 产品版本」和「关于」对话框中的版本）跟随 Git tag，不需要手动修改 `Cargo.toml`：

| 构建方式                    | 版本来源                                                                                                                          |
| ----------------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| 本地 `.\build-winfsp.ps1` | `git describe --tags --abbrev=0` 取离 HEAD 最近的 `vMAJOR.MINOR.PATCH` tag（HEAD 自身有 tag 就用它，否则继承最近一次发布），写入 `Cargo.toml` 后构建；成功保留、失败还原                     |
| 直接 `cargo build`        | 用 `Cargo.toml` 的 `version`，即上次脚本注入后留下的版本                                                                                       |
| GitHub Actions          | 触发构建的 `v*` tag（去掉 `v` 前缀）经 `RUSTWEBDAVCLIENT_VERSION` 注入；手动触发时用 `Cargo.toml` 的版本                                        |

要点：

- 版本只需要存在于历史上：`v0.1.7` 之后再提交若干次，本地构建仍是 `0.1.7`，脚本会额外打印 `HEAD is N commit(s) past v0.1.7` 提醒该打新 tag；不会再回落到 `Cargo.toml` 里的旧版本。
- 仓库里一个 `v*` tag 都没有时（新克隆未拉 tag、或还没发布过），脚本打印红色 `BUILD ABORTED: no version tag found` 并 `exit 1`，不会产出错版本号的 exe。
- 构建成功后脚本不再还原：`Cargo.toml` 与 `Cargo.lock` 保留注入的版本，`git status` 会显示这两处改动，随下次提交一起带上；只有构建失败才回滚，工作区不会停在半改状态。
- 版本同时写入 Windows VERSIONINFO 和「关于」对话框，两处始终一致；`Cargo` 的 `Compiling rustwebdavclient vX` 行也显示同一版本。
- 本地示例：`v0.1.7` 打在 HEAD 上时构建，exe 版本为 `0.1.7`；之后再提交一个改动重新构建，版本仍是 `0.1.7`，并提示落后 1 个提交。
- `build-winfsp.ps1` 打印 `Building version`（含来源 tag）和构建后从 exe 读取的 `Embedded version`，两者应一致。
- 发布时推送 tag（如 `git push origin v0.1.5`）即触发 Actions 构建并创建对应的 GitHub Release。

## 使用方法

### 图形界面

1. 运行 `RustWebDavClient.exe`，打开服务列表。
2. 点击「添加服务」，填写 WebDAV 地址、认证方式、服务名称和盘符；需要开机自动挂载时勾选对应开关。
3. 在服务卡片中：
   - 「浏览」进入远程文件浏览器，可上传、下载、新建、删除和重命名。
   - 「挂载」/「卸载」控制网络磁盘。
   - 「配置」修改连接信息。
   - 「自动挂载」开关决定程序启动或开机时是否挂载该服务。
4. 工具栏「开机挂载」用于注册或删除登录自启项，状态由配置中的 `autostart_enabled` 决定。
5. 主动卸载某个服务会同时关闭它的「自动挂载」开关；要恢复自动挂载，需要重新打开该开关。

配置文件 `connections.json` 位于 exe 同目录，便于绿色便携部署。密码和 Bearer 令牌以 `enc:<hex>` 形式加密保存，绑定当前 Windows 用户。日志位于用户目录的 `%USERPROFILE%\.RustWebDavClient\logs` 文件夹。

### WinFsp 要求

挂载网络磁盘需要系统已安装 WinFsp 驱动。程序启动时检查 `Program Files (x86)\WinFsp` 或 `Program Files\WinFsp` 下的 `bin\winfsp-x64.dll`；可执行文件同目录由内嵌资源释放的 DLL 本身不算作系统安装。

未安装 WinFsp 时，服务页顶部显示「未检测到 WinFsp，挂载与自动挂载不可用」提示条，点击「前往设置」会打开「关于」对话框，程序不再弹出首次启动引导对话框。此时挂载与自动挂载不可用，文件浏览仍可正常使用。

「关于」对话框的「WinFsp 下载与安装」区块用徽章显示「已安装 / 未安装 / 安装中」状态，并提供三个入口：

- 「下载并安装」：下载固定版本 `winfsp-2.2.26323.msi`（WinFsp 2.2，官方发布页 `https://github.com/winfsp/winfsp/releases/tag/v2.2`）到 exe 同目录，经固定 SHA-256 校验后以提权 `msiexec` 静默安装；已缓存的同名安装包会直接复用，安装退出码 `0` 或 `3010`（需要重启）视为成功。
- 「官方下载页」：在浏览器中打开上述官方发布页，供手动下载。
- 「本地安装包」：选择本地 MSI 文件，同样先比对固定 SHA-256，再执行同一套静默安装流程；网络下载受阻时可使用该离线入口。

同一对话框的「加速代理设置」区块提供 URL 前缀代理，同时作用于本体更新检查与 WinFsp MSI 下载。可选直连、`gh-proxy.com`、`gh-proxy.org`、`ghfast.top` 与自定义前缀；自定义前缀须以 `http://` 或 `https://` 开头，无效输入会回退为直连。`ghfast.top` 仅用于 WinFsp 下载，更新检查在该选项下仍走直连。无论使用哪种代理，下载的 MSI 都必须通过固定 SHA-256 校验后才会安装。

### 命令行

程序没有控制台窗口，结果与错误通过 cpui 弹窗显示，详细信息写入日志。

| 参数                              | 说明                                     |
| ------------------------------- | -------------------------------------- |
| 无参数                             | 启动图形界面                                 |
| `--mount <盘符> [--profile <id>]` | 挂载为网络磁盘；不指定 `--profile` 时使用最后保存的连接     |
| `--autostart`                   | 启动无窗口常驻守护，供自启项调用；会等待网络就绪并守护所有开启自动挂载的服务 |
| `--install-task`                | 注册登录时自动运行                              |
| `--uninstall-task`              | 删除登录时自动运行项                             |

示例：

```powershell
.\target\release\RustWebDavClient.exe
.\target\release\RustWebDavClient.exe --mount X: --profile svc_a1b2c3
.\target\release\RustWebDavClient.exe --install-task
.\target\release\RustWebDavClient.exe --uninstall-task
```

## 已知限制

文件浏览模式下的文件夹下载与上传存在以下限制：

- 相对所选根目录，最多允许 10 层子目录；出现第 11 层子目录时任务中止。
- 单次任务最多处理 10,000 个条目（文件与文件夹合计），超出时任务中止。
- 文件夹传输采用边遍历边传输方式，超限时此前已下载或已上传的文件会保留，不会回滚。
- 再次执行同一目录任务时，同名且文件大小一致的文件会被跳过；判定仅比对文件大小，不比对文件内容或修改时间。
- 状态栏提供「取消下载」与「取消上传」按钮；下载在读取循环中响应取消，并通过 `.part` 临时文件在完成后原子重命名，上传在条目与文件边界响应取消。
- 超出上述限制时，程序提示建议改用磁盘挂载模式，挂载后可通过盘符访问完整目录树。

## 贡献指南

欢迎提交问题反馈和改进建议。提交代码前请遵循以下流程：

1. 基于 `main` 创建独立分支，保持改动聚焦在一个主题内。
2. 编写或修改与行为对应的测试，不要仅依赖手动验证。
3. 提交前运行：
   - `cargo fmt --check`
   - `cargo clippy --all-targets -- -D warnings`（WinFsp 相关改动使用 `.\build-winfsp.ps1 -Lint`）
   - `cargo test` 或 `.\build-winfsp.ps1 test`
4. 在提交说明中写清动机、行为变化、验证命令和结果。
5. 不要提交 `connections.json`、日志、MSI 安装包、生成的 exe/DLL，或任何凭据与密钥文件。
6. `docs/` 目录不纳入版本控制，仅用于本地开发记录；需要共享的设计说明请放进提交内容中。
7. 新增任何面向用户的文字（界面文案、错误前缀、后台日志）都必须写入 `locales/zh-CN/app.ftl`，代码中统一用 `t!("消息 id")` 引用；不要在源码里硬编码中文。错误分类必须使用结构化类别，不得解析本地化后的消息文本。

## 许可证

默认构建以 MIT 许可证发布。

启用 `winfsp` feature 后，二进制会依赖 GPL-3.0 的 `winfsp-rs` 与 WinFsp，发行时需同时满足相应开源许可义务。闭源或商业分发前请评估相关授权要求。
