<#
.SYNOPSIS
  Downloads a shared FFmpeg build and lays out the runtime files needed by
  media-video's Phase B FFI backend.

.DESCRIPTION
  Downloads the BtbN FFmpeg-Builds "latest win64 LGPL shared" ZIP, extracts
  it, and copies the required binaries and DLLs into $OutDir:
    bin\ffmpeg.exe, bin\ffprobe.exe, bin\avcodec-*.dll, bin\avformat-*.dll,
    bin\avutil-*.dll, bin\swscale-*.dll
  Verifies every required file is present and prints the LGPL license
  notice. Designed for Windows PowerShell 5.1 compatibility and for use in
  headless CI (TLS 1.2 forced for .NET Framework, robust error handling).

.NOTES
  FFmpeg (LGPL build): Copyright (c) the FFmpeg developers.
  Licensed under the GNU Lesser General Public License v2.1 or later.
  Full text: https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html
#>

[CmdletBinding()]
param(
    [string]$OutDir = "third_party/ffmpeg",
    [string]$ZipUrl = "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-lgpl-shared.zip"
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

function Write-Err {
    param([string]$Message)
    Write-Error -ErrorAction Continue $Message
    exit 1
}

# --- 0. Windows PowerShell 5.1 compatibility: force TLS 1.2 -----------------
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
} catch {
    # Older runtimes may already have TLS 1.2 as the default; keep going.
}

# --- 1. Prepare directories ---------------------------------------------------
$RepoRoot = Split-Path -Parent $PSScriptRoot
$OutFull = Join-Path $RepoRoot $OutDir
$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("ffmpeg-setup-" + [Guid]::NewGuid().ToString("N"))
$ZipPath = Join-Path $TempDir "ffmpeg.zip"
$ExtractDir = Join-Path $TempDir "extracted"

try {
    New-Item -ItemType Directory -Force -Path $TempDir | Out-Null
    New-Item -ItemType Directory -Force -Path $OutFull | Out-Null
    New-Item -ItemType Directory -Force -Path $ExtractDir | Out-Null

    # --- 2. Download ------------------------------------------------------------
    Write-Host "Downloading FFmpeg shared build from:"
    Write-Host "  $ZipUrl"
    try {
        Invoke-WebRequest -Uri $ZipUrl -OutFile $ZipPath -UseBasicParsing
    } catch {
        Write-Err "FFmpeg ZIP download failed: $($_.Exception.Message)"
    }
    if (-not (Test-Path -LiteralPath $ZipPath)) {
        Write-Err "Download produced no file at $ZipPath"
    }
    $zipSize = (Get-Item -LiteralPath $ZipPath).Length
    if ($zipSize -lt 1MB) {
        Write-Err "Downloaded file is suspiciously small ($zipSize bytes); it is probably an error page."
    }

    # --- 3. Extract -------------------------------------------------------------
    Write-Host "Extracting $zipSize bytes ..."
    try {
        Expand-Archive -LiteralPath $ZipPath -DestinationPath $ExtractDir -Force
    } catch {
        Write-Err "ZIP extraction failed: $($_.Exception.Message)"
    }

    # The ZIP contains one top-level folder (e.g. ffmpeg-master-latest-win64-lgpl-shared).
    $BinDir = Get-ChildItem -LiteralPath $ExtractDir -Directory |
        ForEach-Object { Join-Path $_.FullName "bin" } |
        Where-Object { Test-Path -LiteralPath $_ } |
        Select-Object -First 1
    if (-not $BinDir -or -not (Test-Path -LiteralPath $BinDir)) {
        Write-Err "No bin\ directory found inside the extracted archive."
    }
    Write-Host "Source bin directory: $BinDir"

    # --- 4. Copy required files into $OutDir --------------------------------------
    $requiredExact = @("ffmpeg.exe", "ffprobe.exe")
    $requiredPatterns = @("avcodec-*.dll", "avformat-*.dll", "avutil-*.dll", "swscale-*.dll")

    foreach ($name in $requiredExact) {
        $src = Join-Path $BinDir $name
        if (-not (Test-Path -LiteralPath $src)) {
            Write-Err "Required file not found in archive: bin\$name"
        }
        Copy-Item -LiteralPath $src -Destination (Join-Path $OutFull $name) -Force
        Write-Host "  placed $name"
    }
    foreach ($pattern in $requiredPatterns) {
        $matches = Get-ChildItem -LiteralPath $BinDir -Filter $pattern -File
        if (-not $matches -or $matches.Count -eq 0) {
            Write-Err "No files matching bin\$pattern were found in the archive."
        }
        foreach ($file in $matches) {
            Copy-Item -LiteralPath $file.FullName -Destination (Join-Path $OutFull $file.Name) -Force
            Write-Host ("  placed {0}" -f $file.Name)
        }
    }

    # --- 5. Verify everything landed --------------------------------------------
    foreach ($name in $requiredExact) {
        $dest = Join-Path $OutFull $name
        if (-not (Test-Path -LiteralPath $dest)) {
            Write-Err "Post-copy verification failed: missing $dest"
        }
    }
    foreach ($pattern in $requiredPatterns) {
        $found = Get-ChildItem -LiteralPath $OutFull -Filter $pattern -File
        if (-not $found -or $found.Count -eq 0) {
            Write-Err "Post-copy verification failed: no $pattern in $OutFull"
        }
    }
} catch {
    Write-Err "FFmpeg setup failed: $($_.Exception.Message)"
} finally {
    if (Test-Path -LiteralPath $TempDir) {
        Remove-Item -LiteralPath $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# --- 6. License notice ----------------------------------------------------------
Write-Host ""
Write-Host "FFmpeg runtime files installed into: $OutFull"
Write-Host "Licensing: FFmpeg is distributed under the GNU Lesser General"
Write-Host "Public License (LGPL) version 2.1 or later for this build."
Write-Host "See: https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html"
Write-Host "Keep the LGPL license text and the FFmpeg copyright notices with"
Write-Host "any redistribution (NOTICE requirements)."
exit 0
