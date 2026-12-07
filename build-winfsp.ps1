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

# Resolve the version from git: the tag on HEAD when there is one, otherwise
# the nearest release tag behind it. `describe` walks history, so commits made
# after a release inherit that release's version instead of dropping back to
# whatever Cargo.toml happens to say. Returns $null when the repository has no
# version tag at all, which the caller treats as a fatal error.
function Get-ResolvedVersion {
    param([string]$Root)

    $tag = $null
    try {
        $tag = & git -C $Root describe --tags --abbrev=0 --match 'v[0-9]*' 2>$null
        if ($LASTEXITCODE -ne 0) { $tag = $null }
    } catch {
        # git unavailable or not a repository — no version can be resolved.
        $tag = $null
    }
    if (-not $tag) { return $null }

    $tag = "$tag".Trim()
    if ($tag -notmatch '^v(\d+\.\d+\.\d+)$') {
        return $null
    }
    $version = $Matches[1]

    # How far HEAD has moved past the tag, so the caller can say out loud that
    # the build is inheriting an older release number.
    $ahead = 0
    try {
        $count = & git -C $Root rev-list --count "$tag..HEAD" 2>$null
        if ($LASTEXITCODE -eq 0 -and $count) { $ahead = [int]$count }
    } catch {
        $ahead = 0
    }

    return @{ Version = $version; Tag = $tag; Ahead = $ahead }
}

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

$manifestPath = Join-Path $projectRoot 'Cargo.toml'
$lockPath = Join-Path $projectRoot 'Cargo.lock'
$manifestBackup = $null
$lockBackup = $null
$keepInjection = $false
$exitCode = 0

# Resolve before touching any file: a repository without a version tag must
# stop here rather than produce a binary carrying a stale manifest version.
# Kept ASCII-only on purpose: Windows PowerShell 5.1 reads this file in the
# OEM code page, so a non-ASCII dash would print as mojibake.
$resolved = Get-ResolvedVersion -Root $projectRoot
if ($null -eq $resolved) {
    Write-Host ''
    Write-Host '  ================================================================' -ForegroundColor Red
    Write-Host '   BUILD ABORTED: no version tag found' -ForegroundColor Red
    Write-Host '  ================================================================' -ForegroundColor Red
    Write-Host '   The version comes from git, not from Cargo.toml, so the exe'
    Write-Host '   cannot be labelled without a tag.'
    Write-Host ''
    Write-Host '   Create a tag in this repository and try again:'
    Write-Host "     git tag -a v0.1.8 -m `"Release v0.1.8`"" -ForegroundColor Yellow
    Write-Host '   A fresh clone may simply be missing the tags:'
    Write-Host '     git fetch --tags' -ForegroundColor Yellow
    Write-Host ''
    exit 1
}

Push-Location $projectRoot
try {
    # Inject the tag version into the manifest before building. Cargo then
    # derives everything from CARGO_PKG_VERSION: its own `Compiling ... vX`
    # line, build.rs's VERSIONINFO and the generated APP_VERSION constant.
    # The lock file is backed up too because cargo rewrites its package entry.
    $manifestBackup = Get-Content $manifestPath -Raw
    if (Test-Path $lockPath) { $lockBackup = Get-Content $lockPath -Raw }
    $patched = $manifestBackup -replace '(?m)^version\s*=\s*"[^"]+"', "version = `"$($resolved.Version)`""
    [System.IO.File]::WriteAllText($manifestPath, $patched)

    Write-Host "Building version: $($resolved.Version) (from tag $($resolved.Tag))"
    if ($resolved.Ahead -gt 0) {
        Write-Warning "HEAD is $($resolved.Ahead) commit(s) past $($resolved.Tag); the build inherits that version until the next tag."
    }
    $env:RUSTUP_TOOLCHAIN = 'stable-x86_64-pc-windows-msvc'
    $ErrorActionPreference = 'Continue'
    & $cargoExe $command --features winfsp @rest
    $exitCode = $LASTEXITCODE
    # A successful build keeps the resolved version in the manifest, so the
    # tree records exactly what the exe reports instead of snapping back to an
    # older number. Only a failed run rolls the edits back.
    if ($exitCode -eq 0 -and $command -eq 'build') {
        $keepInjection = $true
        $exe = Join-Path $projectRoot "target\$profileDir\RustWebDavClient.exe"
        if (Test-Path $exe) {
            $embedded = (Get-Item $exe).VersionInfo.FileVersion
            Write-Host "Embedded version: $embedded"
            if ($embedded -ne $resolved.Version) {
                Write-Warning "Embedded version ($embedded) does not match requested version ($($resolved.Version))."
            }
        }
    }
}
finally {
    if (-not $keepInjection) {
        if ($null -ne $manifestBackup) {
            [System.IO.File]::WriteAllText($manifestPath, $manifestBackup)
        }
        if ($null -ne $lockBackup) {
            [System.IO.File]::WriteAllText($lockPath, $lockBackup)
        }
    }
    Pop-Location
}
if ($keepInjection -and $patched -ne $manifestBackup) {
    Write-Host "Cargo.toml and Cargo.lock now record $($resolved.Version); commit them with this change."
}
if ($exitCode -ne 0) {
    exit $exitCode
}
