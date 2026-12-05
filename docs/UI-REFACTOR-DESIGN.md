# UI 重构设计：多服务管理台与网络磁盘状态机制

> 状态：已实施（2026-12-05），阶段 1–7 全部完成并通过验证
> 日期：2026-12-05
> 适用版本：WebDAV Client 0.1.0（当前提交 `b01f535`）

## 1. 目标与范围

把当前的「单连接表单 → 文件浏览器」改成「多服务管理台」：启动后先看到所有已保存的 WebDAV 服务，每个服务可独立配置、浏览文件、挂载为网络磁盘。

### 1.1 用户可见目标

- 主界面是服务列表，添加过的服务才显示，未添加时为空列表 + 引导。
- 每个服务提供：改配置、自动挂载开关、盘符修改、程序内文件浏览器、手动挂载/卸载、删除。
- 列表实时反映每个服务的挂载状态与服务器可达性。

### 1.2 非目标

- 不改变 WebDAV 协议实现（`client.rs` / `xml.rs` / `path.rs` 不动）。
- 不改变 WinFsp 读写与写回重试逻辑（`winfsp.rs` / `writeback.rs` 不动）。
- 不引入 GUI 内嵌挂载：挂载仍在独立进程，避免 WinFsp 崩溃拖垮 GUI、避免 GPL 传染进默认构建。

## 2. 现状分析

| 维度 | 当前实现 | 问题 |
| --- | --- | --- |
| 启动视图 | `View::Connect` 连接表单 | 无法一眼看到所有服务 |
| 连接对象 | 单一 `form` + `profile_index` | 一次只能操作一个服务 |
| 配置模型 | `ConnectionProfile` 无 id / 自动挂载 / 盘符 | 无法表达服务级挂载意图 |
| 文件浏览 | 连接成功自动进入 `View::Browser` | 无法从列表主动进入指定服务 |
| 挂载入口 | 命令行 `--mount X:`，用 `last_profile` | 无法按服务挂载，无状态反馈 |
| 挂载架构 | 单进程阻塞挂载 | 需在 GUI 中改为 spawn 子进程 |

关键约束：`mount()` 是阻塞循环（`loop { thread::park() }`），绝不能在 UI 线程调用。

## 3. 界面设计

### 3.1 视图状态机

`View` 由 `Connect / Browser` 二态扩展为三态，以 `Services` 为枢纽：

```
Services ──「浏览」──> Browser ──「返回列表」──> Services
    │
    ├──「配置 / 添加」──> Edit ──保存/取消──> Services
    │
    └──「挂载 / 卸载」──> 直接在列表操作，不切视图
```

- `Services`：启动默认视图，展示服务表格。
- `Edit`：配置对话框（新增或修改），复用现有表单字段。
- `Browser`：复用现有 `browser_view`，增加「返回列表」按钮，记录来源服务 id。

### 3.2 服务列表视图

表格列：

| 列 | 内容 |
| --- | --- |
| 名称 | `profile.name`，非空时取 `display_name()` |
| 服务器地址 | `profile.url`，超长截断 |
| 自动挂载 | `switch` 控件，直接改 `profile.auto_mount` 并保存配置 |
| 盘符 | `profile.drive`，如 `X:` |
| 状态 | 徽章：`已挂载` / `未挂载` / `启动中` / `服务器不可达`，可叠加「N 个待重试」 |
| 操作 | 浏览 / 配置 / 挂载或卸载 / 删除 |

工具栏：`+ 添加服务`、`刷新状态`。底部状态栏：服务数、已挂载数、最后刷新时间。

cpui 0.1.3 可用控件已确认：`switch`、`combobox`、`table`（支持选择与排序）、`badge`、`alert`、`dialog`、`card`。

### 3.3 配置对话框

复用现有 `connect_view` 的表单字段（url / auth / 用户名密码 / token / 名称 / 允许无效证书），新增：

- `auto_mount` 开关
- `drive` 盘符下拉（`combobox`，A–Z 过滤系统已占用盘符）
- 保存时若盘符变化且服务已挂载，提示「需卸载后重挂」

### 3.4 交互细节

- 空列表：显示引导「添加第一个 WebDAV 服务」。
- 删除服务：二次确认对话框；若服务已挂载，先卸载再删配置。
- 自动挂载开关：即时写回 `connections.json`，不立即挂载（下次启动生效）；若需立即生效，弹窗询问。
- 「刷新状态」：重新扫描状态文件 + 对每个服务发一次轻量 PROPFIND。

