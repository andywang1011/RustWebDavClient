# 测试与基准脚本 / Tests and benchmarks

本目录收集不进入常规 `cargo test` 的实机测试脚本。它们需要真实的 WinFsp 挂载与 WebDAV 服务，因此由执行者手动运行。中文说明在前，英文在后。

This directory holds scripts that do not belong in the regular `cargo test` suite. They require a real WinFsp mount and a live WebDAV service, so an operator runs them by hand. Chinese comes first, English second.

## 目录 / Layout

| 路径 | 用途 |
|---|---|
| `large-file-cache/DESIGN.md` | 大文件缓存与故障注入测试设计，中英双语 |
| `large-file-cache/config.example.ps1` | 配置模板，复制为 `config.ps1` 后按本机修改 |
| `large-file-cache/io-bench.ps1` | 挂载盘读写基准，输出耗时 CSV |
| `large-file-cache/io-monitor.ps1` | 进程 IO、网络与物理盘采样，输出 samples CSV 与 summary |
| `large-file-cache/netfault-monitor.ps1` | 故障注入期间的缓存、队列与心跳采样，输出 watch CSV |
| `large-file-cache/webdav-test-server.py` | 本地 WebDAV 服务，支持 Range/206 与客户端调用的全部方法 |
| `large-file-cache/setup-local-env.ps1` | 复制 exe 到 `tests/app\`、生成独立配置、启动本地服务并挂载 |
| `large-file-cache/teardown-local-env.ps1` | 反向清理本地环境，只删除 `tests\app\` 与该测试服务的状态 |
| `app/` | 搭建脚本生成的可执行文件副本与配置，已被 `.gitignore` 排除，不提交不追踪 |

## 快速开始 / Quick start

中文：想消除外网差异，先运行 `setup-local-env.ps1`，它会在 `tests/app\` 生成可执行文件的副本和独立配置，并挂载本地服务；结束后运行 `teardown-local-env.ps1`。若改为连接已有服务，则进入 `large-file-cache`，复制 `config.example.ps1` 为 `config.ps1`，修改盘符、服务 ID 与可执行文件路径，再按 `DESIGN.md` 第 4、5 节执行。监测产物写入 `%TEMP%`，脚本不修改产品代码，也不提交运行时生成的内容。

English: to remove external-network differences, run `setup-local-env.ps1` first; it creates a copy of the executable and an independent config in `tests/app\`, then mounts the local service, and `teardown-local-env.ps1` reverses that. To connect to an existing service instead, enter `large-file-cache`, copy `config.example.ps1` to `config.ps1`, edit the drive, profile ID and executable path, then follow sections 4 and 5 of `DESIGN.md`. Monitor artifacts go to `%TEMP%`; the scripts neither modify product code nor commit runtime artifacts.

## 约定 / Conventions

中文：脚本只在 Windows PowerShell 5.1 上验证过。它们默认读取同目录的 `config.ps1`，该文件不存在时回退到 `config.example.ps1`。`config.ps1` 含本机路径与服务 ID，`tests/app/` 含构建产物与生成配置，两者均已被 `.gitignore` 排除。

English: the scripts were verified on Windows PowerShell 5.1 only. They read `config.ps1` from the same directory by default and fall back to `config.example.ps1` when it is absent. `config.ps1` holds local paths and a profile ID, while `tests/app/` holds build artifacts and generated config; both are excluded by `.gitignore`.
