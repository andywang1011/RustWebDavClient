# Copy this file to config.ps1 and edit the values for your machine.
# The scripts dot-source config.ps1; config.example.ps1 is the documented fallback.
# config.ps1 is ignored by git so local paths and profile IDs stay uncommitted.

# Drive letter of an existing mounted WebDAV service. Include the colon.
$Drive = 'X:'

# Profile id from connections.json. The spool directory and status file are
# named after this id, so a wrong value makes every sampler report empty state.
$ProfileId = 'svc_18ee63e6cb5d747000000000'

# Release build of the client. Build it with build-winfsp.ps1 first.
$AppExe = 'D:\coding\RustWebDavClient\target\release\RustWebDavClient.exe'

# Local data root. The client uses %USERPROFILE% for spool and logs, and
# %TEMP% for mount status. Keep these as separate variables so the samplers
# do not hard-code a user name.
$UserProfile = $env:USERPROFILE
$TempRoot = $env:TEMP

$SpoolDir = Join-Path $UserProfile ('.RustWebDavClient\spool\' + $ProfileId)
$StatusFile = Join-Path $TempRoot ('RustWebDavClient-spool\mounts\' + $ProfileId + '.json')
$LogFile = Join-Path $UserProfile ('.RustWebDavClient\logs\' + (Get-Date -Format 'yyyyMMdd') + '.log')

# Where the scripts write their own output. The design keeps artifacts out of
# the repository; %TEMP% is the default.
$OutDir = Join-Path $env:TEMP 'rwc-large-file-cache'

# The file used by the fault-injection exercise. It lives on the mounted drive
# and the script deletes it at the end.
$FaultTestDir = ($Drive + '\nettest')
$FaultTestFile = ($Drive + '\nettest\500mb.bin')
$FaultBytes = 500MB

# Seconds during which WEBDAV_WRITEBACK_FAIL_SECONDS forces every PUT to fail.
# The window must outlast the full write of $FaultTestFile.
$FaultWindowSec = 90

# Mount invocation used by the orchestration notes in DESIGN.md.
$MountArgs = @('--mount', $Drive, '--profile', $ProfileId)
