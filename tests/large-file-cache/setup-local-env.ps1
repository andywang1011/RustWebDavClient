param(
    [string] $ConfigFile = (Join-Path $PSScriptRoot 'config.ps1'),
    [int] $PortOverride = 0,
    [string] $DriveOverride = '',
    [string] $PythonOverride = '',
    [switch] $SkipMount
)

# Build an isolated local WebDAV test environment in tests\app.
# The copy of the client and its generated connections.json live together so
# config::load() resolves the test config from current_exe(). The real
# connections.json beside the release exe is never read or written. tests\app
# is git-ignored, so no binary or machine-specific config is versioned.
# Steps: create app dir -> copy exe -> write a self-contained config -> start
# the local WebDAV server -> mount the copied exe on the chosen drive.

$ErrorActionPreference = 'Stop'
$configPath = if (Test-Path -LiteralPath $ConfigFile) { $ConfigFile } else { Join-Path $PSScriptRoot 'config.example.ps1' }
. $configPath

$Port = if ($PortOverride -gt 0) { $PortOverride } else { 18765 }
$Drive = if ($DriveOverride) { $DriveOverride } else { 'Z:' }
$ProfileId = 'svc_localtest00000000001'
$ServerScript = Join-Path $PSScriptRoot 'webdav-test-server.py'

# All mutable state lives in tests\app so teardown is a single directory
# removal plus a process stop. That directory is excluded by .gitignore.
$Sandbox = Join-Path (Split-Path -Parent $PSScriptRoot) 'app'
$ServerRoot = Join-Path $Sandbox 'server-root'
$ServerLog = Join-Path $Sandbox 'webdav-server.log'
$ExeCopy = Join-Path $Sandbox 'RustWebDavClient.exe'
$DllCopy = Join-Path $Sandbox 'winfsp-x64.dll'
$StateFile = Join-Path $Sandbox 'env-state.json'

if (-not (Test-Path -LiteralPath $ServerScript)) {
    throw ('Local WebDAV server script not found: ' + $ServerScript)
}
if (-not (Test-Path -LiteralPath $AppExe)) {
    throw ('Release executable not found: ' + $AppExe + '. Build it with build-winfsp.ps1 first.')
}

# Refuse to run against a drive that is already mounted.
if (Get-PSDrive -Name $Drive.TrimEnd(':') -ErrorAction SilentlyContinue) {
    throw ('Drive ' + $Drive + ' is already in use. Choose another -DriveOverride.')
}

New-Item -ItemType Directory -Force -Path $Sandbox | Out-Null
New-Item -ItemType Directory -Force -Path $ServerRoot | Out-Null

# Port conflict check before spawning the server.
$listener = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
if ($listener) {
    throw ('Port ' + $Port + ' is already listening (pid ' + $listener.OwningProcess + ').')
}

Copy-Item -LiteralPath $AppExe -Destination $ExeCopy -Force
$sourceDll = Join-Path (Split-Path -Parent $AppExe) 'winfsp-x64.dll'
if (Test-Path -LiteralPath $sourceDll) {
    Copy-Item -LiteralPath $sourceDll -Destination $DllCopy -Force
} else {
    Write-Warning ('winfsp-x64.dll not found beside ' + $AppExe + '; relying on system WinFsp install.')
}

# Credential fields are left empty: the local server checks no authentication,
# and the client treats empty strings as plaintext by design (config.rs).
$localUrl = 'http://127.0.0.1:' + $Port + '/'
$profile = [ordered]@{
    id = $ProfileId
    name = 'Local WebDAV (test)'
    url = $localUrl
    username = ''
    password = ''
    token = ''
    auth = 'Anonymous'
    accept_invalid_certs = $false
    auto_mount = $false
    drive = $Drive
    cache_mode = 'writes'
}
$config = [ordered]@{
    last_profile = 0
    autostart_enabled = $false
    winfsp_install_declined = $false
    language = 'en-US'
    theme = 'dark'
    profiles = @($profile)
}
# No BOM: config.rs strips a BOM, but UTF-8 without one is the clean case.
[System.IO.File]::WriteAllText(
    (Join-Path $Sandbox 'connections.json'),
    ($config | ConvertTo-Json -Depth 8),
    (New-Object System.Text.UTF8Encoding($false))
)

# Start the server detached from this PowerShell session.
# Resolve python carefully: on Windows `Get-Command python` often returns the
# Microsoft Store execution alias under WindowsApps, which cannot be started
# by Start-Process (exit code 9009). Prefer a real interpreter. The server
# script writes its own log file, so stdout/stderr redirection is unnecessary.
$python = $null
$pythonArgsPrefix = @()
if ($PythonOverride) {
    if (-not (Test-Path -LiteralPath $PythonOverride)) {
        throw ('PythonOverride path does not exist: ' + $PythonOverride)
    }
    $python = $PythonOverride
} else {
    foreach ($candidate in @('python', 'py')) {
        $cmd = Get-Command $candidate -CommandType Application -ErrorAction SilentlyContinue
        if ($cmd -and $cmd.Source -notmatch 'WindowsApps') {
            # A `py` launcher needs the -3 switch to select Python 3.
            $python = $cmd.Source
            if ($candidate -eq 'py') { $pythonArgsPrefix = @('-3') }
            break
        }
    }
}
if (-not $python) {
    throw 'No real Python interpreter found. Install Python, expose py.exe, or pass -PythonOverride <path>.'
}

$argList = @($pythonArgsPrefix) + @($ServerScript, "$Port", $ServerRoot, $ServerLog)
$serverProc = Start-Process -FilePath $python -ArgumentList $argList -PassThru

# Wait for the port to accept connections instead of sleeping a fixed amount.
$ready = $false
for ($i = 0; $i -lt 40; $i++) {
    $c = Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue
    if ($c) { $ready = $true; break }
    if ($serverProc.HasExited) { break }
    Start-Sleep -Milliseconds 250
}
if (-not $ready) {
    throw ('Local WebDAV server did not start. Check that Python 3 is available and see ' + $ServerLog)
}

$state = [ordered]@{
    sandbox = $Sandbox
    port = $Port
    drive = $Drive
    profile_id = $ProfileId
    server_pid = $serverProc.Id
    server_root = $ServerRoot
    started_at = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
}
$state | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath $StateFile -Encoding UTF8

Write-Output ('Sandbox: ' + $Sandbox)
Write-Output ('Config:  ' + (Join-Path $Sandbox 'connections.json'))
Write-Output ('Server:  pid ' + $serverProc.Id + ' on http://127.0.0.1:' + $Port + '/')
Write-Output ('Root:    ' + $ServerRoot)
Write-Output ('State:   ' + $StateFile)

if ($SkipMount) {
    Write-Output 'SkipMount set: no drive was mounted.'
    return
}

# Mount with the sandbox exe so config::load() reads the sandbox config.
& $ExeCopy '--mount' $Drive '--profile' $ProfileId
Start-Sleep -Seconds 3
$mounted = Get-PSDrive -Name $Drive.TrimEnd(':') -ErrorAction SilentlyContinue
if (-not $mounted) {
    throw ('Mount failed. Check the application log and ' + $Sandbox)
}
Write-Output ('Mounted: ' + $Drive + ' (profile ' + $ProfileId + ')')
