param(
    [string] $ConfigFile = (Join-Path $PSScriptRoot 'config.ps1'),
    [int] $SecondsOverride = 0,
    [double] $IntervalOverride = 0,
    [string] $ProcessOverride = '',
    [string] $OutDirOverride = ''
)

# Read-only sampler for RustWebDavClient: per-process disk IO, network
# throughput, physical-disk writes and the application's own event log.
# All output goes to $OutDir; the target program and its config are untouched.

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$configPath = if (Test-Path -LiteralPath $ConfigFile) { $ConfigFile } else { Join-Path $PSScriptRoot 'config.example.ps1' }
. $configPath

$Seconds = if ($SecondsOverride -gt 0) { $SecondsOverride } else { 120 }
$IntervalSec = if ($IntervalOverride -gt 0) { $IntervalOverride } else { 1.0 }
$ProcessName = if ($ProcessOverride) { $ProcessOverride } else { 'RustWebDavClient' }
if ($OutDirOverride) { $OutDir = $OutDirOverride }

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$csvPath = Join-Path $OutDir ('samples-' + $stamp + '.csv')
$summaryPath = Join-Path $OutDir ('summary-' + $stamp + '.txt')
$logPath = $LogFile

function Get-LogLineCount([string]$path) {
    if (-not (Test-Path -LiteralPath $path)) { return 0 }
    $count = 0
    $reader = [System.IO.File]::OpenText($path)
    try {
        while ($null -ne $reader.ReadLine()) { $count++ }
    } finally {
        $reader.Dispose()
    }
    return $count
}

$script:roleCache = @{}
function Get-ProcessRole([int]$procId) {
    if ($script:roleCache.ContainsKey($procId)) { return $script:roleCache[$procId] }
    $role = 'gui-or-other'
    $row = Get-CimInstance Win32_Process -Filter ("ProcessId=" + $procId) -ErrorAction SilentlyContinue
    if ($null -ne $row) {
        $line = [string]$row.CommandLine
        if ($line -match '--mount') { $role = 'mount' }
        elseif ($line -match '--autostart') { $role = 'supervisor' }
        elseif ($line -match '--notify') { $role = 'notify-window' }
        elseif ($line -match '--install-task|--uninstall-task') { $role = 'task-setup' }
    }
    $script:roleCache[$procId] = $role
    return $role
}

$start = Get-Date
$logLinesBefore = Get-LogLineCount $logPath
$rows = New-Object System.Collections.Generic.List[object]
$watch = [System.Diagnostics.Stopwatch]::StartNew()
$last = 0.0
$warmup = $true
$samples = 0
$ticks = 0

Write-Output ('Sampling ' + $Seconds + 's into ' + $csvPath)

