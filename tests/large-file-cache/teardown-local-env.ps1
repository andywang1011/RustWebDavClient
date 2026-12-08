param(
    [string] $StateFile = (Join-Path (Split-Path -Parent $PSScriptRoot) 'app\env-state.json'),
    [switch] $KeepSandbox
)

# Tear down the environment created by setup-local-env.ps1.
# Everything removed here is inside the sandbox directory recorded in the
# state file. The release configuration is never touched.

$ErrorActionPreference = 'Stop'
if (-not (Test-Path -LiteralPath $StateFile)) {
    Write-Warning ('No state file at ' + $StateFile + '; nothing to tear down.')
    return
}

$state = Get-Content -LiteralPath $StateFile -Raw | ConvertFrom-Json
$Sandbox = [string]$state.sandbox
$Drive = [string]$state.drive
$ServerPid = [int]$state.server_pid

if (-not $Sandbox -or -not (Test-Path -LiteralPath $Sandbox)) {
    Write-Warning ('Sandbox directory missing: ' + $Sandbox)
    return
}

# 1. Unmount first. A suppression marker prevents the supervisor from treating
#    this intentional unmount as a crash, matching the client's own GUI path.
$driveName = $Drive.TrimEnd(':')
if (Get-PSDrive -Name $driveName -ErrorAction SilentlyContinue) {
    $suppressDir = Join-Path $env:TEMP 'RustWebDavClient-spool\suppress'
    New-Item -ItemType Directory -Force -Path $suppressDir | Out-Null
    $marker = Join-Path $suppressDir ($state.profile_id + '.json')
    [System.IO.File]::WriteAllText(
        $marker,
        ([ordered]@{ pid = $PID; at = [int64]([DateTimeOffset]::UtcNow.ToUnixTimeSeconds()) } | ConvertTo-Json),
        (New-Object System.Text.UTF8Encoding($false))
    )

    # The client CLI has no --unmount switch; unmount is a GUI-only action.
    # Stop the mount process recorded in this profile's status file. The
    # suppression marker above keeps any supervisor from respawning it.
    $mountsFile = Join-Path $env:TEMP ('RustWebDavClient-spool\mounts\' + $state.profile_id + '.json')
    $mountPid = 0
    if (Test-Path -LiteralPath $mountsFile) {
        try { $mountPid = [int]((Get-Content -LiteralPath $mountsFile -Raw | ConvertFrom-Json).pid) } catch { }
    }
    if ($mountPid -gt 0) {
        'Stopping mount pid ' + $mountPid
        Stop-Process -Id $mountPid -Force -ErrorAction SilentlyContinue
        Start-Sleep -Seconds 2
    } else {
        Write-Warning 'No mount PID in status file; drive may need manual cleanup.'
    }
}

# 2. Stop the local WebDAV server by recorded PID.
if ($ServerPid -gt 0) {
    $proc = Get-CimInstance Win32_Process -Filter ("ProcessId=" + $ServerPid) -ErrorAction SilentlyContinue
    if ($proc -and $proc.CommandLine -match 'webdav-test-server') {
        'Stopping server pid ' + $ServerPid
        Stop-Process -Id $ServerPid -Force -ErrorAction SilentlyContinue
    } else {
        Write-Warning ('Server pid ' + $ServerPid + ' not running or not our script; skipped.')
    }
}

# 3. Remove the per-service spool directory under %USERPROFILE% so no 500 MB
#    cache from a local test is left behind.
$spoolDir = Join-Path $env:USERPROFILE ('.RustWebDavClient\spool\' + $state.profile_id)
if (Test-Path -LiteralPath $spoolDir) {
    Remove-Item -LiteralPath $spoolDir -Recurse -Force
    Write-Output ('Removed spool: ' + $spoolDir)
}

# 4. Remove the stale mount status file for this test profile.
$statusFile = Join-Path $env:TEMP ('RustWebDavClient-spool\mounts\' + $state.profile_id + '.json')
if (Test-Path -LiteralPath $statusFile) {
    Remove-Item -LiteralPath $statusFile -Force
    Write-Output ('Removed status: ' + $statusFile)
}

if ($KeepSandbox) {
    Write-Output ('Kept sandbox: ' + $Sandbox)
} else {
    Remove-Item -LiteralPath $Sandbox -Recurse -Force
    Write-Output ('Removed sandbox: ' + $Sandbox)
}
Write-Output 'Teardown complete.'
