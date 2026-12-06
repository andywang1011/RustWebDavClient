param(
    [string]$Drive = 'X:',
    [string]$ProfileId = '',
    [int]$HeartbeatSeconds = 8,
    [switch]$DebugBuild
)

$ErrorActionPreference = 'Stop'

# Follow the same profile as build-winfsp.ps1 instead of hard-coding a path.
$projectRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$profileDir = if ($DebugBuild) { 'debug' } else { 'release' }
$exe = Join-Path $projectRoot "target\$profileDir\RustWebDavClient.exe"
$buildHint = if ($DebugBuild) { '-DebugBuild' } else { '' }
if (-not (Test-Path $exe)) { throw "找不到 exe：$exe（先运行 .\scripts\build-winfsp.ps1 $buildHint）" }

$spool = Join-Path $env:TEMP 'RustWebDavClient-spool'
$mounts = Join-Path $spool 'mounts'

# Resolve the profile id: use the argument, or the first saved profile.
if ([string]::IsNullOrWhiteSpace($ProfileId)) {
    $configCandidates = @(
        (Join-Path (Split-Path $exe -Parent) 'connections.json'),
        (Join-Path $env:APPDATA 'RustWebDavClient\connections.json'),
        (Join-Path $env:APPDATA 'WebDAVClient\connections.json')
    )
    $configPath = $configCandidates | Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $configPath) { throw "找不到配置文件：exe 同目录或 %APPDATA%\RustWebDavClient\connections.json" }
    $config = [System.IO.File]::ReadAllText($configPath, [System.Text.Encoding]::UTF8) | ConvertFrom-Json
    if (@($config.profiles).Count -eq 0) { throw '配置里没有任何服务，请先在 GUI 保存一个连接。' }
    $ProfileId = $config.profiles[0].id
}
$statusFile = Join-Path $mounts "$ProfileId.json"

function Read-Status {
    if (-not (Test-Path $statusFile)) { return $null }
    $text = [System.IO.File]::ReadAllText($statusFile, [System.Text.Encoding]::UTF8)
    return ($text | ConvertFrom-Json)
}

# Clean up any stale status before the run.
if (Test-Path $statusFile) { Remove-Item $statusFile -Force }

# PowerShell 5.1 Start-Process throws on case-variant env duplicates.
foreach ($n in @('https_proxy','http_proxy','all_proxy','no_proxy','ftp_proxy')) {
    $v = [Environment]::GetEnvironmentVariable($n)
    if ($null -ne $v) {
        [Environment]::SetEnvironmentVariable($n, $null)
        $u = $n.ToUpperInvariant()
        if ($null -eq [Environment]::GetEnvironmentVariable($u)) { [Environment]::SetEnvironmentVariable($u, $v) }
    }
}

Write-Host "启动挂载：$Drive  profile=$ProfileId"
$proc = Start-Process -FilePath $exe -ArgumentList @('--mount', $Drive, '--profile', $ProfileId) -PassThru

try {
    # Wait for the drive and the status file to appear.
    $deadline = (Get-Date).AddSeconds(25)
    $status = $null
    while ((Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 500
        if ($proc.HasExited) { throw "挂载进程提前退出，退出码 $($proc.ExitCode)。" }
        $status = Read-Status
        if ($null -ne $status -and $status.state -eq 'mounted' -and (Test-Path "${Drive}\")) { break }
    }

    if ($null -eq $status) { throw '状态文件始终未出现。' }
    Write-Host "首次状态: state=$($status.state) drive=$($status.drive) pid=$($status.pid)"
    if ($status.state -ne 'mounted') { throw "首次状态应为 mounted，实际 $($status.state)。" }
    if ($status.drive -ne $Drive) { throw "盘符不符：期望 $Drive，实际 $($status.drive)。" }
    if ($status.pid -ne $proc.Id) { throw "PID 不符：进程 $($proc.Id)，状态 $($status.pid)。" }
    $firstHeartbeat = [int64]$status.heartbeat
    $startedAt = [int64]$status.started_at

    # Verify the heartbeat advances while the process is alive.
    Write-Host "等待 $HeartbeatSeconds 秒观察心跳刷新..."
    Start-Sleep -Seconds $HeartbeatSeconds
    $status2 = Read-Status
    if ($null -eq $status2) { throw '心跳期间状态文件消失。' }
    $secondHeartbeat = [int64]$status2.heartbeat
    Write-Host "心跳: $firstHeartbeat -> $secondHeartbeat (增量 $($secondHeartbeat - $firstHeartbeat)s)"
    if ($secondHeartbeat -le $firstHeartbeat) { throw '心跳未前进。' }
    if ([int64]$status2.started_at -ne $startedAt) { throw 'started_at 被意外改写。' }

    # Kill the mount process: the drive unmounts and the heartbeat stops.
    Stop-Process -Id $proc.Id -Force
    Start-Sleep -Seconds 1
    $afterKill = Read-Status
    $killedHeartbeat = if ($null -ne $afterKill) { [int64]$afterKill.heartbeat } else { -1 }

    # Wait past the staleness window and confirm the heartbeat no longer moves.
    Write-Host '等待 16 秒越过 15 秒过期窗口...'
    Start-Sleep -Seconds 16
    $staleStatus = Read-Status
    if ($null -ne $staleStatus) {
        $staleHeartbeat = [int64]$staleStatus.heartbeat
        Write-Host "过期后心跳: $killedHeartbeat -> $staleHeartbeat"
        if ($staleHeartbeat -ne $killedHeartbeat) { throw '进程已退出，心跳却仍在前进。' }
    } else {
        Write-Host '状态文件已被扫描清理（stale）。'
    }

    Write-Host 'RESULT: PASS'
}
finally {
    if (-not $proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
    # Leave the status file in place for inspection; it will be reclaimed by scan.
}
