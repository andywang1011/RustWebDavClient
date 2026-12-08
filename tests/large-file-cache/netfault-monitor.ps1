param(
    [string] $ConfigFile = (Join-Path $PSScriptRoot 'config.ps1'),
    [int] $DurationOverride = 0,
    [double] $IntervalOverride = 0,
    [string] $OutDirOverride = '',
    [string] $TestFileOverride = ''
)

# Read-only sampler for the fault-injection exercise. Output stays in $OutDir.
# Every sample captures: mount process, mount status heartbeat, spool usage,
# pending queue, visible file size and writeback log events. The target program
# is never modified by this script.

$ErrorActionPreference = 'Stop'
$configPath = if (Test-Path -LiteralPath $ConfigFile) { $ConfigFile } else { Join-Path $PSScriptRoot 'config.example.ps1' }
. $configPath

$DurationSec = if ($DurationOverride -gt 0) { $DurationOverride } else { 300 }
$IntervalSec = if ($IntervalOverride -gt 0) { $IntervalOverride } else { 2.0 }
if ($OutDirOverride) { $OutDir = $OutDirOverride }
$TestFile = if ($TestFileOverride) { $TestFileOverride } else { $FaultTestFile }

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$csvPath = Join-Path $OutDir ('watch-' + $stamp + '.csv')
$eventPath = Join-Path $OutDir ('writeback-events-' + $stamp + '.txt')

$results = New-Object System.Collections.Generic.List[object]
$start = Get-Date

function Get-MountPid([string]$drive, [int]$supervisorPid) {
    $rows = Get-CimInstance Win32_Process -Filter "Name='RustWebDavClient.exe'" -ErrorAction SilentlyContinue
    foreach ($row in $rows) {
        $line = [string]$row.CommandLine
        if ($line -match '--mount' -and $line -match ([regex]::Escape($drive))) {
            return [int]$row.ProcessId
        }
    }
    return 0
}

function Get-SpoolUsage([string]$dir) {
    $files = 0
    $bytes = [long]0
    if (Test-Path -LiteralPath $dir) {
        foreach ($f in Get-ChildItem -LiteralPath $dir -Filter '*.tmp' -File -ErrorAction SilentlyContinue) {
            $files++
            $bytes += $f.Length
        }
    }
    return @($files, $bytes)
}

function Get-PendingInfo([string]$dir) {
    $path = Join-Path $dir 'pending.json'
    $count = 0
    $maxAttempts = 0
    $nextIn = ''
    $parseState = 'ABSENT'
    if (Test-Path -LiteralPath $path) {
        try {
            # The last_error field may contain a non-UTF-8 server message. Read
            # bytes and decode with replacement so one bad string cannot make
            # the whole queue look empty. ConvertFrom-Json on raw text was the
            # cause of the earlier UNREADABLE_PENDING false reading.
            $bytes = [System.IO.File]::ReadAllBytes($path)
            $text = [System.Text.Encoding]::UTF8.GetString($bytes)
            if ([string]::IsNullOrWhiteSpace($text)) {
                $parseState = 'EMPTY'
            } else {
                $items = $text | ConvertFrom-Json -ErrorAction Stop
                if ($items -is [array]) {
                    $count = $items.Count
                    foreach ($item in $items) {
                        if ($item.attempts -gt $maxAttempts) { $maxAttempts = [int]$item.attempts }
                        if ($item.next_attempt) {
                            $wait = [int64]$item.next_attempt - [int64]([DateTimeOffset]::UtcNow.ToUnixTimeSeconds())
                            if ($wait -lt 0) { $wait = 0 }
                            $nextIn = "$wait"
                        }
                    }
                    $parseState = 'OK'
                } else {
                    $parseState = 'UNEXPECTED_SHAPE'
                }
            }
        } catch {
            # Fall back to regex extraction so the queue count survives a bad
            # string. The count is derived from spool_file keys, which are
            # generated locally and always ASCII-safe.
            try {
                $raw = [System.IO.File]::ReadAllText($path)
                $count = ([regex]::Matches($raw, '"spool_file"\s*:')).Count
                $am = [regex]::Matches($raw, '"attempts"\s*:\s*(\d+)')
                foreach ($m in $am) {
                    $v = [int]$m.Groups[1].Value
                    if ($v -gt $maxAttempts) { $maxAttempts = $v }
                }
                $parseState = 'PARTIAL'
            } catch {
                $parseState = 'UNREADABLE'
            }
        }
    }
    return @($count, $maxAttempts, $nextIn, $parseState)
}

function Get-VisibleBytes([string]$path) {
    if (Test-Path -LiteralPath $path) {
        try { return [long](Get-Item -LiteralPath $path).Length } catch { return -1 }
    }
    return -1
}

function Read-WritebackEvents {
    $found = @()
    if (-not (Test-Path -LiteralPath $LogFile)) { return $found }
    $lines = @(Get-Content -LiteralPath $LogFile -ErrorAction SilentlyContinue)
    $startIndex = [Math]::Max(0, $lines.Count - 40)
    for ($i = $startIndex; $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match '\[WRITEBACK\]\s*(\{.*\})') {
            $found += $Matches[1]
        }
    }
    return $found
}

Write-Output ('Watch CSV: ' + $csvPath)
Write-Output ('Events: ' + $eventPath)

while ((Get-Date) -lt $start.AddSeconds($DurationSec)) {
    $now = Get-Date
    $elapsed = [math]::Round(($now - $start).TotalSeconds, 1)

    $mountPid = Get-MountPid $Drive 0
    $statusPid = 0
    $statusState = ''
    $heartbeatAge = ''
    if (Test-Path -LiteralPath $StatusFile) {
        try {
            $st = Get-Content -LiteralPath $StatusFile -Raw | ConvertFrom-Json
            $statusPid = [int]$st.pid
            $statusState = [string]$st.state
            $hb = [int64]$st.heartbeat
            $nowSec = [int64]([DateTimeOffset]::UtcNow.ToUnixTimeSeconds())
            $heartbeatAge = [string]($nowSec - $hb)
        } catch {
            $statusState = 'UNREADABLE'
        }
    }

    $spool = Get-SpoolUsage $SpoolDir
    $pending = Get-PendingInfo $SpoolDir
    $visible = Get-VisibleBytes $TestFile
    $events = Read-WritebackEvents

    if ($events.Count -gt 0) {
        Add-Content -LiteralPath $eventPath -Value (($events | ForEach-Object { $now.ToString('HH:mm:ss') + ' ' + $_ }) -join "`n")
    }

    $results.Add([pscustomobject]@{
        ElapsedSec   = $elapsed
        Time         = $now.ToString('yyyy-MM-dd HH:mm:ss')
        MountPid     = $mountPid
        StatusPid    = $statusPid
        StatusState  = $statusState
        HbAgeSec     = $heartbeatAge
        SpoolFiles   = [int]$spool[0]
        SpoolBytes   = [long]$spool[1]
        PendingItems = [int]$pending[0]
        MaxAttempts  = [int]$pending[1]
        NextInSec    = [string]$pending[2]
        PendingParse = [string]$pending[3]
        VisibleBytes = [long]$visible
        WbEvents     = $events.Count
    })

    Start-Sleep -Milliseconds ([int]($IntervalSec * 1000))
}

$results | Export-Csv -LiteralPath $csvPath -NoTypeInformation -Encoding UTF8
Write-Output ('Samples: ' + $results.Count)
Write-Output ('Monitor finished at ' + (Get-Date).ToString('HH:mm:ss'))
