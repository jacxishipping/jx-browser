<#
.SYNOPSIS
    Fixture test for install.ps1 (Windows counterpart of test-install.sh).

.DESCRIPTION
    Builds a fake release tree (zip + SHA256SUMS) and serves it on
    loopback with GitHub's URL shape, then exercises install.ps1
    against it via JX_RELEASE_BASE_URL. No public network. The fake
    jx-browser.exe is a copy of a small system binary; only its
    presence and the checksum path are asserted.
#>
$ErrorActionPreference = 'Stop'

$Root = Split-Path -Parent $PSScriptRoot
$Tag = 'v9.9.9'
$Target = 'x86_64-pc-windows-msvc'
$Asset = "jx-browser-$Tag-$Target.zip"

$Work = Join-Path ([IO.Path]::GetTempPath()) ("jx-install-test-" + [Guid]::NewGuid().ToString('N'))
$Server = $null
$Pass = 0

function Ok([string]$Name) {
    $script:Pass++
    Write-Host "ok $script:Pass - $Name"
}
function Fail([string]$Name) {
    Write-Host "FAIL - $Name" -ForegroundColor Red
    if ($env:GITHUB_ACTIONS) { Write-Host "::error file=scripts/test-install.ps1::$Name" }
    exit 1
}

try {
    # --- fixture release -----------------------------------------------------
    $PkgDir = Join-Path $Work "pkg\jx-browser-$Tag-$Target"
    $DownloadDir = Join-Path $Work "site\releases\download\$Tag"
    New-Item -ItemType Directory -Force -Path $PkgDir, $DownloadDir | Out-Null
    Copy-Item "$env:SystemRoot\System32\where.exe" (Join-Path $PkgDir 'jx-browser.exe')
    $ZipPath = Join-Path $DownloadDir $Asset
    Compress-Archive -Path (Join-Path $Work "pkg\jx-browser-$Tag-$Target") -DestinationPath $ZipPath

    function Write-Sums {
        $hash = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash.ToLower()
        Set-Content -Path (Join-Path $DownloadDir 'SHA256SUMS') -Value "$hash  $Asset" -Encoding ascii
    }
    Write-Sums

    # Loopback server with GitHub's URL shape (python3 on PATH in CI).
    $Port = 18765
    $Server = Start-Process python -ArgumentList @(
        '-m', 'http.server', "$Port", '--bind', '127.0.0.1',
        '--directory', (Join-Path $Work 'site')
    ) -PassThru -WindowStyle Hidden
    $Base = "http://127.0.0.1:$Port/releases"
    $ready = $false
    foreach ($i in 1..50) {
        try {
            Invoke-WebRequest -Uri "$Base/download/$Tag/SHA256SUMS" -UseBasicParsing | Out-Null
            $ready = $true
            break
        } catch {
            Start-Sleep -Milliseconds 200
        }
    }
    if (-not $ready) { Fail 'fixture server did not start' }

    # install.ps1 Fail() calls `exit`, so run it in a child host and
    # judge by exit code + filesystem, never in-process.
    $HostExe = (Get-Process -Id $PID).Path
    function Invoke-Install([string]$InstallDir) {
        $env:JX_RELEASE_BASE_URL = $Base
        # Redirect to files, not 2>&1: merging a native command's stderr
        # into the pipeline wraps lines in NativeCommandError records,
        # which $ErrorActionPreference='Stop' turns terminating (the fake
        # binary's --version probe writes to stderr and exits nonzero).
        $outFile = Join-Path $Work 'install-out.txt'
        $errFile = Join-Path $Work 'install-err.txt'
        try {
            & $HostExe -NoProfile -File (Join-Path $Root 'install.ps1') `
                -Version $Tag -InstallDir $InstallDir > $outFile 2> $errFile
            $code = $LASTEXITCODE
            $output = ''
            if (Test-Path $outFile) { $output += Get-Content $outFile -Raw }
            if (Test-Path $errFile) { $output += Get-Content $errFile -Raw }
            return @{ Output = $output; ExitCode = $code }
        } finally {
            Remove-Item Env:JX_RELEASE_BASE_URL -ErrorAction SilentlyContinue
        }
    }

    # 1. pinned install, checksum verified
    $r = Invoke-Install (Join-Path $Work 'bin1')
    if ($r.ExitCode -ne 0) { Write-Host $r.Output; Fail 'pinned install failed' }
    if (-not (Test-Path (Join-Path $Work 'bin1\jx-browser.exe'))) { Fail 'pinned install missing binary' }
    if ($r.Output -notmatch 'Checksum verified') { Fail 'no checksum verification reported' }
    Ok 'pinned install downloads, verifies, installs'

    # 2. checksum mismatch fails closed, installs nothing
    Add-Content -Path $ZipPath -Value 'tampered' -Encoding ascii
    $r = Invoke-Install (Join-Path $Work 'bin2')
    if ($r.ExitCode -eq 0) { Fail 'tampered archive install reported success' }
    if ($r.Output -notmatch 'checksum mismatch') { Write-Host $r.Output; Fail 'mismatch not reported' }
    if (Test-Path (Join-Path $Work 'bin2\jx-browser.exe')) { Fail 'tampered archive was installed' }
    Ok 'checksum mismatch installs nothing'

    # restore the good archive
    Remove-Item $ZipPath
    Compress-Archive -Path (Join-Path $Work "pkg\jx-browser-$Tag-$Target") -DestinationPath $ZipPath
    Write-Sums

    # 3. missing SHA256SUMS entry fails closed
    Set-Content -Path (Join-Path $DownloadDir 'SHA256SUMS') `
        -Value ('0' * 64 + '  some-other-asset.zip') -Encoding ascii
    $r = Invoke-Install (Join-Path $Work 'bin3')
    if ($r.ExitCode -eq 0) { Write-Host $r.Output; Fail 'missing-entry install reported success' }
    if (Test-Path (Join-Path $Work 'bin3\jx-browser.exe')) { Fail 'missing-entry archive was installed' }
    Ok 'missing SHA256SUMS entry installs nothing'

    Write-Host "PASS: $Pass checks"
    if ($env:GITHUB_ACTIONS) { Write-Host "::notice::test-install.ps1 passed $Pass checks" }
    # Explicit: $LASTEXITCODE still holds the last child install's
    # expected failure (check 3), and pwsh would propagate it.
    exit 0
} finally {
    if ($Server -and -not $Server.HasExited) {
        Stop-Process -Id $Server.Id -Force -ErrorAction SilentlyContinue
        # Wait for the handle on $Work\site to close before deleting.
        $Server.WaitForExit(5000) | Out-Null
    }
    Remove-Item -Recurse -Force $Work -ErrorAction SilentlyContinue
}
