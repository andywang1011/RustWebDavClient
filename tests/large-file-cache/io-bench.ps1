param(
    [string] $ConfigFile = (Join-Path $PSScriptRoot 'config.ps1'),
    [string] $RootOverride = '',
    [string] $OutDirOverride = ''
)

# Full write/read exercise against the mounted WebDAV drive.
# Files created under $Root live on the mounted drive and are disposable.
# Timings wrap CreateFile through CloseHandle, so any base download performed
# during those calls is included in the measured time. Behaviour of the base
# fill is a product detail; see DESIGN.md for the version history.

$ErrorActionPreference = 'Stop'
$configPath = if (Test-Path -LiteralPath $ConfigFile) { $ConfigFile } else { Join-Path $PSScriptRoot 'config.example.ps1' }
. $configPath

$Root = if ($RootOverride) { $RootOverride } else { ($Drive + '\perf-' + (Get-Date -Format 'HHmmss')) }
if ($OutDirOverride) { $OutDir = $OutDirOverride }

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
New-Item -ItemType Directory -Force -Path $Root | Out-Null
$csvPath = Join-Path $OutDir ('bench-' + (Get-Date -Format 'yyyyMMdd-HHmmss') + '.csv')

$results = New-Object System.Collections.Generic.List[object]
function Time-Op {
    param([string]$Name, [long]$Bytes, [scriptblock]$Body, [string]$Note = '')
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    & $Body
    $sw.Stop()
    $ms = [math]::Round($sw.Elapsed.TotalMilliseconds, 1)
    $results.Add([pscustomobject]@{
        Time = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss.fff')
        Op = $Name
        Bytes = $Bytes
        Ms = $ms
        Note = $Note
    })
    Write-Output ('{0,-30} {1,10} B  {2,9:N1} ms  {3}' -f $Name, $Bytes, $ms, $Note)
}

$small = New-Object byte[] 4096
$mid = New-Object byte[] 1048576
$large = New-Object byte[] 16777216
$rnd = New-Object Random 20261208
$rnd.NextBytes($mid)
for ($i = 0; $i -lt 16; $i++) {
    [System.Buffer]::BlockCopy($mid, 0, $large, ($i * 1048576), 1048576)
}

$smallPath = Join-Path $Root 'small.bin'
$midPath = Join-Path $Root 'mid.bin'
$largePath = Join-Path $Root 'large.bin'

Write-Output ('Bench root: ' + $Root)

Time-Op 'create-small-4KB' 4096 { [IO.File]::WriteAllBytes($smallPath, $small) } 'new file'
Time-Op 'create-mid-1MB' 1048576 { [IO.File]::WriteAllBytes($midPath, $mid) } 'new file'
Time-Op 'create-large-16MB' 16777216 { [IO.File]::WriteAllBytes($largePath, $large) } 'new file'

Time-Op 'overwrite-mid-1MB' 1048576 {
    $copy = New-Object byte[] 1048576
    [System.Buffer]::BlockCopy($mid, 0, $copy, 0, 1048576)
    $copy[0] = 0x7E
    [IO.File]::WriteAllBytes($midPath, $copy)
} 'overwrite disposition'

Time-Op 'open-write-1byte-mid' 1 {
    $fs = [IO.File]::Open($midPath, [IO.FileMode]::Open, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try { $fs.WriteByte(0x41); $fs.Flush() } finally { $fs.Dispose() }
} 'partial write to existing file'

Time-Op 'open-write-1byte-large' 1 {
    $fs = [IO.File]::Open($largePath, [IO.FileMode]::Open, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try { $fs.WriteByte(0x42); $fs.Flush() } finally { $fs.Dispose() }
} 'partial write to 16MB file'

Time-Op 'append-1KB-to-mid' 1024 {
    $fs = [IO.File]::Open($midPath, [IO.FileMode]::Append, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try { $fs.Write($mid, 0, 1024); $fs.Flush() } finally { $fs.Dispose() }
} 'original bytes must be preserved'

Time-Op 'truncate-zero-rewrite-mid' 1048576 {
    $fs = [IO.File]::Open($midPath, [IO.FileMode]::Open, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try { $fs.SetLength(0); $fs.Write($mid, 0, $mid.Length); $fs.Flush() } finally { $fs.Dispose() }
} 'truncate then rewrite'

Time-Op 'read-large-16MB' 16777216 {
    $bytes = [IO.File]::ReadAllBytes($largePath)
    if ($bytes.Length -ne 16777216) { throw ('short read: ' + $bytes.Length) }
} 'fresh handle read'

Time-Op 'random-read-64KB-at-8MB' 65536 {
    $fs = [IO.File]::Open($largePath, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
    try {
        $buf = New-Object byte[] 65536
        $fs.Seek(8388608, [IO.SeekOrigin]::Begin) | Out-Null
        $got = $fs.Read($buf, 0, $buf.Length)
        if ($got -ne 65536) { throw ('short random read: ' + $got) }
    } finally { $fs.Dispose() }
} 'ranged read'

Time-Op 'enumerate-bench-dir' 0 {
    $items = @(Get-ChildItem -LiteralPath $Root -Force)
    if ($items.Count -lt 3) { throw ('unexpected listing count: ' + $items.Count) }
} 'directory listing'

$results | Export-Csv -LiteralPath $csvPath -NoTypeInformation -Encoding UTF8
Write-Output ''
Write-Output ('Bench CSV: ' + $csvPath)
Write-Output ('Bench root: ' + $Root)
Write-Output ('Cleanup command: Remove-Item -LiteralPath ' + $Root + ' -Recurse -Force')