## 4. 数据模型

### 4.1 ConnectionProfile 扩展

```rust
pub struct ConnectionProfile {
    pub id: String,              // 新增：稳定标识
    pub name: String,
    pub url: String,
    pub username: String,
    pub password: String,
    pub token: String,
    pub auth: AuthKind,
    pub accept_invalid_certs: bool,
    pub auto_mount: bool,        // 新增：启动程序时自动挂载
    pub drive: String,           // 新增：盘符，如 "X:"
}
```

全部新字段带 `#[serde(default)]`，保证旧 `connections.json` 可加载。

### 4.2 id 生成与迁移

- id 格式：`svc_` + 16 位十六进制（时间戳低 64 位 + 进程内计数器，或直接随机数）。
- `Config::migrate()`：加载后遍历 profiles，补空 id、补默认盘符、去重盘符。
- `Config` 新增 `find_by_id(&str) -> Option<&ConnectionProfile>`，供 `--profile` 定位。

### 4.3 默认盘符分配

从 `Z:` 倒序扫描至 `C:`，跳过：系统已占用盘符、其他服务已配置的盘符。分配后写回配置。

### 4.4 命令行参数

```
--mount <drive>                 兼容旧行为，用 last_profile
--mount <drive> --profile <id>  新增，按 id 精确定位服务
```

`main.rs` 的 `mount_arg()` 扩展为解析二者；`--profile` 存在时优先按 id 查配置，找不到则弹窗报错退出。

## 5. 挂载状态机制（核心）

### 5.1 设计原则

**配置存"意图"，状态文件存"现状"；挂载进程全权写现状，GUI 只读不写；心跳 + PID 双校验判定真伪。**

由此得到三个关键性质：

1. GUI 重启后不依赖任何旧进程，直接从磁盘重建状态。
2. 多进程写各自文件，无竞态。
3. 崩溃/强杀后状态自动失效，无需清理回调。

### 5.2 数据分层

| 数据 | 存在哪 | 谁写 | 谁读 | 跨重启 |
| --- | --- | --- | --- | --- |
| 服务配置（URL、认证、自动挂载、盘符） | `connections.json` | GUI | GUI + 挂载进程 | 是 |
| 挂载现状（哪个服务挂在哪、进程活否） | `mounts/<id>.json` | 挂载进程 | GUI 只读 | 否 |
| 待重试队列 | `pending.json` | 挂载进程 | GUI 只读统计 | 是 |
| 服务器可达性 | 不持久化，按需 PROPFIND | — | GUI | 否 |

### 5.3 状态文件规范

路径：`%TEMP%\webdav-client-spool\mounts\<服务id>.json`，**一服务一文件**。

```json
{
  "profile_id": "svc_a1b2c3",
  "drive": "X:",
  "pid": 12345,
  "state": "starting",
  "error": null,
  "heartbeat": 1796448708,
  "started_at": 1796448700
}
```

字段说明：

| 字段 | 含义 |
| --- | --- |
| `profile_id` | 对应 `ConnectionProfile.id` |
| `drive` | 实际挂载盘符 |
| `pid` | 挂载子进程 PID |
| `state` | `starting` / `mounted` / `failed` |
| `error` | 失败原因，`mounted` 时为 `null` |
| `heartbeat` | Unix 秒，每 5 秒刷新一次 |
| `started_at` | 进程启动时间，用于防 PID 复用 |

写入策略：原子写（写临时文件 + rename），避免 GUI 读到半截 JSON。

### 5.4 状态机

```
spawn ──> starting ──WinFsp 成功──> mounted ──进程退出──> (文件残留，心跳停止)
            │                          │
            └──失败──> failed ──退出───┘
```

- `starting`：进程已启动、正在连接与挂载；心跳持续刷新。
- `mounted`：挂载成功；心跳持续刷新。
- `failed`：挂载失败，写一次 `error` 后进程退出。
- 正常退出：删除自己的状态文件。
- 崩溃/强杀：文件残留，靠心跳过期被 GUI 清理。

### 5.5 真伪判定

GUI 扫描 `mounts/` 目录，每条记录过四道校验，任一失败即判 stale 并删除文件：