while ($watch.Elapsed.TotalSeconds -lt $Seconds) {
    $procs = @(Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -like ($ProcessName + '*') })
    $net = @(Get-CimInstance Win32_PerfFormattedData_Tcpip_NetworkInterface -ErrorAction SilentlyContinue)
    $disks = @(Get-CimInstance Win32_PerfFormattedData_PerfDisk_PhysicalDisk -ErrorAction SilentlyContinue)

    $netSent = 0.0
    $netRecv = 0.0
    foreach ($n in $net) {
        $netSent += [double]$n.BytesSentPersec
        $netRecv += [double]$n.BytesReceivedPersec
    }
    $diskWrite = 0.0
    $diskRead = 0.0
    foreach ($d in $disks) {
        if ($d.Name -eq '_Total') {
            $diskWrite = [double]$d.DiskWriteBytesPersec
            $diskRead = [double]$d.DiskReadBytesPersec
        }
    }

    $now = $watch.Elapsed.TotalSeconds
    $delta = $now - $last
    $last = $now

    if (-not $warmup -and $delta -gt 0) {
        $stampRow = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss.fff')
        $sumWrite = 0.0
        $sumRead = 0.0
        foreach ($p in $procs) {
            $w = [double]$p.IOWriteBytesPersec
            $r = [double]$p.IOReadBytesPersec
            $sumWrite += $w
            $sumRead += $r
            $pidNum = [int]$p.IDProcess
            $rows.Add([pscustomobject]@{
                Time = $stampRow
                DeltaSec = [math]::Round($delta, 3)
                Pid = $pidNum
                Role = (Get-ProcessRole $pidNum)
                InstanceName = $p.Name
                WriteBytesPerSec = [math]::Round($w, 1)
                ReadBytesPerSec = [math]::Round($r, 1)
                WriteOpsPerSec = [math]::Round([double]$p.IOWriteOperationsPersec, 2)
                ReadOpsPerSec = [math]::Round([double]$p.IOReadOperationsPersec, 2)
                OtherOpsPerSec = [math]::Round([double]$p.IOOtherOperationsPersec, 2)
                OtherBytesPerSec = [math]::Round([double]$p.IOOtherBytesPersec, 1)
                NetSentBytesPerSec = [math]::Round($netSent, 1)
                NetRecvBytesPerSec = [math]::Round($netRecv, 1)
                DiskWriteBytesPerSec = [math]::Round($diskWrite, 1)
                DiskReadBytesPerSec = [math]::Round($diskRead, 1)
            })
        }
        $rows.Add([pscustomobject]@{
            Time = $stampRow
            DeltaSec = [math]::Round($delta, 3)
            Pid = 0
            Role = 'TOTAL'
            InstanceName = 'TOTAL'
            WriteBytesPerSec = [math]::Round($sumWrite, 1)
            ReadBytesPerSec = [math]::Round($sumRead, 1)
            WriteOpsPerSec = 0
            ReadOpsPerSec = 0
            OtherOpsPerSec = 0
            OtherBytesPerSec = 0
            NetSentBytesPerSec = [math]::Round($netSent, 1)
            NetRecvBytesPerSec = [math]::Round($netRecv, 1)
            DiskWriteBytesPerSec = [math]::Round($diskWrite, 1)
            DiskReadBytesPerSec = [math]::Round($diskRead, 1)
        })
        $samples++
    } else {
        $warmup = $false
    }

    $ticks++
    $sleepMs = [int](($ticks * $IntervalSec * 1000) - $watch.Elapsed.TotalMilliseconds)
    if ($sleepMs -lt 20) { $sleepMs = 20 }
    Start-Sleep -Milliseconds $sleepMs
}

$watch.Stop()
$elapsed = $watch.Elapsed.TotalSeconds
$rows | Export-Csv -LiteralPath $csvPath -NoTypeInformation -Encoding UTF8

$logLinesAfter = Get-LogLineCount $logPath
$logNewLines = $logLinesAfter - $logLinesBefore
if ($logNewLines -lt 0) { $logNewLines = 0 }

$eventCounts = @{}
$pidCounts = @{}
if (Test-Path -LiteralPath $logPath) {
    $reader = [System.IO.File]::OpenText($logPath)
    try {
        $lineNo = 0
        while ($null -ne ($line = $reader.ReadLine())) {
            $lineNo++
            if ($lineNo -le $logLinesBefore) { continue }
            if ($line -match '"event"\s*:\s*"([^"]+)"') {
                $ev = $matches[1]
                if ($eventCounts.ContainsKey($ev)) { $eventCounts[$ev]++ } else { $eventCounts[$ev] = 1 }
            }
            if ($line -match '\[pid=(\d+)\]') {
                $lp = $matches[1]
                if ($pidCounts.ContainsKey($lp)) { $pidCounts[$lp]++ } else { $pidCounts[$lp] = 1 }
            }
        }
    } finally {
        $reader.Dispose()
    }
}

function Format-Bytes([double]$value) {
    if ($value -lt 1024) { return ('{0:N0} B' -f $value) }
    if ($value -lt 1048576) { return ('{0:N1} KB' -f ($value / 1024)) }
    if ($value -lt 1073741824) { return ('{0:N1} MB' -f ($value / 1048576)) }
    return ('{0:N2} GB' -f ($value / 1073741824))
}

