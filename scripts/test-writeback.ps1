<#
.SYNOPSIS
验证 WinFsp 网络盘的写回失败上报与自动重试。

.DESCRIPTION
无需让服务器真的断网：脚本给挂载进程设置 WEBDAV_WRITEBACK_FAIL_SECONDS，
在指定秒数内强制 PUT 失败。随后在盘符上写入一个临时文件并关闭句柄，
检查 spool / pending.json 与 exe 同目录 logs\YYYYMMDD.log，等待后台重试成功，最后读取日志。

脚本会自动关闭测试期间弹出的“WebDAV 写回失败”提示框，结束后停止挂载进程、
删除测试文件并恢复环境变量。需要先用 GUI 保存过一个可用的连接。
#>
param(
    [string]$Drive = 'X:',
    [string]$ExePath = '',
    [int]$FailSeconds = 30,
    [int]$WaitTimeoutSeconds = 180,
    [switch]$KeepMount,
    [switch]$KeepDialog,
    [switch]$DebugBuild
)

$ErrorActionPreference = 'Stop'
$projectRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path

if (-not $ExePath) {
    # Match build-winfsp.ps1: Release by default, -DebugBuild for development.
    $profileDir = if ($DebugBuild) { 'debug' } else { 'release' }
    $ExePath = Join-Path $projectRoot "target\$profileDir\RustWebDavClient.exe"
}
if (-not $ExePath -or -not (Test-Path $ExePath)) {
    $buildHint = if ($DebugBuild) { '-DebugBuild' } else { '' }
    throw "找不到可执行文件。请先运行 scripts\build-winfsp.ps1 $buildHint。"
}
# winfsp-x64.dll is embedded in the exe and released next to it on first
# mount, so a missing DLL here is not an error.

$driveRoot = $Drive + '\'
if (Test-Path $driveRoot) {
    throw "$Drive 已挂载。请先关闭原有挂载进程再运行本脚本。"
}
$running = Get-CimInstance Win32_Process -Filter "Name = 'RustWebDavClient.exe'" -ErrorAction SilentlyContinue
if ($running) {
    throw "已有 RustWebDavClient.exe 进程在运行（PID: $($running.ProcessId -join ', ')），请先关闭。"
}

# PowerShell 5.1 Start-Process throws when the environment contains
# case-variant duplicates (e.g. HTTPS_PROXY and https_proxy). Remove the
# lowercase variants through the .NET API, which does not build the provider
# dictionary that Get-ChildItem Env: uses.
foreach ($name in @('https_proxy', 'http_proxy', 'all_proxy', 'no_proxy', 'ftp_proxy')) {
    $value = [Environment]::GetEnvironmentVariable($name)
    if ($null -ne $value) {
        [Environment]::SetEnvironmentVariable($name, $null)
        $upper = $name.ToUpperInvariant()
        if ($null -eq [Environment]::GetEnvironmentVariable($upper)) {
            [Environment]::SetEnvironmentVariable($upper, $value)
        }
    }
}

if (-not ('WebDialogHelper' -as [type])) {
    Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class WebDialogHelper {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern IntPtr FindWindow(string className, string windowName);
    [DllImport("user32.dll")]
    public static extern bool PostMessage(IntPtr hWnd, uint msg, IntPtr wParam, IntPtr lParam);
}
'@
}
function Dismiss-FailureDialog {
    if ($KeepDialog) { return }
    $handle = [WebDialogHelper]::FindWindow($null, 'WebDAV 写回失败')
    if ($handle -ne [IntPtr]::Zero) {
        [void][WebDialogHelper]::PostMessage($handle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) # WM_CLOSE
    }
}

function Get-PendingForTest([string]$pendingFile, [string]$needle) {
    if (-not (Test-Path $pendingFile)) { return @() }
    $raw = Get-Content $pendingFile -Raw -Encoding UTF8 -ErrorAction SilentlyContinue
    if (-not $raw) { return @() }
    try {
        $items = $raw | ConvertFrom-Json
    } catch {
        return @()
    }
    @($items | Where-Object { $_.path -like "*$needle*" })
}

$spoolDir = Join-Path $env:TEMP 'RustWebDavClient-spool'
$pendingFile = Join-Path $spoolDir 'pending.json'
# All diagnostics now live in <exe dir>\logs\YYYYMMDD.log (local date).
$logDir = Join-Path (Split-Path $ExePath -Parent) 'logs'
$today = Get-Date -Format yyyyMMdd
$logFile = Join-Path $logDir "$today.log"
$appLog = $logFile
$testName = "writeback-test-$(Get-Date -Format yyyyMMdd-HHmmss).txt"
$remotePath = $driveRoot + $testName
$content = "writeback retry probe $testName"