1. JSON 可解析且 `profile_id` 在配置中存在。
2. `now - heartbeat < 15s`（3 个心跳周期，心跳 5 秒一次）。
3. PID 存活：`OpenProcess(QUERY_LIMITED_INFORMATION)` + `GetExitCodeProcess == STILL_ACTIVE`。
4. 防 PID 复用：`GetProcessTimes` 的创建时间与 `started_at` 比对（容差 2 秒）。

第 4 条是兜底，仅在 PID 被系统复用时触发。

### 5.6 时序

```
GUI              挂载子进程            状态文件
 │                   │                    │
 │──spawn───────────>│                    │
 │                   │──写 starting──────>│
 │                   │──挂载成功─────────>│ 改 mounted
 │                   │──每 5s 心跳───────>│
 │                   │                    │
 │                   │──进程退出──────────>│ 心跳停止
 │                   │                    │
 │──扫描─────────────────────────────────>│ heartbeat 过期 → 未挂载
```

### 5.7 为什么不用单一 mounts.json

多进程同时写一份文件会互相覆盖。按服务 id 拆成独立小文件，每个进程只写自己的那个，天然无竞态；GUI 只读不写（清理 stale 文件除外）。

## 6. 关键流程

### 6.1 程序启动

1. 加载 `connections.json` 并 `migrate()`（补 id、补盘符、去重）。
2. 扫描 `mounts/`，清理 stale 文件。
3. 对每个 `auto_mount == true` 且当前未挂载的服务，spawn 挂载进程。
4. 进入 `Services` 视图，启动每秒一次的状态轮询。

### 6.2 手动挂载

1. 盘符冲突检测（见 6.6）。
2. `Command::new(current_exe()).args(["--mount", drive, "--profile", id]).spawn()`。
3. UI 先显示「启动中」，心跳文件出现后转「已挂载」，`failed` 则显示错误。

注意：程序是 GUI 子系统，spawn 出的子进程同样无控制台窗口。

### 6.3 卸载

1. 读状态文件取 pid。
2. `OpenProcess(PROCESS_TERMINATE)` + `TerminateProcess`。
3. 主动删除状态文件（不等心跳过期，避免最多 15 秒的显示延迟）。

强杀会中断正在进行的 PUT，但 `pending.json` 在磁盘上，下次挂载由重试线程恢复——数据不丢，只是延后。

### 6.4 改盘符

- 未挂载：只改配置。
- 已挂载：先按 6.3 卸载，再按新盘符执行 6.2。

### 6.5 关闭 GUI

挂载子进程是 detached 的，GUI 退出后继续运行。这与当前行为一致，也是「启动程序时自动挂载」的前提——下次启动 GUI 时盘符还在，状态文件也还在。

反之，关闭挂载进程即卸载盘符（WinFsp 随进程退出自动卸载），心跳停止，GUI 下次扫描判定为未挂载；若该服务勾选了自动挂载，则重新拉起。

### 6.6 盘符冲突检测

三级检测，任一冲突则禁止挂载并提示：

1. **配置层**：其他服务的 `drive` 是否相同。
2. **状态层**：`mounts/` 中有效记录的 `drive` 是否相同。
3. **系统层**：`GetLogicalDrives()` 位掩码检查盘符是否被占用。

配置对话框的盘符下拉框用同样的系统层检测过滤候选盘符。

### 6.7 写回失败状态上报

GUI 读 `pending.json` 统计每个服务的待重试文件数，在状态徽章上叠加「N 个待重试」。点击可打开 `%TEMP%\webdav-client-spool\writeback.log` 查看明细。此路径为只读，不干扰挂载进程。

## 7. 模块改动清单

| 文件 | 改动 |
| --- | --- |
| `src/webdav/model.rs` | `ConnectionProfile` 增加 id / auto_mount / drive 字段 |
| `src/config.rs` | `migrate()`、`find_by_id()`、id 生成、默认盘符分配、新增单测 |
| `src/main.rs` | `--profile` 参数解析，挂载时按 id 读配置 |
| `src/app.rs` | `View::Services/Edit/Browser` 三态、服务列表视图、配置对话框、浏览器返回、状态轮询 |
| `src/worker.rs` | 新增 `Job::Probe { profile }` / `Event::Probed { id, reachable }`，用于服务可达性检测 |
| `src/mount/status.rs`（新增） | 状态文件读写、心跳线程、stale 清理、PID 校验、真伪判定 |
| `src/mount/mod.rs` | 导出 status 模块，提供 `spawn_mount` / `unmount` / `scan_mounts` |
| `README.md` | 更新多服务用法、自动挂载与状态机制说明 |

