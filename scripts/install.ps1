<#
.SYNOPSIS
  Install the single-file pony CLI on Windows (wave-p4 C-P4-5).

.DESCRIPTION
  Contract: .dev-team/contract-matrix-wave-p4-install-and-windows-update.md
  (C-P4-5 + v2 section 5.3). Downloads the release manifest and the
  pony-tui_<version>_windows-x86_64.exe asset, validates the asset name, byte
  size and sha256 (Get-FileHash -Algorithm SHA256), then replaces pony.exe
  atomically inside the install directory. Never creates other binaries.

  Environment variables:
    PONY_MANIFEST_URL      override manifest URL (default: MinIO mirror, GitHub fallback)
    PONY_INSTALL_DIR       install directory (default: %LOCALAPPDATA%\Programs\pony)
    PONY_INSTALL_PLATFORM  override platform (only windows-x86_64 is accepted)
#>

$ErrorActionPreference = 'Stop'

if ($PSScriptRoot) {
    . "$PSScriptRoot/lib/posix-dispatch.ps1"
    Invoke-PonyPosixTwin -Name 'install' -WindowsOnly
}

$defaultManifestUrl = 'https://s3.ponyjob.top/pony-agent/pony-cli-latest.json'
$fallbackManifestUrl = 'https://github.com/lanhui100/pony-agent/releases/latest/download/pony-cli-latest.json'

