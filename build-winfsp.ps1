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
    [switch]$DebugBuild,
    # Run a strict clippy pass in the same MSVC environment. The full argument
    # list is built here so callers never have to pass `--` through PowerShell's
    # argument binder, which silently drops a bare `--` (and the flags after it).
    [switch]$Lint
)

$ErrorActionPreference = 'Stop'

$vsRoot = 'C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools'
$sdkRoot = 'C:\Program Files (x86)\Windows Kits\10'

# Resolve cargo from the standard locations, an explicit CARGO_HOME, or PATH.
# No account-specific paths are hardcoded.
$cargoCandidates = @()
if ($env:USERPROFILE) { $cargoCandidates += Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe' }
if ($env:CARGO_HOME) { $cargoCandidates += Join-Path $env:CARGO_HOME 'bin\cargo.exe' }
$cargoCandidates = $cargoCandidates | Where-Object { Test-Path $_ } | Select-Object -Unique
if (-not $cargoCandidates) {
    $onPath = Get-Command cargo -CommandType Application -ErrorAction SilentlyContinue
    if ($onPath) { $cargoCandidates = @($onPath.Source) }
}
$cargoExe = $cargoCandidates | Select-Object -First 1
if (-not $cargoExe) {
    throw 'cargo.exe not found. Install Rust or add cargo to PATH.'
}
# Respect explicitly configured homes; derive them only when absent.
if (-not $env:CARGO_HOME) {
    $env:CARGO_HOME = Split-Path (Split-Path $cargoExe -Parent) -Parent
}
if (-not $env:RUSTUP_HOME) {
    $env:RUSTUP_HOME = Join-Path (Split-Path $env:CARGO_HOME -Parent) '.rustup'
}

$libclangDll = $null
if ($env:LOCALAPPDATA) {
    $candidate = Join-Path $env:LOCALAPPDATA 'RustWebDavClient\libclang\libclang.dll'
    if (Test-Path $candidate) { $libclangDll = $candidate }
}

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

# This script lives at the project root, so $PSScriptRoot is the root.
$projectRoot = $PSScriptRoot
# Accept `build` (default), `test` or `clippy` as the first argument so the
# whole verification loop uses the same MSVC environment.
$command = 'build'
$rest = @($CargoArgs)
if ($Lint) {
    # Build the whole invocation internally: `--` separates cargo flags from
    # rustc flags, and must reach cargo intact. Callers would lose it through
    # PowerShell's ValueFromRemainingArguments binder (a bare `--` is consumed
    # and `-D warnings` gets split), so generate it here instead.
    $command = 'clippy'
    $rest = @('--all-targets', '--', '-D', 'warnings')
} elseif ($CargoArgs.Count -gt 0 -and @('build', 'test', 'clippy') -contains $CargoArgs[0]) {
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
    # Cargo flags must stay before the `--` that separates rustc flags
    # (e.g. `clippy --all-targets -- -D warnings`).
    $withRelease = [System.Collections.Generic.List[string]]::new()
    $inserted = $false
    foreach ($arg in $rest) {
        if (-not $inserted -and $arg -eq '--') {
            $withRelease.Add('--release')
            $inserted = $true
        }
        $withRelease.Add($arg)
    }
    if (-not $inserted) { $withRelease.Add('--release') }
    $rest = $withRelease.ToArray()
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
