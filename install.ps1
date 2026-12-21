<#
.SYNOPSIS
    Installs GoshCoder on Windows.

.DESCRIPTION
    Downloads the latest published release for this machine's architecture and
    verifies its SHA-256 against the published checksums file before installing.
    When no release is published at all it builds the default branch from
    source; when a release exists (or was asked for) but its archive cannot be
    downloaded it builds exactly that release's tag. Re-running upgrades an
    existing installation. GOSHCODER_DOWNLOAD_BASE replaces the GitHub release
    download URL for testing, and needs -Version.

.PARAMETER InstallDir
    Where to place goshcoder.exe. Defaults to %LOCALAPPDATA%\Programs\goshcoder.

.PARAMETER Version
    Release tag to install. Defaults to the latest release.

.PARAMETER FromSource
    Always build from source instead of downloading a release.

.PARAMETER NoModifyPath
    Do not add the install directory to the user PATH.

.EXAMPLE
    irm https://raw.githubusercontent.com/goshitsarch-eng/goshcoder/main/install.ps1 | iex

.EXAMPLE
    .\install.ps1 -FromSource -InstallDir C:\tools\bin
#>
[CmdletBinding()]
param(
    [string] $InstallDir = $env:GOSHCODER_INSTALL_DIR,
    [string] $Version    = $(if ($env:GOSHCODER_VERSION) { $env:GOSHCODER_VERSION } else { 'latest' }),
    [switch] $FromSource,
    [switch] $NoModifyPath
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Repo   = 'goshitsarch-eng/goshcoder'
$Binary = 'goshcoder'

function Write-Step { param([string] $Message) Write-Host "==> $Message" -ForegroundColor Cyan }
function Write-Ok   { param([string] $Message) Write-Host "[ok] $Message" -ForegroundColor Green }
function Write-Warn { param([string] $Message) Write-Host "warning: $Message" -ForegroundColor Yellow }
# `throw`, not `exit`: under `irm ... | iex` the script runs inside the user's
# own PowerShell session, and `exit` would close that window before the
# message could be read.
function Stop-WithError {
    param([string] $Message)
    Write-Host "error: $Message" -ForegroundColor Red
    throw "GoshCoder was not installed: $Message"
}

function Test-Command { param([string] $Name) [bool] (Get-Command $Name -ErrorAction SilentlyContinue) }

# ---------------------------------------------------------------------------
# platform
# ---------------------------------------------------------------------------

function Get-TargetArch {
    # PROCESSOR_ARCHITECTURE reports the *process* architecture, which is x86
    # for a 32-bit PowerShell on a 64-bit machine; the W6432 variant reports
    # the machine, so prefer it when present.
    $raw = $env:PROCESSOR_ARCHITEW6432
    if (-not $raw) { $raw = $env:PROCESSOR_ARCHITECTURE }
    switch ($raw) {
        'AMD64' { return 'amd64' }
        # Releases ship no native arm64 Windows build (stable Rust has no
        # aarch64-pc-windows-gnu standard library); the amd64 binary runs
        # under Windows on ARM's x64 emulation.
        'ARM64' { return 'amd64' }
        'x86'   { Stop-WithError '32-bit Windows is not supported' }
        default { Stop-WithError "unsupported architecture: $raw" }
    }
}

# ---------------------------------------------------------------------------
# download
# ---------------------------------------------------------------------------

function Resolve-LatestVersion {
    Write-Step 'resolving the latest release'
    try {
        # Follow the releases/latest redirect rather than calling the API, so
        # this works unauthenticated and without rate limits.
        $response = Invoke-WebRequest -Uri "https://github.com/$Repo/releases/latest" `
            -MaximumRedirection 0 -ErrorAction SilentlyContinue -UseBasicParsing
        $location = $response.Headers['Location']
    } catch {
        # Windows PowerShell and PowerShell 7 keep the headers in different types.
        $location = $null
        $failed = $_.Exception.PSObject.Properties['Response']
        if ($failed -and $failed.Value) {
            $headers = $failed.Value.Headers
            if ($headers -is [System.Net.WebHeaderCollection]) {
                $location = $headers['Location']
            } else {
                $location = [string] $headers.Location
            }
        }
    }
    # PowerShell 7 gives a list of values, which -match would only filter.
    $location = [string] ($location | Select-Object -First 1)
    if ($location -and $location -match '/tag/(?<tag>[^/]+)$') { return $Matches['tag'] }
    return $null
}

function Get-FileHashHex { param([string] $Path) (Get-FileHash -Algorithm SHA256 -Path $Path).Hash.ToLowerInvariant() }

# Returns the extracted binary, or $null. $script:ReleaseKnown says why it is
# $null: false when no release is published at all, true when the version is
# known but its archive could not be downloaded. A checksum problem stops.
$script:ReleaseKnown = $false

function Install-FromRelease {
    param([string] $Arch, [string] $Workdir)

    $downloadBase = $env:GOSHCODER_DOWNLOAD_BASE
    if ($downloadBase -and $Version -eq 'latest') {
        Stop-WithError 'GOSHCODER_DOWNLOAD_BASE needs -Version'
    }
    if ($Version -eq 'latest') {
        $resolved = Resolve-LatestVersion
        if (-not $resolved) { return $null }
        $script:Version = $resolved
    }
    $script:ReleaseKnown = $true

    $stripped = $Version -replace '^v', ''
    $archive  = "${Binary}_${stripped}_windows_${Arch}.zip"
    if (-not $downloadBase) { $downloadBase = "https://github.com/$Repo/releases/download" }
    $base     = "$($downloadBase.TrimEnd('/'))/$Version"
    $zipPath  = Join-Path $Workdir $archive
    $sumPath  = Join-Path $Workdir 'checksums.txt'

    Write-Step "downloading $Binary $Version for windows/$Arch"
    try {
        Invoke-WebRequest -Uri "$base/$archive" -OutFile $zipPath -UseBasicParsing
    } catch {
        return $null
    }

    # The checksums file is what makes the download trustworthy; refuse to
    # install anything it does not vouch for.
    try {
        Invoke-WebRequest -Uri "$base/checksums.txt" -OutFile $sumPath -UseBasicParsing
    } catch {
        Stop-WithError 'could not download checksums.txt; refusing to install an unverified binary'
    }

    $expected = $null
    foreach ($line in Get-Content $sumPath) {
        $parts = $line -split '\s+', 2
        if ($parts.Count -eq 2 -and ($parts[1].TrimStart('*')) -eq $archive) {
            $expected = $parts[0].ToLowerInvariant()
            break
        }
    }
    if (-not $expected) { Stop-WithError "checksums.txt does not list $archive" }

    $actual = Get-FileHashHex $zipPath
    if ($actual -ne $expected) {
        Stop-WithError "checksum mismatch for $archive`n  expected $expected`n  actual   $actual`nRefusing to install a binary that does not match the published checksum."
    }
    Write-Ok 'checksum verified'

    $extractDir = Join-Path $Workdir 'extract'
    Expand-Archive -Path $zipPath -DestinationPath $extractDir -Force
    $exe = Get-ChildItem -Path $extractDir -Recurse -Filter "$Binary.exe" | Select-Object -First 1
    if (-not $exe) { Stop-WithError "release archive did not contain $Binary.exe" }
    return $exe.FullName
}

# ---------------------------------------------------------------------------
# source build
# ---------------------------------------------------------------------------

# Builds -Tag when given, else the default branch (or the checkout the script
# runs in).
function Install-FromSource {
    param([string] $Workdir, [string] $Tag = '')

    # git and cargo report progress on stderr, which Windows PowerShell would
    # take for a failure. What failed is told by $LASTEXITCODE below.
    $ErrorActionPreference = 'Continue'

    if (-not (Test-Command 'cargo')) {
        Stop-WithError 'building from source needs Rust stable; install it from https://rustup.rs/'
    }

    $srcDir = $null
    if (-not $Tag -and (Test-Path './Cargo.toml') -and (Select-String -Path './Cargo.toml' -Pattern '^name\s*=\s*"goshcoder"' -Quiet)) {
        $srcDir = (Get-Location).Path
        Write-Step "building from the checkout in $srcDir"
    } else {
        if (-not (Test-Command 'git')) {
            Stop-WithError 'building from source needs git (or run this script from a checkout)'
        }
        $srcDir = Join-Path $Workdir 'src'
        if ($Tag) {
            Write-Step "cloning $Repo at $Tag"
            & git clone --depth 1 --branch $Tag "https://github.com/$Repo.git" $srcDir 2>&1 | Out-Null
            if ($LASTEXITCODE -ne 0) {
                Stop-WithError "could not clone $Tag from https://github.com/$Repo.git; check the version (releases: https://github.com/$Repo/releases)"
            }
        } else {
            Write-Step "cloning $Repo"
            & git clone --depth 1 "https://github.com/$Repo.git" $srcDir 2>&1 | Out-Null
            if ($LASTEXITCODE -ne 0) { Stop-WithError "could not clone https://github.com/$Repo.git" }
        }
    }

    Write-Step 'compiling (this takes a minute)'
    Push-Location $srcDir
    try {
        $ver = & git describe --tags --exact-match --match 'v*' 2>$null
        if ($LASTEXITCODE -ne 0 -or -not $ver) {
            $short = & git rev-parse --short HEAD 2>$null
            if (-not $short) { $short = 'unknown' }
            $base = (Select-String -Path './Cargo.toml' -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
            $ver = "$base-dev+$short"
        }
        $oldTarget = $env:CARGO_TARGET_DIR
        $oldVersion = $env:GOSHCODER_VERSION
        $target = Join-Path $Workdir 'cargo-target'
        try {
            $env:CARGO_TARGET_DIR = $target
            $env:GOSHCODER_VERSION = $ver
            & cargo build --release --locked --bin $Binary
            if ($LASTEXITCODE -ne 0) {
                Stop-WithError 'build failed; rustup installs the toolchain rust-toolchain.toml pins on first use'
            }
            $out = Join-Path $target "release\$Binary.exe"
            if (-not (Test-Path $out)) {
                Stop-WithError "build succeeded but did not produce $out"
            }
            return $out
        } finally {
            if ($null -eq $oldTarget) {
                Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
            } else {
                $env:CARGO_TARGET_DIR = $oldTarget
            }
            if ($null -eq $oldVersion) {
                Remove-Item Env:GOSHCODER_VERSION -ErrorAction SilentlyContinue
            } else {
                $env:GOSHCODER_VERSION = $oldVersion
            }
        }
    } finally {
        Pop-Location
    }
}

# ---------------------------------------------------------------------------
# PATH
# ---------------------------------------------------------------------------

function Add-ToUserPath {
    param([string] $Directory)

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not $userPath) { $userPath = '' }
    $entries = $userPath -split ';' | Where-Object { $_ -ne '' }
    foreach ($entry in $entries) {
        if ($entry.TrimEnd('\') -ieq $Directory.TrimEnd('\')) {
            return $false  # already present
        }
    }
    $updated = if ($userPath) { "$userPath;$Directory" } else { $Directory }
    [Environment]::SetEnvironmentVariable('Path', $updated, 'User')
    # Also update this session so the caller can run goshcoder immediately.
    $env:Path = "$env:Path;$Directory"
    return $true
}

# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------

if (-not $InstallDir) {
    $InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\goshcoder'
}

$arch    = Get-TargetArch
$workdir = Join-Path ([System.IO.Path]::GetTempPath()) ("goshcoder-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $workdir -Force | Out-Null

try {
    $source = $null
    if ($FromSource) {
        $tag = if ($Version -eq 'latest') { '' } else { $Version }
        $source = Install-FromSource -Workdir $workdir -Tag $tag
    } else {
        $source = Install-FromRelease -Arch $arch -Workdir $workdir
        if (-not $source) {
            if ($script:ReleaseKnown) {
                # The version is known, so build exactly that tag, never the
                # moving default branch.
                Write-Warn "could not download the $Version archive for windows/$arch; building $Version from source instead"
                $source = Install-FromSource -Workdir $workdir -Tag $Version
            } else {
                Write-Warn 'no published release found; building the default branch from source instead'
                $source = Install-FromSource -Workdir $workdir
            }
        }
    }
    if (-not $source) { Stop-WithError 'internal error: nothing was built or downloaded' }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $target = Join-Path $InstallDir "$Binary.exe"

    # Windows refuses to overwrite a running executable, so move any existing
    # binary aside first; the leftover is cleaned up on the next upgrade.
    if (Test-Path $target) {
        $backup = "$target.old"
        Remove-Item $backup -Force -ErrorAction SilentlyContinue
        try {
            Move-Item -Path $target -Destination $backup -Force
        } catch {
            Stop-WithError "could not replace $target - close any running goshcoder session and retry"
        }
    }
    Copy-Item -Path $source -Destination $target -Force
    Remove-Item "$target.old" -Force -ErrorAction SilentlyContinue

    Write-Ok "installed $target"
    & $target version

    if (-not $NoModifyPath) {
        if (Add-ToUserPath -Directory $InstallDir) {
            Write-Ok "added $InstallDir to your user PATH (restart other terminals to pick it up)"
        }
    } else {
        Write-Warn "PATH not modified; add $InstallDir yourself to run goshcoder from anywhere"
    }

    Write-Host ''
    Write-Host 'Next steps' -ForegroundColor White
    Write-Host '  1. authenticate:    goshcoder auth set anthropic'
    Write-Host '     (or $env:ANTHROPIC_API_KEY = "..."; or run a coding agent you have: goshcoder -m claude-code/default)'
    Write-Host '  2. check providers: goshcoder providers'
    Write-Host '  3. start coding:    goshcoder'
} finally {
    Remove-Item -Recurse -Force $workdir -ErrorAction SilentlyContinue
}