$oldFail = $env:WEBDAV_WRITEBACK_FAIL_SECONDS
$proc = $null
try {
    New-Item -ItemType Directory -Path $spoolDir -Force | Out-Null
    $stderrFile = Join-Path $env:TEMP "webdav-mount-$testName.stderr.log"
    $env:WEBDAV_WRITEBACK_FAIL_SECONDS = "$FailSeconds"
    $proc = Start-Process -FilePath $ExePath -ArgumentList @('--mount', $Drive) -PassThru -WindowStyle Hidden -RedirectStandardError $stderrFile

    Write-Host "等待 $Drive 挂载..." -ForegroundColor Cyan
    $deadline = (Get-Date).AddSeconds(20)
    while (-not (Test-Path $driveRoot) -and (Get-Date) -lt $deadline) {
        if ($proc.HasExited) { throw "挂载进程提前退出，退出码 $($proc.ExitCode)。日志: $appLog" }
        Start-Sleep -Milliseconds 500
    }
    if (-not (Test-Path $driveRoot)) { throw "20 秒内未挂载 ${Drive}。日志: $appLog" }
    Write-Host "已挂载，故障注入窗口 ${FailSeconds}s" -ForegroundColor Green

    # 写入并关闭句柄；flush 可能返回 NTSTATUS，所以捕获异常后继续验证队列。
    try {
        [System.IO.File]::WriteAllText($remotePath, $content)
        Write-Host "写入调用返回成功" -ForegroundColor Yellow
    } catch {
        Write-Host "写入调用报告错误（预期现象）：$($_.Exception.Message)" -ForegroundColor Yellow
    }

    Start-Sleep -Seconds 2
    Dismiss-FailureDialog
    $queued = Get-PendingForTest $pendingFile $testName
    Write-Host "`n=== 故障后立即检查 ===" -ForegroundColor Cyan
    if ($queued.Count -eq 0) {
        Write-Host "pending.json 中没有该测试文件（可能尚未入队，请查看日志）" -ForegroundColor Red
    } else {
        foreach ($item in $queued) {
            Write-Host ("路径: {0}`n缓存: {1}`n尝试次数: {2}`n错误: {3}" -f $item.path, $item.spool_file, $item.attempts, $item.last_error)
            $spoolPath = Join-Path $spoolDir $item.spool_file
            Write-Host ("spool 保留: {0}" -f (Test-Path $spoolPath))
        }
    }

    Write-Host "`n等待后台重试成功（最长 $WaitTimeoutSeconds 秒）..." -ForegroundColor Cyan
    $deadline = (Get-Date).AddSeconds($WaitTimeoutSeconds)
    $succeeded = $false
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Seconds 2
        Dismiss-FailureDialog
        if ((Get-PendingForTest $pendingFile $testName).Count -eq 0) {
            $succeeded = $true
            break
        }
    }
    Write-Host ("重试结果: {0}" -f $(if ($succeeded) { '成功（队列已清空）' } else { '超时，仍待重试' })) -ForegroundColor $(if ($succeeded) { 'Green' } else { 'Red' })

    if ($succeeded) {
        try {
            $actual = [System.IO.File]::ReadAllText($remotePath)
            Write-Host ("回读校验: {0}" -f $(if ($actual -eq $content) { '一致' } else { "不一致（${actual}）" }))
        } catch {
            Write-Host "回读失败：$($_.Exception.Message)" -ForegroundColor Red
        }
    }

    Write-Host "`n=== $today.log（本次测试相关）===" -ForegroundColor Cyan
    if (Test-Path $logFile) {
        Get-Content $logFile -Encoding UTF8 | Where-Object { $_ -like "*$testName*" } | Select-Object -Last 30
    } else {
        Write-Host "日志文件不存在：$logFile"
    }
    Write-Host "`n日志完整路径: $logFile"
    Write-Host "启动日志: $appLog"
}
finally {
    if (-not $KeepMount -and $proc -and -not $proc.HasExited) {
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
        Write-Host "已停止挂载进程。" -ForegroundColor Cyan
    }
    if ($null -eq $oldFail) {
        Remove-Item Env:WEBDAV_WRITEBACK_FAIL_SECONDS -ErrorAction SilentlyContinue
    } else {
        $env:WEBDAV_WRITEBACK_FAIL_SECONDS = $oldFail
    }
    if (Test-Path $remotePath) {
        try {
            [System.IO.File]::Delete($remotePath)
            Write-Host "已删除测试文件。" -ForegroundColor Cyan
        } catch {
            Write-Host "测试文件删除失败：$($_.Exception.Message)" -ForegroundColor Red
        }
    }
}
