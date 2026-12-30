<#
.SYNOPSIS
    Install the jx-browser binary from a GitHub release (Windows x86_64).

.DESCRIPTION
    irm https://raw.githubusercontent.com/jacxishipping/jx-browser/master/install.ps1 | iex
    # pinned version / custom dir (download the script first):
    .\install.ps1 -Version v0.5.0 -InstallDir "$HOME\bin" -AddToPath

    The release archive is verified against the release's SHA256SUMS
    before anything is installed; a missing sums file, a missing entry,
    or a checksum mismatch aborts the install (fail closed). No admin
    rights needed: the default install dir is
    "$env:LOCALAPPDATA\Programs\jx-browser".

    Environment overrides (parameters win over environment):
      JX_VERSION          release tag to install, e.g. v0.5.0 (default: latest)
      JX_INSTALL_DIR      directory to install into
      JX_RELEASE_BASE_URL release download base, default
                          https://github.com/jacxishipping/jx-browser/releases
                          Assets are fetched from "$Base/download/<tag>/<asset>".
                          Intended for mirrors and tests; the checksum check
                          applies regardless of where bytes come from.
#>
[CmdletBinding()]
param(
    [string]$Version = $env:JX_VERSION,
    [string]$InstallDir = $env:JX_INSTALL_DIR,
    [switch]$AddToPath
)

$ErrorActionPreference = 'Stop'
# Windows PowerShell 5.1 defaults can exclude TLS 1.2; GitHub requires it.
[Net.ServicePointManager]::SecurityProtocol =
    [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

$Repo = 'jacxishipping/jx-browser'
$BaseUrl = if ($env:JX_RELEASE_BASE_URL) { $env:JX_RELEASE_BASE_URL.TrimEnd('/') }
           else { "https://github.com/$Repo/releases" }
if (-not $InstallDir) { $InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\jx-browser' }

function Fail([string]$Message) {
    Write-Host "install.ps1: error: $Message" -ForegroundColor Red
    exit 1
}

# --- platform ---------------------------------------------------------------
if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
    Fail "unsupported architecture: $env:PROCESSOR_ARCHITECTURE (release binaries: Windows x86_64 only)"
}
$Target = 'x86_64-pc-windows-msvc'

# --- resolve version --------------------------------------------------------
if ($Version) {
    $Tag = if ($Version.StartsWith('v')) { $Version } else { "v$Version" }
} else {
    try {
        $latest = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" `
            -Headers @{ 'User-Agent' = 'jx-browser-install' }
        $Tag = $latest.tag_name
    } catch {
        Fail "could not resolve the latest release: $($_.Exception.Message)"
    }
    if (-not $Tag) { Fail 'could not parse a release tag from the GitHub API response' }
}
# The tag goes into a URL path; keep it to a conservative charset.
if ($Tag -notmatch '^[A-Za-z0-9._-]+$') { Fail "invalid release tag: $Tag" }

$Asset = "jx-browser-$Tag-$Target.zip"
$AssetUrl = "$BaseUrl/download/$Tag/$Asset"
$SumsUrl = "$BaseUrl/download/$Tag/SHA256SUMS"

# --- download + verify (fail closed) ----------------------------------------
$TmpDir = Join-Path ([IO.Path]::GetTempPath()) ("jx-browser-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $TmpDir | Out-Null
try {
    Write-Host "Downloading $Asset ($Tag)"
    try {
        Invoke-WebRequest -Uri $AssetUrl -OutFile (Join-Path $TmpDir $Asset) -UseBasicParsing
    } catch { Fail "download failed: $AssetUrl" }
    try {
        Invoke-WebRequest -Uri $SumsUrl -OutFile (Join-Path $TmpDir 'SHA256SUMS') -UseBasicParsing
    } catch { Fail "download failed: $SumsUrl (refusing to install unverified)" }

    # SHA256SUMS lines are "<sha256>  <filename>" (sha256sum format); the
    # filename may carry a leading '*' in binary mode.
    $Expected = $null
    foreach ($line in Get-Content (Join-Path $TmpDir 'SHA256SUMS')) {
        $parts = $line -split '\s+', 2
        if ($parts.Count -eq 2 -and $parts[1].TrimStart('*') -eq $Asset) {
            $Expected = $parts[0]
            break
        }
    }
    if (-not $Expected) { Fail "SHA256SUMS has no entry for $Asset (refusing to install unverified)" }

    $Actual = (Get-FileHash -Algorithm SHA256 -Path (Join-Path $TmpDir $Asset)).Hash
    if ($Actual -ine $Expected) {
        Fail "checksum mismatch for $Asset`: expected $($Expected.ToLower()), got $($Actual.ToLower()) (nothing installed)"
    }
    Write-Host "Checksum verified (sha256 $($Actual.ToLower()))"

    # --- extract + install --------------------------------------------------
    Expand-Archive -Path (Join-Path $TmpDir $Asset) -DestinationPath $TmpDir -Force
    $BinSrc = Join-Path $TmpDir "jx-browser-$Tag-$Target\jx-browser.exe"
    if (-not (Test-Path $BinSrc)) { Fail "archive does not contain jx-browser-$Tag-$Target\jx-browser.exe" }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $Dest = Join-Path $InstallDir 'jx-browser.exe'
    Copy-Item -Path $BinSrc -Destination $Dest -Force

    Write-Host "Installed $Dest"
    # Version probe is informational: a nonzero exit (or a host that
    # turns native failures into errors) must not fail the install.
    try { & $Dest --version } catch { Write-Host '(version probe failed)' }
    $global:LASTEXITCODE = 0

    $pathDirs = $env:Path -split ';'
    if ($pathDirs -notcontains $InstallDir) {
        if ($AddToPath) {
            $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
            if (($userPath -split ';') -notcontains $InstallDir) {
                [Environment]::SetEnvironmentVariable('Path', "$userPath;$InstallDir", 'User')
            }
            $env:Path = "$env:Path;$InstallDir"
            Write-Host "Added $InstallDir to your user PATH (new terminals pick it up)."
        } else {
            Write-Host "Note: $InstallDir is not on your PATH. Re-run with -AddToPath, or add it manually."
        }
    }
    Write-Host 'Next: jx-browser install --download   # fetch the pinned Chromium'
    Write-Host '      jx-browser doctor               # verify the host end to end'
} finally {
    Remove-Item -Recurse -Force $TmpDir -ErrorAction SilentlyContinue
}