$out = New-Object System.Collections.Generic.List[string]
$out.Add('RustWebDavClient IO / network monitor')
$out.Add(('Window: ' + $start.ToString('yyyy-MM-dd HH:mm:ss') + ' for {0:N1}s, {1} samples' -f $elapsed, $samples))
$out.Add(('CSV: ' + $csvPath))
$out.Add(('Log: ' + $logPath + '  (+' + $logNewLines + ' lines)'))
$out.Add('')
$out.Add('==Per process (bytes accumulated from per-second rates)==')

$byPid = @{}
foreach ($r in $rows) {
    if ($r.Role -eq 'TOTAL') { continue }
    $key = [string]$r.Pid
    if (-not $byPid.ContainsKey($key)) {
        $byPid[$key] = @{ Pid = $r.Pid; Role = $r.Role; Write = 0.0; Read = 0.0; WOps = 0.0; ROps = 0.0; OOps = 0.0; PeakW = 0.0; Count = 0 }
    }
    $slot = $byPid[$key]
    $d = [double]$r.DeltaSec
    $slot.Write += [double]$r.WriteBytesPerSec * $d
    $slot.Read += [double]$r.ReadBytesPerSec * $d
    $slot.WOps += [double]$r.WriteOpsPerSec * $d
    $slot.ROps += [double]$r.ReadOpsPerSec * $d
    $slot.OOps += [double]$r.OtherOpsPerSec * $d
    if ([double]$r.WriteBytesPerSec -gt $slot.PeakW) { $slot.PeakW = [double]$r.WriteBytesPerSec }
    $slot.Count++
}
foreach ($key in ($byPid.Keys | Sort-Object)) {
    $s = $byPid[$key]
    $out.Add(('  pid={0} role={1}: write={2} read={3} writeOps={4:N0} readOps={5:N0} otherOps={6:N0} peakWrite={7}/s' -f $s.Pid, $s.Role, (Format-Bytes $s.Write), (Format-Bytes $s.Read), $s.WOps, $s.ROps, $s.OOps, (Format-Bytes $s.PeakW)))
}

$totals = @($rows | Where-Object { $_.Role -eq 'TOTAL' })
$nSent = 0.0
$nRecv = 0.0
$dWrite = 0.0
$peakNet = 0.0
$peakDisk = 0.0
foreach ($t in $totals) {
    $d = [double]$t.DeltaSec
    $nSent += [double]$t.NetSentBytesPerSec * $d
    $nRecv += [double]$t.NetRecvBytesPerSec * $d
    $dWrite += [double]$t.DiskWriteBytesPerSec * $d
    $through = [double]$t.NetSentBytesPerSec + [double]$t.NetRecvBytesPerSec
    if ($through -gt $peakNet) { $peakNet = $through }
    if ([double]$t.DiskWriteBytesPerSec -gt $peakDisk) { $peakDisk = [double]$t.DiskWriteBytesPerSec }
}
$out.Add('')
$out.Add('==Network (all interfaces, summed)==')
$out.Add(('  sent=' + (Format-Bytes $nSent) + '  recv=' + (Format-Bytes $nRecv) + '  peak throughput=' + (Format-Bytes $peakNet) + '/s'))
$out.Add('==Physical disk==')
$out.Add(('  writes=' + (Format-Bytes $dWrite) + '  peak=' + (Format-Bytes $peakDisk) + '/s'))
$out.Add('')
$out.Add('==Log events during the window (top 20)==')
foreach ($ev in ($eventCounts.Keys | Sort-Object { $eventCounts[$_] } -Descending | Select-Object -First 20)) {
    $out.Add(('  {0,-28} {1}' -f $ev, $eventCounts[$ev]))
}
$out.Add('==Log lines by pid (top 10)==')
foreach ($p in ($pidCounts.Keys | Sort-Object { $pidCounts[$_] } -Descending | Select-Object -First 10)) {
    $out.Add(('  pid={0,-8} {1}' -f $p, $pidCounts[$p]))
}
$out.Add('')
$out.Add('Note: first sample is discarded as counter warm-up. Rates are summed as rate*interval.')
$out.Add('Note: disk/network counters are machine-wide; filter other busy applications when interpreting.')

$out | Set-Content -LiteralPath $summaryPath -Encoding UTF8
$out | ForEach-Object { Write-Output $_ }
Write-Output ('SUMMARY: ' + $summaryPath)
