<#
.SYNOPSIS
Build the WinFsp-enabled WebDAV client with the Visual Studio MSVC toolchain.

.DESCRIPTION
winfsp-rs requires the MSVC or gnu-llvm ABI. This script sets up the minimal
MSVC environment (PATH / INCLUDE / LIB) for rustc so it can find link.exe,
kernel32.lib and the Windows SDK headers. It does not change the global rustup
default toolchain. The default profile is Release so the exe, DLL output path
and auto-start examples all point at target\release; pass -DebugBuild for a
faster development build.
#>
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$CargoArgs = @(),
    [switch]$DebugBuild
)

$ErrorActionPreference = 'Stop'

$vsRoot = 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools'
$sdkRoot = 'C:\Program Files (x86)\Windows Kits\10'

# The installation may live under a different account than the caller.
$cargoCandidates = @(
    (Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'),
    'C:\Users\ssptest\.cargo\bin\cargo.exe'
) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -Unique
$cargoExe = $cargoCandidates | Select-Object -First 1
if (-not $cargoExe) {
    throw "cargo.exe not found. Expected in %USERPROFILE%\.cargo\bin or C:\Users\ssptest\.cargo\bin"
}
$cargoHome = Split-Path (Split-Path $cargoExe -Parent) -Parent
$rustupHome = Join-Path (Split-Path $cargoHome -Parent) '.rustup'
$env:CARGO_HOME = $cargoHome
$env:RUSTUP_HOME = $rustupHome

$libclangCandidates = @(
    (Join-Path $env:LOCALAPPDATA 'WebDavClient\libclang\libclang.dll'),
    'C:\Users\ssptest\AppData\Local\WebDavClient\libclang\libclang.dll'
) | Where-Object { $_ -and (Test-Path $_) }
$libclangDll = $libclangCandidates | Select-Object -First 1

$msvcRoot = Join-Path $vsRoot 'VC\Tools\MSVC'
$sdkLibRoot = Join-Path $sdkRoot 'Lib'

if (-not (Test-Path $msvcRoot)) {
    throw "MSVC toolchain not found at $msvcRoot"
}
if (-not (Test-Path $sdkLibRoot)) {
    throw "Windows SDK not found at $sdkRoot"
}

$msvc = Get-ChildItem $msvcRoot -Directory |
    Sort-Object { [version]($_.Name -replace '[^\d.].*$', '') } -Descending |
    Select-Object -First 1
$sdk = Get-ChildItem $sdkLibRoot -Directory |
    Sort-Object Name -Descending |
    Select-Object -First 1

$msvcBin = Join-Path $msvc.FullName 'bin\Hostx64\x64'
$env:PATH = "$(Split-Path $cargoExe -Parent);$msvcBin;$env:PATH"
$env:INCLUDE = @(
    (Join-Path $msvc.FullName 'include'),
    (Join-Path $sdkRoot "Include\$($sdk.Name)\ucrt"),
    (Join-Path $sdkRoot "Include\$($sdk.Name)\um"),
    (Join-Path $sdkRoot "Include\$($sdk.Name)\shared")
) -join ';'
$env:LIB = @(
    (Join-Path $msvc.FullName 'lib\x64'),
    (Join-Path $sdkRoot "Lib\$($sdk.Name)\ucrt\x64"),
    (Join-Path $sdkRoot "Lib\$($sdk.Name)\um\x64")
) -join ';'

# winfsp-sys uses bindgen, which needs libclang at build time.
if ($libclangDll) {
    $env:LIBCLANG_PATH = Split-Path $libclangDll -Parent
}

$projectRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
# Accept `build` (default), `test` or `clippy` as the first argument so the
# whole verification loop uses the same MSVC environment.
$command = 'build'
$rest = @($CargoArgs)
if ($CargoArgs.Count -gt 0 -and @('build', 'test', 'clippy') -contains $CargoArgs[0]) {
    $command = $CargoArgs[0]
    if ($CargoArgs.Count -gt 1) {
        $rest = @($CargoArgs[1..($CargoArgs.Count - 1)])
    } else {
        $rest = @()
    }
}
# Keep the Cargo profile, DLL output path and README examples on the same
# profile. Explicit `--release` in the passthrough args wins; otherwise the
# -DebugBuild switch decides (default Release).
$explicitRelease = $rest -contains '--release'
$profileDir = if ($explicitRelease -or -not $DebugBuild) { 'release' } else { 'debug' }
if ($profileDir -eq 'release' -and -not $explicitRelease) {
    $rest += '--release'
}
$env:WINFSP_DLL_OUTPUT_PATH = Join-Path $projectRoot "target\$profileDir"

Push-Location $projectRoot
try {
    $env:RUSTUP_TOOLCHAIN = 'stable-x86_64-pc-windows-msvc'
    $ErrorActionPreference = 'Continue'
    & $cargoExe $command --features winfsp @rest
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }
}
finally {
    Pop-Location
}
