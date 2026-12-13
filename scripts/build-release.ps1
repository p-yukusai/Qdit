<#
.SYNOPSIS
    Build Qdit from source in release mode on Windows.

.DESCRIPTION
    Compiles the editor in release mode from a clean source tree, runs the test
    suite and (optionally) produces the shippable artifacts:

      dist\qdit.exe                          the editor
      dist\qdit-windows-x64.zip              portable build
      dist\Qdit-<version>-setup-x64.exe      Inno Setup installer

    FFmpeg, FFprobe and FFplay are embedded into qdit.exe from
    assets\ffmpeg\windows (see build.rs), so the produced executable is
    self-contained: nothing else has to be shipped next to it.

.EXAMPLE
    .\scripts\build-release.ps1

.EXAMPLE
    .\scripts\build-release.ps1 -Installer

.EXAMPLE
    .\scripts\build-release.ps1 -SkipTests -Zip
#>
[CmdletBinding()]
param(
    # Skip the test suite (useful on a machine without a working FFmpeg build).
    [switch]$SkipTests,
    # Build the Inno Setup installer (requires Inno Setup 6).
    [switch]$Installer,
    # Accepted for compatibility; the portable zip is always produced.
    [switch]$Zip,
    # Override the version written into the installer (defaults to Cargo.toml).
    [string]$Version = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
Push-Location $Root
try {
    function Write-Step([string]$Message) {
        Write-Host ""
        Write-Host "==> $Message" -ForegroundColor Cyan
    }

    function Invoke-Cargo([string[]]$CargoArgs) {
        Write-Host "cargo $($CargoArgs -join ' ')"
        & cargo @CargoArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo $($CargoArgs[0]) failed with exit code $LASTEXITCODE"
        }
    }

    Write-Step "Checking the toolchain"
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw "cargo was not found. Install Rust from https://rustup.rs and run this script again."
    }
    # rust-toolchain.toml pins the compiler, so this also proves the pin is usable.
    & rustc -V
    & cargo -V

    Write-Step "Checking the source tree"
    if (-not (Test-Path "Cargo.toml")) { throw "Cargo.toml not found in $Root" }
    if (-not (Test-Path "Cargo.lock")) { throw "Cargo.lock not found: release builds are built with --locked" }

    $blobs = Get-ChildItem -Path "assets\ffmpeg\windows" -Filter "*.xz" -ErrorAction SilentlyContinue
    if (-not $blobs) {
        Write-Warning "No embedded FFmpeg blobs in assets\ffmpeg\windows: the build will look for ffmpeg/ffprobe/ffplay on PATH at runtime."
    } else {
        $size = [math]::Round(($blobs | Measure-Object -Property Length -Sum).Sum / 1MB, 1)
        Write-Host "embedded FFmpeg blobs: $($blobs.Count) files, $size MB (they are unpacked into the user cache on first run)"
    }

    if (-not $Version) {
        $match = Select-String -Path "Cargo.toml" -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
        if (-not $match) { throw "could not read the version from Cargo.toml" }
        $Version = $match.Matches[0].Groups[1].Value
    }
    Write-Host "Qdit version: $Version"

    Write-Step "Building (release)"
    Invoke-Cargo @("build", "--release", "--locked")

    if (-not $SkipTests) {
        Write-Step "Testing"
        # Debug profile on purpose: LTO in the release profile makes the test
        # binary very slow to link and adds nothing to the result.
        Invoke-Cargo @("test", "--locked")
    } else {
        Write-Host "tests skipped"
    }

    Write-Step "Packaging"
    $exe = Join-Path $Root "target\release\qdit.exe"
    if (-not (Test-Path $exe)) { throw "expected build output not found: $exe" }
    $dist = Join-Path $Root "dist"
    New-Item -ItemType Directory -Force $dist | Out-Null
    Copy-Item $exe (Join-Path $dist "qdit.exe") -Force

    $license = "assets\ffmpeg\LICENSE.txt"
    if (Test-Path $license) {
        Copy-Item $license (Join-Path $dist "FFMPEG-LICENSE.txt") -Force
    }
    foreach ($legal in @("LICENSE", "THIRD-PARTY-LICENSES.txt")) {
        if (Test-Path $legal) {
            Copy-Item $legal (Join-Path $dist (Split-Path $legal -Leaf)) -Force
        }
    }

    $useInstaller = $Installer
    # The portable zip is always produced: it is what the CI publishes next to
    # the installer.
    $useZip = $true

    if ($useZip) {
        $zipPath = Join-Path $dist "qdit-windows-x64.zip"
        if (Test-Path $zipPath) { Remove-Item $zipPath -Force }
        $zipItems = @(Join-Path $dist "qdit.exe")
        foreach ($legal in @("FFMPEG-LICENSE.txt", "LICENSE", "THIRD-PARTY-LICENSES.txt")) {
            $legalPath = Join-Path $dist $legal
            if (Test-Path $legalPath) { $zipItems += $legalPath }
        }
        Compress-Archive -Path $zipItems -DestinationPath $zipPath -Force
        Write-Host "wrote $zipPath"
    }

    if ($useInstaller) {
        $candidates = @(
            "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
            "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
            (Join-Path $env:LOCALAPPDATA "Programs\Inno Setup 6\ISCC.exe")
        )
        $iscc = $candidates | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
        if (-not $iscc) {
            $command = Get-Command ISCC.exe -ErrorAction SilentlyContinue
            if ($command) { $iscc = $command.Source }
        }
        if (-not $iscc) {
            throw "Inno Setup 6 was not found. Install it (winget install JRSoftware.InnoSetup or choco install innosetup) or run with -Zip instead."
        }
        Write-Host "using $iscc"
        & $iscc "/DAppVersion=$Version" "packaging\windows\qdit.iss"
        if ($LASTEXITCODE -ne 0) { throw "Inno Setup failed with exit code $LASTEXITCODE" }
        $setup = Join-Path $dist "Qdit-$Version-setup-x64.exe"
        if (-not (Test-Path $setup)) { throw "the installer was not produced: $setup" }
        Write-Host "wrote $setup"
    }

    Write-Step "Done"
    Get-ChildItem $dist | Sort-Object Name | Format-Table Name, @{ n = "MB"; e = { [math]::Round($_.Length / 1MB, 1) } } -AutoSize
}
finally {
    Pop-Location
}
