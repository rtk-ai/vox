# vox Windows installer - https://github.com/rtk-ai/vox
# Usage: irm https://raw.githubusercontent.com/rtk-ai/vox/main/install.ps1 | iex
# Custom dir:  $env:VOX_INSTALL_DIR = "$env:USERPROFILE\.local\bin"; irm ... | iex
# Pin version: $env:VOX_VERSION = "v0.17.1"; irm ... | iex

$ErrorActionPreference = "Stop"

$Repo = "rtk-ai/vox"
$AssetName = "vox-x86_64-pc-windows-msvc.zip"
$InstallDir = if ($env:VOX_INSTALL_DIR) { $env:VOX_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "vox\bin" }

function Write-Info([string]$Msg) { Write-Host "[INFO] $Msg" -ForegroundColor Green }
function Write-Warn([string]$Msg) { Write-Host "[WARN] $Msg" -ForegroundColor Yellow }
function Write-Err([string]$Msg)  { Write-Host "[ERROR] $Msg" -ForegroundColor Red; exit 1 }

# Architecture check
$Arch = $env:PROCESSOR_ARCHITECTURE
if ($Arch -ne "AMD64" -and $Arch -ne "ARM64") {
    Write-Err "Unsupported Windows architecture: $Arch (vox ships x86_64 Windows builds)."
}
if ($Arch -eq "ARM64") {
    Write-Warn "Windows ARM64 detected: installing x86_64 build (runs via Windows x64 emulation)."
}

# Resolve release version (redirect first to avoid GitHub API rate limits)
$Version = $env:VOX_VERSION
if (-not $Version) {
    try {
        $req = [System.Net.HttpWebRequest]::Create("https://github.com/$Repo/releases/latest")
        $req.AllowAutoRedirect = $false
        $req.UserAgent = "vox-installer"
        $resp = $req.GetResponse()
        $loc = $resp.Headers["Location"]
        $resp.Close()
        if ($loc -match "/tag/([^/\s]+)$") {
            $Version = $Matches[1]
        }
    } catch {
        # Fall back to GitHub REST API below
    }

    if (-not $Version) {
        Write-Warn "Redirect lookup failed, falling back to GitHub API..."
        $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ "User-Agent" = "vox-installer" }
        $Version = $release.tag_name
    }
}

if (-not $Version) {
    Write-Err "Could not determine latest vox release. Set `$env:VOX_VERSION = 'vX.Y.Z' and retry."
}
if (-not $Version.StartsWith("v")) {
    $Version = "v$Version"
}

Write-Info "Installing vox $Version for Windows (x86_64)..."

$BaseUrl = "https://github.com/$Repo/releases/download/$Version"
$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("vox-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TempDir -Force | Out-Null

try {
    $ZipPath = Join-Path $TempDir $AssetName
    $ChecksumsPath = Join-Path $TempDir "checksums.txt"

    Write-Info "Downloading $AssetName..."
    Invoke-WebRequest -Uri "$BaseUrl/$AssetName" -OutFile $ZipPath -UseBasicParsing
    Invoke-WebRequest -Uri "$BaseUrl/checksums.txt" -OutFile $ChecksumsPath -UseBasicParsing

    # Verify SHA-256 checksum
    $ExpectedLine = Get-Content $ChecksumsPath | Where-Object { $_ -match ("\s+\*?" + [regex]::Escape($AssetName) + "$") } | Select-Object -First 1
    if (-not $ExpectedLine) {
        Write-Err "Checksum for $AssetName not found in checksums.txt"
    }
    $ExpectedHash = ($ExpectedLine -split "\s+")[0].ToLowerInvariant()
    $ActualHash = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualHash -ne $ExpectedHash) {
        Write-Err "SHA-256 mismatch! Expected $ExpectedHash, got $ActualHash"
    }
    Write-Info "Checksum verified (SHA-256)."

    $ExtractDir = Join-Path $TempDir "extract"
    Expand-Archive -Path $ZipPath -DestinationPath $ExtractDir -Force

    $ExeSource = Get-ChildItem -Path $ExtractDir -Filter "vox.exe" -Recurse | Select-Object -First 1
    if (-not $ExeSource) {
        Write-Err "vox.exe not found inside $AssetName"
    }

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    $ExeDest = Join-Path $InstallDir "vox.exe"

    # Safe replacement if an older vox.exe is currently running
    if (Test-Path $ExeDest) {
        $OldBackup = "$ExeDest.old"
        if (Test-Path $OldBackup) { Remove-Item $OldBackup -Force -ErrorAction SilentlyContinue }
        try {
            Move-Item -Path $ExeDest -Destination $OldBackup -Force
        } catch {
            Write-Err "Cannot replace $ExeDest (is vox daemon running? Run 'vox daemon stop' first)."
        }
    }

    Copy-Item -Path $ExeSource.FullName -Destination $ExeDest -Force

    # Add InstallDir to User PATH if not already present
    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $PathEntries = if ($UserPath) { $UserPath -split ";" | Where-Object { $_ } } else { @() }
    if ($PathEntries -notcontains $InstallDir) {
        $NewPath = ($PathEntries + $InstallDir) -join ";"
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        $env:Path = "$InstallDir;$env:Path"
        Write-Info "Added $InstallDir to your User PATH."
    }

    $InstalledVer = & $ExeDest --version 2>&1
    Write-Info "Installed: $InstalledVer ($ExeDest)"
    Write-Host ""
    Write-Host "Next steps:"
    Write-Host "  vox init        # Configure your AI coding agents (24 supported)"
    Write-Host "  vox update      # Update vox to the latest release anytime"
    Write-Host "  vox `"Hello!`"    # Speak aloud"
} finally {
    Remove-Item -Path $TempDir -Recurse -Force -ErrorAction SilentlyContinue
}
