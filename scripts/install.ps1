# TermBridge one-line installer for Windows (x86_64)
# Usage:
#   irm https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.ps1 | iex
#   $env:TERMBRIDGE_VERSION = "v0.3.4"; irm https://raw.githubusercontent.com/summerxzp/TermBridge/master/scripts/install.ps1 | iex

$ErrorActionPreference = "Stop"

$Repo = "summerxzp/TermBridge"
$Asset = "termbridge-windows-x86_64.zip"
$InstallDir = if ($env:TERMBRIDGE_INSTALL_DIR) {
    $env:TERMBRIDGE_INSTALL_DIR
} else {
    Join-Path $env:LOCALAPPDATA "TermBridge\bin"
}
$Version = if ($env:TERMBRIDGE_VERSION) { $env:TERMBRIDGE_VERSION } else { "latest" }

if ($env:PROCESSOR_ARCHITECTURE -ne "AMD64") {
    Write-Error "Unsupported Windows architecture: $env:PROCESSOR_ARCHITECTURE (currently x86_64 / AMD64 only)."
    exit 1
}

if ($Version -eq "latest") {
    $BaseUrl = "https://github.com/$Repo/releases/latest/download"
} else {
    if (-not $Version.StartsWith("v")) { $Version = "v$Version" }
    $BaseUrl = "https://github.com/$Repo/releases/download/$Version"
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("termbridge-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    $ZipPath = Join-Path $TmpDir $Asset
    $ShaPath = Join-Path $TmpDir "$Asset.sha256"

    Write-Host "Downloading $Asset ($Version)..."
    Invoke-WebRequest -Uri "$BaseUrl/$Asset" -OutFile $ZipPath -UseBasicParsing
    Invoke-WebRequest -Uri "$BaseUrl/$Asset.sha256" -OutFile $ShaPath -UseBasicParsing

    $Expected = ((Get-Content $ShaPath -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
    $Actual = (Get-FileHash -Path $ZipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Expected -ne $Actual) {
        throw "SHA256 mismatch for $Asset (expected $Expected, got $Actual)"
    }

    $ExtractDir = Join-Path $TmpDir "extract"
    Expand-Archive -Path $ZipPath -DestinationPath $ExtractDir -Force

    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    Copy-Item -Path (Join-Path $ExtractDir "*") -Destination $InstallDir -Recurse -Force

    # Add to User PATH idempotently
    $UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $Parts = @()
    if ($UserPath) {
        $Parts = $UserPath -split ';' | Where-Object { $_ -ne '' }
    }
    $AlreadyInPath = $Parts | Where-Object { $_.TrimEnd('\').Equals($InstallDir.TrimEnd('\'), [System.StringComparison]::OrdinalIgnoreCase) }
    if (-not $AlreadyInPath) {
        $NewPath = ($Parts + $InstallDir) -join ';'
        [Environment]::SetEnvironmentVariable("Path", $NewPath, "User")
        $env:Path = "$InstallDir;$env:Path"
        Write-Host "Added $InstallDir to your User PATH (reopen terminal for other shells to pick it up)."
    }

    Write-Host ""
    Write-Host "TermBridge installed to $InstallDir" -ForegroundColor Green
    Write-Host ""
    Write-Host "Next steps:"
    Write-Host "  1. Verify setup:  termbridge doctor"
    Write-Host "  2. Install skill: termbridge skill install"
    Write-Host "  3. Register MCP:  claude mcp add termbridge -- termbridge-mcp"
} finally {
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
