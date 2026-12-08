# 大文件缓存机制测试设计 / Large-File Cache Mechanism Test Design

本文件说明如何复现大文件写入期间的缓存与重试行为。中文与英文分节对照，英文在每一节的第二部分。本文件是操作指导，只描述方法、步骤与判定标准，不记录实测结果或推测。

This document explains how to reproduce the caching and retry behaviour during a large-file write. Chinese and English appear in paired subsections, with English second. This is an instruction guide: it describes methods, procedures and acceptance criteria only, and records neither measured results nor inference.

---

## 1. 测试目的 / Objective

### 1.1 中文

本测试回答两个问题。第一，上传被拒绝时，写句柄是否把数据落到本地暂存目录，并在链路恢复后自动重传。第二，监测方能否持续读到缓存文件数、缓存字节数、待上传队列与状态心跳，也就是"缓存大小获取是否成功"。测试对象是 `writes` 缓存模式下的挂载服务。

### 1.2 English

This test answers two questions. First, when an upload is rejected, whether the write handle spills data into the local spool directory and automatically retransmits after the link recovers. Second, whether an observer can continuously read the spool file count, spool byte count, pending queue and status heartbeat, in other words whether cache-size acquisition succeeds. The subject is a mounted service running in `writes` cache mode.

---

## 2. 架构前提 / Architecture premises

### 2.1 中文

重试逻辑位于挂载进程内部，而不是独立线程或守护进程。写回管理器在构造时启动一个重试线程，该线程每两秒检查一次待上传队列 ("writeback.rs", 第 111、249–260 行)。守护进程只在 `--autostart` 模式下运行，它监控心跳文件并在挂载进程死亡时重新拉起 ("autostart.rs", 第 35–41、373–389 行)。

这个结构决定了两种中断必须分开测试。杀掉挂载进程会连带摧毁重试线程，因此无法观察恢复过程。真正模拟"网络中断假象"的办法是让上传接口失败，同时保持进程存活。

### 2.2 English

The retry logic lives inside the mount process, not in a separate thread or daemon. The writeback manager starts a retry thread at construction time, and that thread checks the pending queue every two seconds ("writeback.rs", lines 111, 249-260). The supervisor runs only in `--autostart` mode; it watches heartbeat files and respawns a dead mount process ("autostart.rs", lines 35-41, 373-389).

This structure forces the two kinds of interruption to be tested separately. Killing the mount process also destroys the retry thread, so recovery cannot be observed. Simulating a "network outage illusion" therefore means failing the upload interface while keeping the process alive.

---

## 3. 故障注入机制 / Fault-injection mechanism

### 3.1 中文

产品代码内置一个测试钩子。挂载进程启动时读取环境变量 `WEBDAV_WRITEBACK_FAIL_SECONDS`，若其值大于零，则在对应秒数内让所有 PUT 请求失败 ("writeback.rs", 第 175–182、409–415 行)。每次失败都被记录到 `pending.json` 并进入退避重试，退避时间由 `backoff` 函数计算，上限为 60 秒 ("writeback.rs", 第 602–604 行)。

测试脚本不修改产品代码，只在启动挂载进程前设置该环境变量。环境变量必须设在启动挂载的命令上；如果先启动进程再设置变量，注入不会生效。

### 3.2 English

The product code contains a built-in test hook. On startup the mount process reads the environment variable `WEBDAV_WRITEBACK_FAIL_SECONDS`; when its value is positive, every PUT request fails for that many seconds ("writeback.rs", lines 175-182, 409-415). Each failure is recorded in `pending.json` and enters exponential backoff, whose ceiling is 60 seconds ("writeback.rs", lines 602-604).

The test scripts never modify product code; they only set this environment variable before launching the mount process. The variable must be set on the command that starts the mount; setting it afterwards has no effect.

---

## 4. 前置条件 / Prerequisites

### 4.1 中文

