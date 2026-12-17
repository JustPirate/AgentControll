<#
.SYNOPSIS
    Native Windows PowerShell installer for AgentControll.
.DESCRIPTION
    Downloads the prebuilt Windows x64 archive from GitHub Releases, verifies its
    SHA256 checksum against SHA256SUMS, extracts the binaries into %LOCALAPPDATA%\agentcontrol\bin
    (or -BinDir), and adds the install directory to the User PATH.
.EXAMPLE
    irm https://raw.githubusercontent.com/JustPirate/AgentControll/main/install.ps1 | iex
#>
[CmdletBinding()]
param(
    [string]$Version = $(if ($env:AGENTCONTROL_VERSION) { $env:AGENTCONTROL_VERSION } else { "1.1.0" }),
    [string]$BinDir = $(if ($env:BIN_DIR) { $env:BIN_DIR } else { Join-Path $env:LOCALAPPDATA "agentcontrol\bin" }),
    [switch]$NoModifyPath = ($env:NO_MODIFY_PATH -eq "1")
)

$ErrorActionPreference = "Stop"
$Repo = "JustPirate/AgentControll"
$Version = $Version.TrimStart("v")

function Write-Info {
    param([string]$Message)
    Write-Host "[agentcontroll] $Message" -ForegroundColor Cyan
}

function Write-Success {
    param([string]$Message)
    Write-Host "[agentcontroll] $Message" -ForegroundColor Green
}

function Write-WarnMsg {
    param([string]$Message)
    Write-Warning "[agentcontroll] $Message"
}

# 1. Detect Architecture
$Arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
switch ($Arch) {
    "X64" { $Target = "x86_64-pc-windows-msvc" }
    default {
        throw "Unsupported Windows architecture '$Arch'. Prebuilt binaries currently support x64 (x86_64-pc-windows-msvc). You can build from source via 'cargo build --release'."
    }
}

$ArchiveName = "agentcontroll-v$Version-$Target.zip"
$BaseUrl = if ($env:AGENTCONTROL_DOWNLOAD_URL_BASE) {
    $env:AGENTCONTROL_DOWNLOAD_URL_BASE.TrimEnd("/")
} else {
    "https://github.com/$Repo/releases/download/v$Version"
}
$DownloadUrl = "$BaseUrl/$ArchiveName"
$ChecksumsUrl = "$BaseUrl/SHA256SUMS"

# 2. Prepare directories
if (-not (Test-Path -LiteralPath $BinDir)) {
    New-Item -ItemType Directory -Path $BinDir -Force | Out-Null
}

$TempDir = Join-Path ([System.IO.Path]::GetTempPath()) ("agentcontroll-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TempDir -Force | Out-Null

try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

    $ArchivePath = Join-Path $TempDir $ArchiveName
    $ChecksumsPath = Join-Path $TempDir "SHA256SUMS"

    Write-Info "Downloading AgentControll v$Version for $Target..."
    Invoke-WebRequest -Uri $DownloadUrl -OutFile $ArchivePath -UseBasicParsing

    # 3. Verify SHA256 checksum
    Write-Info "Verifying SHA256 checksum..."
    try {
        Invoke-WebRequest -Uri $ChecksumsUrl -OutFile $ChecksumsPath -UseBasicParsing
    } catch {
        throw "Failed to download SHA256SUMS from $ChecksumsUrl ($($_.Exception.Message)). Refusing to install unverified archive."
    }

    $Lines = Get-Content -LiteralPath $ChecksumsPath
    $ExpectedHash = $null
    foreach ($Line in $Lines) {
        if ($Line -match "^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$") {
            $CandidateHash = $Matches[1].ToLowerInvariant()
            $FileName = $Matches[2].Trim()
            if ($FileName -eq $ArchiveName) {
                $ExpectedHash = $CandidateHash
                break
            }
        }
    }

    if (-not $ExpectedHash) {
        throw "No SHA256 checksum entry found for $ArchiveName in SHA256SUMS. Refusing to install unverified archive."
    }

    $ActualHash = (Get-FileHash -LiteralPath $ArchivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($ActualHash -ne $ExpectedHash) {
        throw "SHA256 checksum mismatch for $ArchiveName! Expected $ExpectedHash, got $ActualHash."
    }
    Write-Info "SHA256 checksum verified."

    # 4. Extract archive
    Write-Info "Extracting binaries to $BinDir..."
    Expand-Archive -LiteralPath $ArchivePath -DestinationPath $BinDir -Force

    $ExpectedBinaries = @("agentcontroll.exe", "agent-control.exe", "ac.exe", "agentcontrold.exe")
    foreach ($Bin in $ExpectedBinaries) {
        $BinPath = Join-Path $BinDir $Bin
        if (-not (Test-Path -LiteralPath $BinPath)) {
            throw "Expected binary '$Bin' was not found after extraction in $BinDir."
        }
    }

    # 5. Add to User PATH if requested
    if (-not $NoModifyPath) {
        $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
        $Entries = @()
        if ($UserPath) {
            $Entries = $UserPath -split ";" | Where-Object { $_ -ne "" }
        }
        $NormalizedBinDir = $BinDir.TrimEnd("\")
        $AlreadyInPath = $Entries | Where-Object { $_.TrimEnd("\") -ieq $NormalizedBinDir }
        if (-not $AlreadyInPath) {
            $NewPath = if ($UserPath) { "$UserPath;$BinDir" } else { $BinDir }
            [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
            if (-not (($env:PATH -split ";") | Where-Object { $_.TrimEnd("\") -ieq $NormalizedBinDir })) {
                $env:PATH = "$env:PATH;$BinDir"
            }
            Write-Info "Added $BinDir to your User PATH (restart open terminals if needed)."
        }
    }

    Write-Success "AgentControll v$Version installed successfully to $BinDir!"
    Write-Host ""
    Write-Host "Run 'agentcontroll' or 'ac init' to get started."
}
finally {
    if (Test-Path -LiteralPath $TempDir) {
        Remove-Item -LiteralPath $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