`client.rs` / `winfsp.rs` / `writeback.rs` / `xml.rs` / `path.rs` 不改。

## 8. 实施阶段与验收

| 阶段 | 内容 | 验收标准 | 状态 |
| --- | --- | --- | --- |
| 1 | 模型扩展 + 配置迁移 | 旧 `connections.json` 加载后自动补字段，迁移单测通过；`cargo test` 全绿 | ✅ |
| 2 | `mount/status.rs` | 单测覆盖：状态文件往返、心跳过期判定、stale 清理、PID 校验；损坏 JSON 被隔离 | ✅ |
| 3 | 挂载进程接入 | `--mount X: --profile <id>` 能挂载并写出状态文件；进程退出后心跳停止；GUI 扫描能正确判定 | ✅ |
| 4 | 服务列表 UI | 启动显示列表；添加/删除服务；状态徽章正确；空列表引导显示 | ✅ |
| 5 | 配置对话框 + 浏览器 | 新增/编辑服务；改盘符；从服务进入浏览器并原路返回 | ✅ |
| 6 | 挂载管理 | 手动挂载/卸载、改盘符重挂、三级冲突检测、启动自动挂载 | ✅ |
| 7 | 打磨 | 文档更新；默认与 WinFsp 两套构建全绿；实机验证：关 GUI 重开状态正确、强杀进程后自动判定与恢复 | ✅ |

每阶段结束跑一次验证（fmt / clippy / test），再进入下一阶段。

实施偏差（均经权衡后采用）：

- 阶段 4 起，列表里的自动挂载 switch 即时写回配置，实际挂载仍在下次启动 GUI 时执行；阶段 6 的「挂载」按钮用于立即生效。
- 阶段 5 的盘符下拉只过滤系统占用与其他服务配置；挂载瞬间再叠加状态层检测（三级检测最终在挂载入口统一执行）。
- 阶段 6 改盘符后采用**自动卸载 + 重挂**（而非仅提示用户手动处理），状态栏给出结果提示。
- 阶段 2 的 PID 校验对 `failed` 记录放宽：失败进程写完错误就退出，若仍按 PID 存活判定会立刻删除文件，用户看不到原因；现改为按心跳过期清理，并在 GUI 内存保留错误文本直到「刷新状态」。

## 9. 风险与权衡

| 风险 / 权衡 | 说明 | 缓解 |
| --- | --- | --- |
| 强杀丢失正在进行的 PUT | `TerminateProcess` 中断写回 | `pending.json` 已持久化，下次挂载由重试线程恢复 |
| 心跳判定延迟 | 心跳 5s、过期 15s，进程崩溃后最多 15s 才发现 | 卸载操作主动删状态文件，消除用户主动操作的延迟；被动崩溃接受 15s |
| cpui 无定时器 | 0.1.3 没有 `App::update` 钩子 | 在 `App::ui` 中用 `Instant` 做每秒一次的轮询节流 |
| PID 复用 | 极端情况下 PID 被系统复用 | 状态文件记录 `started_at`，与 `GetProcessTimes` 比对 |
| 多 GUI 实例 | 用户可能开两个 GUI 操作同一配置 | 配置写入用临时文件 + rename 原子替换；状态文件按服务隔离 |
| GPL 边界 | 启用 winfsp feature 的二进制受 GPL-3.0 约束 | GUI 不链接 winfsp，仅通过 spawn 调用，保持默认构建 MIT |

## 10. 决策记录

| 决策点 | 选择 | 理由 |
| --- | --- | --- |
| 挂载架构 | spawn 自身子进程 | 崩溃隔离、状态清晰、改动最小；保持单 exe 与现有授权 |
| 自动挂载时机 | 启动程序时 | 用户选择；不写注册表/计划任务，避免权限与卸载清理问题 |
| 状态真相源 | 磁盘状态文件 | GUI 重启后可从零重建，不依赖旧进程存活 |
| 状态文件粒度 | 一服务一文件 | 多进程各写各的，无竞态 |
| 盘符校验 | 配置 + 状态 + 系统三级 | 避免重复挂载、盘符抢占与误判 |