执行者需要准备四项条件。第一，Windows 上已安装 WinFsp，并且 `build-winfsp.ps1` 已生成 release 可执行文件。第二，`connections.json` 中存在目标服务，其 `auto_mount` 为真，且 `cache_mode` 为 `writes`。第三，本地磁盘剩余空间大于测试文件大小，因为暂存目录位于 `%USERPROFILE%\.RustWebDavClient\spool\`。第四，测试盘符当前未被占用。

执行者还应把 `config.example.ps1` 复制为 `config.ps1`，并按本机情况修改其中的 `Drive`、`ProfileId` 与 `AppExe`。`config.ps1` 已被 `.gitignore` 排除，不会进入版本库。

上述条件针对的是"连接到已有 WebDAV 服务"的路径。若执行者希望消除外网抖动与服务端差异，应改用第 4A 节的本地闭环环境，此时第二项条件由脚本自动生成，无需手工准备服务。

### 4.2 English

The operator must satisfy four conditions. First, WinFsp is installed on Windows and `build-winfsp.ps1` has produced a release executable. Second, `connections.json` contains the target service with `auto_mount` set to true and `cache_mode` set to `writes`. Third, free local disk space exceeds the test file size, because the spool directory lives under `%USERPROFILE%\.RustWebDavClient\spool\`. Fourth, the target drive letter is currently unmounted.

The operator should also copy `config.example.ps1` to `config.ps1` and adjust `Drive`, `ProfileId` and `AppExe` for the local machine. `.gitignore` excludes `config.ps1`, so it never enters version control.

Those conditions describe the path that connects to an existing WebDAV service. To remove network jitter and server-side differences, the operator should use the local closed-loop environment in section 4A instead; the script then generates the second condition automatically.

---

## 4A. 本地闭环测试环境 / Local closed-loop test environment

### 4A.1 中文

`setup-local-env.ps1` 会复制 release 可执行文件到 `tests\app\`，并把生成的 `connections.json` 放在同一目录，挂载时使用这份副本。脚本随后启动 `webdav-test-server.py` 并把复制的 exe 挂载到测试盘符。`teardown-local-env.ps1` 读取 `env-state.json` 完成反向清理。

`tests\app\` 已被 `.gitignore` 排除，其中生成的可执行文件、配置、服务端根目录与日志都不会进入版本库。真实 release 目录下的 `connections.json` 从不被读写。

本地服务支持 `Range` 请求并返回 206，因此随机读取基准不会退化为整份下载。截至当前实现，客户端调用的全部 WebDAV 方法都已覆盖：OPTIONS、PROPFIND、PROPPATCH、GET、HEAD、PUT、DELETE、MKCOL、MOVE 与 COPY。

搭建命令示例如下，其中 Python 路径需要指向真实解释器而非 WindowsApps 占位符：

```powershell
.\tests\large-file-cache\setup-local-env.ps1 -PortOverride 18772 -PythonOverride 'C:\path\to\python.exe'
.\tests\large-file-cache\teardown-local-env.ps1
```

### 4A.2 English

`setup-local-env.ps1` copies the release executable into `tests\app\` and writes a separate `connections.json` beside it; the mount uses that copy. The script then starts `webdav-test-server.py` and mounts the copied exe on the test drive. `teardown-local-env.ps1` reads `env-state.json` and reverses those steps.

`.gitignore` excludes `tests\app\`, so the copied executable, generated config, server root and logs never enter version control. The real `connections.json` beside the release executable is never read or written.

The local server supports `Range` requests and answers with 206, so the random-read benchmark does not degrade into a full download. As currently implemented, it covers every WebDAV method the client calls: OPTIONS, PROPFIND, PROPPATCH, GET, HEAD, PUT, DELETE, MKCOL, MOVE and COPY.

A setup example follows; the Python path must point at a real interpreter rather than a WindowsApps alias:

```powershell
.\tests\large-file-cache\setup-local-env.ps1 -PortOverride 18772 -PythonOverride 'C:\path\to\python.exe'
.\tests\large-file-cache\teardown-local-env.ps1
```

---

## 5. 运行步骤 / Procedure

### 5.1 中文

子测试 A 观察缓存行为，不杀进程。执行者依次完成五步。第一步，停止目标盘符上的现有挂载。第二步，设置 `WEBDAV_WRITEBACK_FAIL_SECONDS` 为 90，用 `--mount` 启动挂载进程，随后清除该环境变量。第三步，启动 `netfault-monitor.ps1` 后台采样。第四步，用分块写入方式创建配置中指定大小的测试文件，例如 500 MB，并让句柄在故障窗口内关闭。第五步，等监测覆盖故障期、恢复期与完成期，再检查 `pending.json` 是否归零、暂存目录是否清空。

子测试 B 观察守护进程重拉，会真正杀进程。执行者先启动 `--autostart` 守护进程并确认它接管了挂载，再终止挂载进程，记录新进程出现的时间差与 PID。这一步与子测试 A 相互独立，不能混用同一个中断手段。

### 5.2 English

Subtest A observes caching without killing the process. The operator performs five steps. First, stop any existing mount on the target drive. Second, set `WEBDAV_WRITEBACK_FAIL_SECONDS` to 90, start the mount process with `--mount`, then clear the environment variable. Third, launch `netfault-monitor.ps1` as a background sampler. Fourth, create a test file of the configured size, for example 500 MB, by writing in blocks and close the handle inside the fault window. Fifth, wait until the sampling covers the fault phase, recovery phase and completion phase, then check whether `pending.json` has returned to zero and whether the spool directory is empty.

Subtest B observes supervisor respawn and really kills the process. The operator first starts the `--autostart` supervisor and confirms that it adopted the mount, then terminates the mount process and records the time gap and PID of the replacement. This step is independent of subtest A; the two must not share the same interruption method.

---

## 6. 监测表字段 / Watch-table fields

### 6.1 中文

`netfault-monitor.ps1` 每两秒输出一行 CSV，字段含义如下。

| 字段 | 含义 |
|---|---|
| `ElapsedSec` / `Time` | 相对采样起点的时间与绝对时刻 |
| `MountPid` / `StatusPid` | 挂载进程 PID 与状态文件记录的 PID |
| `StatusState` / `HbAgeSec` | 状态枚举与心跳距今年数 |
| `SpoolFiles` / `SpoolBytes` | 暂存目录中 `*.tmp` 文件数与总字节数 |
| `PendingItems` / `MaxAttempts` / `NextInSec` | 待上传条目数、最大重试次数、距下次重试秒数 |
| `PendingParse` | 队列解析状态：`OK`、`EMPTY`、`PARTIAL`、`UNREADABLE` 或 `ABSENT` |
| `VisibleBytes` | 测试文件在挂载盘上的可见大小 |
| `WbEvents` | 最近 40 行日志中的写回事件数 |

`PendingParse` 是本脚本相对早期版本新增的字段。早期版本用 `ConvertFrom-Json` 直接解析原始文本，当 `last_error` 含非 UTF-8 字节时整份解析失败，脚本把队列记为 0，一度造成"队列未工作"的假象。本版本先按字节读取并以 UTF-8 替换解码，解析失败时再退回正则提取，并把结果写进 `PendingParse`，使解析降级可见而不是被吞掉。

### 6.2 English

`netfault-monitor.ps1` emits one CSV row every two seconds. The fields mean the following.

| Field | Meaning |
|---|---|
| `ElapsedSec` / `Time` | Relative sampling time and absolute timestamp |
| `MountPid` / `StatusPid` | Mount process PID and PID recorded in the status file |
| `StatusState` / `HbAgeSec` | State enum and age of the heartbeat in seconds |
| `SpoolFiles` / `SpoolBytes` | Count and total bytes of `*.tmp` files in the spool directory |
| `PendingItems` / `MaxAttempts` / `NextInSec` | Pending entry count, maximum attempts and seconds to next retry |
| `PendingParse` | Queue parse state: `OK`, `EMPTY`, `PARTIAL`, `UNREADABLE` or `ABSENT` |
| `VisibleBytes` | Visible size of the test file on the mounted drive |
| `WbEvents` | Writeback event count in the last 40 log lines |

`PendingParse` is new relative to the earlier script. That version ran `ConvertFrom-Json` on raw text; when `last_error` contained non-UTF-8 bytes the whole parse failed and the queue was recorded as zero, briefly creating the false impression that the queue had not worked. This version reads bytes and decodes with UTF-8 replacement, then falls back to regex extraction when parsing fails, and writes the outcome into `PendingParse` so degradation is visible instead of swallowed.

---

## 7. 判定标准 / Acceptance criteria

### 7.1 中文

缓存机制通过判定需要同时满足四个条件。第一，故障窗口内 `SpoolBytes` 增长到测试文件大小量级。第二，`PendingItems` 大于零，且应用日志出现 `inject_failed` 事件。第三，窗口结束后出现 `retry_succeeded` 事件，随后 `PendingItems` 归零且 `SpoolFiles` 归零。第四，整个过程中 `MountPid` 不变、`HbAgeSec` 保持在阈值以内。

守护进程子测试通过判定需要满足两个条件。第一，杀掉挂载进程后状态文件 PID 发生变化。第二，新挂载进程持续存在超过五秒，并且盘符可访问。

### 7.2 English

The cache mechanism passes only when four conditions hold together. First, `SpoolBytes` grows to the order of the test file size during the fault window. Second, `PendingItems` exceeds zero and the application log contains `inject_failed` events. Third, a `retry_succeeded` event appears after the window, followed by `PendingItems` and `SpoolFiles` returning to zero. Fourth, `MountPid` stays unchanged throughout and `HbAgeSec` remains below the threshold.

The supervisor subtest passes when two conditions hold. First, the PID in the status file changes after the mount process is killed. Second, the replacement mount process survives longer than five seconds and the drive letter is accessible.

---

## 8. 清理 / Cleanup

### 8.1 中文

执行者在测试后需要删除三处对象。第一，挂载盘上的测试文件与目录。第二，`io-bench.ps1` 创建的 `perf-*` 目录，脚本结尾会打印对应的删除命令。第三，由 `--autostart` 启动的守护进程；如果测试前它并未运行，测试后应当停止它。使用本地闭环环境的执行者还应运行 `teardown-local-env.ps1`，它会停止本地服务与挂载进程、删除该测试服务的 spool 目录与状态文件，并移除 `tests\app\`。所有采样 CSV 和事件文本都留在 `%TEMP%`，不进入仓库。

### 8.2 English

After the test the operator removes three objects. First, the test file and directory on the mounted drive. Second, any `perf-*` directory created by `io-bench.ps1`; the script prints the matching removal command at the end. Third, the supervisor started with `--autostart`; if it was not running before the test, it should be stopped afterwards. Operators using the local closed-loop environment should also run `teardown-local-env.ps1`, which stops the local server and mount process, removes that test service's spool directory and status file, and deletes `tests\app\`. All sampled CSV files and event texts remain under `%TEMP%` and never enter the repository.