function Get-NormalizedDirPath {
    param([string]$Value)
    $trimmed = $Value.Trim()
    $stripped = $trimmed.TrimEnd([char[]]@('\', '/'))
    if ($stripped -match '^[A-Za-z]:\z') {
        return $stripped + '\'
    }
    return $stripped
}

# ---- Platform validation (fail-closed) ----
$platform = $env:PONY_INSTALL_PLATFORM
if ([string]::IsNullOrWhiteSpace($platform)) {
    $platform = 'windows-x86_64'
}
if ($platform -ne 'windows-x86_64') {
    throw "unsupported platform '$platform': this installer supports windows-x86_64 only"
}
$procArch = $env:PROCESSOR_ARCHITECTURE
if ([string]::IsNullOrWhiteSpace($procArch)) {
    $procArch = $env:PROCESSOR_ARCHITEW6432
}
if ([string]::IsNullOrWhiteSpace($procArch)) {
    throw 'cannot determine processor architecture (PROCESSOR_ARCHITECTURE is empty)'
}
if (($procArch -ne 'AMD64') -and ($procArch -ne 'x86_64')) {
    throw "unsupported architecture '$procArch': this installer supports x64 Windows only"
}

# ---- Manifest URL / install directory ----
$manifestUrl = $env:PONY_MANIFEST_URL
$manifestIsDefault = $false
if ([string]::IsNullOrWhiteSpace($manifestUrl)) {
    $manifestUrl = $defaultManifestUrl
    $manifestIsDefault = $true
}
if ($manifestIsDefault) {
    if ($manifestUrl -notmatch '^https://') {
        throw "default manifest URL must use https: $manifestUrl"
    }
} else {
    if ($manifestUrl -notmatch '^https?://') {
        throw "unsupported manifest URL scheme: $manifestUrl"
    }
}
if ($manifestUrl -notmatch '^https?://[^/]+/.+\z') {
    throw "invalid manifest URL (missing directory): $manifestUrl"
}

$installDir = $env:PONY_INSTALL_DIR
if ([string]::IsNullOrWhiteSpace($installDir)) {
    if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        throw 'LOCALAPPDATA is empty and PONY_INSTALL_DIR is not set'
    }
    $installDir = Join-Path $env:LOCALAPPDATA 'Programs\pony'
}
$installDir = Get-NormalizedDirPath -Value $installDir
if ([string]::IsNullOrWhiteSpace($installDir)) {
    throw 'install directory is empty'
}

# ---- Fetch and validate manifest ----
[System.Net.ServicePointManager]::SecurityProtocol = [System.Net.ServicePointManager]::SecurityProtocol -bor [System.Net.SecurityProtocolType]::Tls12
try {
    $manifestResponse = Invoke-WebRequest -Uri $manifestUrl -UseBasicParsing -TimeoutSec 300
} catch {
    if ($manifestIsDefault) {
        $manifestUrl = $fallbackManifestUrl
        $manifestResponse = Invoke-WebRequest -Uri $manifestUrl -UseBasicParsing -TimeoutSec 300
    } else {
        throw
    }
}
$manifestRaw = $manifestResponse.Content
if ($manifestRaw -is [byte[]]) {
    $manifestRaw = [System.Text.Encoding]::UTF8.GetString($manifestRaw)
}
if ([string]::IsNullOrWhiteSpace([string]$manifestRaw)) {
    throw "manifest download returned empty content: $manifestUrl"
}
$manifest = [string]$manifestRaw | ConvertFrom-Json

if ($manifest.schema -ne 'pony-cli-manifest') {
    throw "invalid manifest schema: $($manifest.schema)"
}
if ($null -ne $manifest.surface -and [string]$manifest.surface -ne 'cli') {
    throw "invalid manifest surface: $($manifest.surface)"
}
$version = [string]$manifest.version
if ($version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+\z') {
    throw "invalid manifest version: $version"
}
if ($null -eq $manifest.platforms) {
    throw 'manifest has no platforms object'
}
$platformProperty = $manifest.platforms.PSObject.Properties[$platform]
if ($null -eq $platformProperty) {
    throw "platform $platform is missing from manifest platforms"
}
$entry = $platformProperty.Value
if ($null -eq $entry) {
    throw "platform $platform entry is empty"
}
$asset = [string]$entry.asset
$expectedSha = ([string]$entry.sha256).Trim().ToLowerInvariant()
$sizeValue = $entry.size
if ($asset -ne "pony-tui_${version}_windows-x86_64.exe") {
    throw "refusing unexpected asset name: $asset"
}
if ($asset.IndexOf('/') -ge 0 -or $asset.IndexOf('\') -ge 0 -or $asset.Contains('..') -or $asset.Contains(':')) {
    throw "refusing unsafe asset name: $asset"
}
if ($expectedSha -notmatch '^[0-9a-f]{64}\z') {
    throw "invalid sha256 in manifest: $($entry.sha256)"
}
$isIntegerSize = ($sizeValue -is [int]) -or ($sizeValue -is [long])
if ((-not $isIntegerSize) -or ([int64]$sizeValue -le 0)) {
    throw "invalid size in manifest: $sizeValue"
}
$expectedSize = [int64]$sizeValue

# ---- Download asset to a temporary .exe inside the install directory ----
$manifestDir = $manifestUrl.Substring(0, $manifestUrl.LastIndexOf('/'))
$assetUrl = "$manifestDir/$asset"
New-Item -ItemType Directory -Path $installDir -Force | Out-Null
$targetPath = Join-Path $installDir 'pony.exe'
$tempPath = Join-Path $installDir ('.pony-install-' + $PID + '.exe')
try {
    if (Test-Path -LiteralPath $tempPath) {
        Remove-Item -LiteralPath $tempPath -Force -ErrorAction SilentlyContinue
    }
    try {
        Invoke-WebRequest -Uri $assetUrl -UseBasicParsing -OutFile $tempPath -TimeoutSec 300
    } catch {
        throw "failed to download asset $assetUrl : $($_.Exception.Message)"
    }
    $actualSize = (Get-Item -LiteralPath $tempPath).Length
    if ($actualSize -ne $expectedSize) {
        throw "size mismatch for $asset : expected $expectedSize bytes, got $actualSize"
    }
    $actualSha = (Get-FileHash -LiteralPath $tempPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualSha -ne $expectedSha) {
        throw "sha256 mismatch for $asset : expected $expectedSha, got $actualSha"
    }
    try {
        if (Test-Path -LiteralPath $targetPath) {
            [System.IO.File]::Replace($tempPath, $targetPath, $null)
        } else {
            [System.IO.File]::Move($tempPath, $targetPath)
        }
    } catch {
        throw "failed to install pony.exe into $installDir : $($_.Exception.Message)"
    }
} finally {
    if (Test-Path -LiteralPath $tempPath) {
        Remove-Item -LiteralPath $tempPath -Force -ErrorAction SilentlyContinue
    }
}

# ---- Idempotently append the install directory to the user PATH (registry) ----
function Add-InstallDirToUserPath {
    param([Parameter(Mandatory = $true)][string]$Dir)
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    if ($null -eq $key) {
        throw 'cannot open HKCU\Environment for PATH update'
    }
    try {
        $valueName = $null
        foreach ($name in $key.GetValueNames()) {
            if ($name -ieq 'Path') {
                $valueName = $name
                break
            }
        }
        $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        $raw = ''
        if ($null -ne $valueName) {
            $kind = $key.GetValueKind($valueName)
            $raw = [string]$key.GetValue(
                $valueName,
                '',
                [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames
            )
        }
        $normalizedDir = Get-NormalizedDirPath -Value $Dir
        $seen = @{}
        $entries = New-Object 'System.Collections.Generic.List[string]'
        foreach ($part in ($raw -split ';')) {
            $trimmed = $part.Trim()
            if ($trimmed -eq '') {
                continue
            }
            $norm = (Get-NormalizedDirPath -Value $trimmed).ToLowerInvariant()
            if ($seen.ContainsKey($norm)) {
                continue
            }
            $seen[$norm] = $true
            $entries.Add($trimmed)
        }
        $dirNorm = $normalizedDir.ToLowerInvariant()
        if (-not $seen.ContainsKey($dirNorm)) {
            $seen[$dirNorm] = $true
            $entries.Add($normalizedDir)
        }
        $newValue = ($entries -join ';')
        if ($null -eq $valueName) {
            $valueName = 'Path'
        }
        $key.SetValue($valueName, $newValue, $kind)
    } finally {
        $key.Close()
    }
}
Add-InstallDirToUserPath -Dir $installDir

# ---- Sync the current session PATH so `pony --version` works right away ----
$installDirKey = (Get-NormalizedDirPath -Value $installDir).ToLowerInvariant()
$sessionEntries = New-Object 'System.Collections.Generic.List[string]'
$sessionHasInstallDir = $false
foreach ($part in (([string]$env:Path) -split ';')) {
    $trimmedPart = $part.Trim()
    if ($trimmedPart -eq '') {
        continue
    }
    if ((Get-NormalizedDirPath -Value $trimmedPart).ToLowerInvariant() -eq $installDirKey) {
        $sessionHasInstallDir = $true
    }
    $sessionEntries.Add($trimmedPart)
}
if (-not $sessionHasInstallDir) {
    if ($sessionEntries.Count -gt 0) {
        $env:Path = $installDir + ';' + ($sessionEntries -join ';')
    } else {
        $env:Path = $installDir
    }
}

Write-Host "Installed pony $version to $targetPath"
Write-Host 'Note: pony.exe is not code-signed; the first run may show a Windows SmartScreen prompt. Choose More info -> Run anyway to continue.'
Write-Host "PATH updated for the current user and current session; open a new terminal to pick it up."
