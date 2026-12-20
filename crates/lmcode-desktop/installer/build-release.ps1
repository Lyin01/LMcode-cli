<#
.SYNOPSIS
  Build release artifacts for LMcode Native Rust GPU Desktop (Windows x64).
  Produces:
    - Portable directory & ZIP (`LMCODE-Native-<version>-win-x64-portable.zip`)
    - Signed NSIS per-user installer (`LMCODE-Setup-<version>-x64.exe`) when `makensis` is available
    - Auto-updater feed (`latest.yml`), SHA-256 checksums (`SHA256SUMS.txt`), and `release-manifest.json`
#>
param(
    [switch]$SkipBuild,
    [switch]$NoSign,
    [string]$CertSubject = "CN=Liumir (LMCODE)"
)

$ErrorActionPreference = "Stop"

function Invoke-CodeSign {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)]$Cert,
        [string]$SigntoolPath
    )
    if ($SigntoolPath -and (Test-Path $SigntoolPath)) {
        & $SigntoolPath sign /sha1 $Cert.Thumbprint /fd SHA256 /d "LMCODE Desktop" $FilePath
        if ($LASTEXITCODE -ne 0) {
            throw "signtool failed for $FilePath (exit code $LASTEXITCODE)"
        }
    } else {
        $res = Set-AuthenticodeSignature -LiteralPath $FilePath -Certificate $Cert -HashAlgorithm SHA256
        if ($res.Status -ne "Valid") {
            throw "Set-AuthenticodeSignature failed for ${FilePath}: $($res.Status) $($res.StatusMessage)"
        }
    }
    $sig = Get-AuthenticodeSignature -LiteralPath $FilePath
    if ($sig.Status -ne "Valid") {
        throw "Authenticode verification failed for ${FilePath}: $($sig.Status) ($($sig.StatusMessage))"
    }
    Write-Host ("  [signed] {0} ({1})" -f (Split-Path $FilePath -Leaf), $sig.SignerCertificate.Subject) -ForegroundColor DarkGreen
}

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..\..")).Path
$CrateDir = Join-Path $RepoRoot "crates\lmcode-desktop"
$CargoToml = Get-Content (Join-Path $CrateDir "Cargo.toml") -Raw
if ($CargoToml -match 'version\s*=\s*"([^"]+)"') {
    $Version = $Matches[1]
} else {
    throw "Unable to parse version from crates/lmcode-desktop/Cargo.toml"
}

Write-Host "==> LMcode Native Desktop Release Builder v$Version" -ForegroundColor Cyan

# Discover Authenticode Code Signing certificate & signtool.exe (if available)
$SignCert = $null
$SigntoolPath = $null
if (-not $NoSign) {
    $SignCert = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert -ErrorAction SilentlyContinue |
        Where-Object { $_.Subject -eq $CertSubject -and $_.HasPrivateKey -and $_.NotAfter -gt (Get-Date) } |
        Sort-Object NotAfter -Descending |
        Select-Object -First 1
    if ($SignCert) {
        $SigntoolPath = Get-ChildItem "C:\Program Files (x86)\Windows Kits\10\bin" -Recurse -Filter "signtool.exe" -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -like "*\x64\*" } |
            Sort-Object FullName -Descending |
            Select-Object -First 1 -ExpandProperty FullName
        Write-Host "==> Code signing enabled: $($SignCert.Subject) ($($SignCert.Thumbprint.Substring(0, 12)))" -ForegroundColor Cyan
    } else {
        Write-Warning "No active Code Signing certificate matching '$CertSubject' found in Cert:\CurrentUser\My; building unsigned artifacts."
    }
}

$ExePath = Join-Path $RepoRoot "target\release\lmcode-desktop.exe"

if (-not $SkipBuild) {
    # If a running instance holds a lock on target\release\lmcode-desktop.exe,
    # rename it aside (standard NTFS move on in-use image) so Cargo can link cleanly.
    $OldExePath = "$ExePath.old"
    if (Test-Path $OldExePath) {
        try { Remove-Item $OldExePath -Force -ErrorAction Stop } catch {}
    }
    if (Test-Path $ExePath) {
        $locked = $false
        try {
            $fs = [System.IO.File]::Open($ExePath, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
            $fs.Close()
        } catch {
            $locked = $true
        }
        if ($locked) {
            $stash = if (Test-Path $OldExePath) { "$ExePath.old.$(Get-Date -Format 'yyyyMMddHHmmss')" } else { $OldExePath }
            Write-Host "==> Existing release binary is in use; moving it aside to $(Split-Path $stash -Leaf) before linking..." -ForegroundColor Yellow
            Move-Item $ExePath $stash -Force
        }
    }

    Push-Location $RepoRoot
    try {
        cargo build --release -p lmcode-desktop
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release -p lmcode-desktop failed" }
    } finally {
        Pop-Location
    }
}

if (-not (Test-Path $ExePath)) {
    throw "Release binary not found: $ExePath"
}

$OutRoot = Join-Path $CrateDir "dist"
$StageDir = Join-Path $OutRoot "stage"
if (Test-Path $StageDir) { Remove-Item $StageDir -Recurse -Force }
New-Item -ItemType Directory -Path $StageDir -Force | Out-Null

$StagedExe = Join-Path $StageDir "lmcode-desktop.exe"
Copy-Item $ExePath $StagedExe -Force
if ($SignCert) {
    Invoke-CodeSign -FilePath $StagedExe -Cert $SignCert -SigntoolPath $SigntoolPath
}

# Stage bundled LMD Purge plugin assets (presets + skills)
$PurgeSource = Join-Path $RepoRoot "plugins\lmd-purge"
if (Test-Path $PurgeSource) {
    $PurgeDest = Join-Path $StageDir "resources\lmd-purge"
    New-Item -ItemType Directory -Path $PurgeDest -Force | Out-Null
    Copy-Item (Join-Path $PurgeSource "*") $PurgeDest -Recurse -Force
}

$Artifacts = @()

# 1. Portable ZIP
$ZipName = "LMCODE-Native-$Version-win-x64-portable.zip"
$ZipPath = Join-Path $OutRoot $ZipName
if (Test-Path $ZipPath) { Remove-Item $ZipPath -Force }
Compress-Archive -Path (Join-Path $StageDir "*") -DestinationPath $ZipPath -CompressionLevel Optimal
$Artifacts += $ZipPath

# 2. NSIS Installer (if makensis is installed or cached by electron-builder)
$MakensisPath = $null
$MakensisCmd = Get-Command makensis -ErrorAction SilentlyContinue
if ($MakensisCmd) {
    $MakensisPath = $MakensisCmd.Source
}
if (-not $MakensisPath) {
    $candidates = @(
        "$env:ProgramFiles\NSIS\makensis.exe",
        "${env:ProgramFiles(x86)}\NSIS\makensis.exe"
    )
    $ebCache = Join-Path $env:LOCALAPPDATA "electron-builder\Cache"
    if (Test-Path $ebCache) {
        $ebHits = Get-ChildItem $ebCache -Recurse -Filter "makensis.exe" -ErrorAction SilentlyContinue |
            Sort-Object { $_.FullName.Length } |
            Select-Object -ExpandProperty FullName
        if ($ebHits) { $candidates += $ebHits }
    }
    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path $candidate)) {
            $MakensisPath = $candidate
            break
        }
    }
}

$SetupPath = $null
if ($MakensisPath) {
    Write-Host "==> Building NSIS installer with $MakensisPath" -ForegroundColor Cyan
    $SetupName = "LMCODE-Setup-$Version-x64.exe"
    $SetupPath = Join-Path $OutRoot $SetupName
    if (Test-Path $SetupPath) { Remove-Item $SetupPath -Force }
    & $MakensisPath "/INPUTCHARSET" "UTF8" "/DPRODUCT_VERSION=$Version" "/DSTAGE_DIR=$StageDir" "/DOUT_FILE=$SetupPath" (Join-Path $PSScriptRoot "lmcode-desktop.nsi")
    if ($LASTEXITCODE -ne 0) { throw "makensis failed with exit code $LASTEXITCODE" }
    if ($SignCert) {
        Invoke-CodeSign -FilePath $SetupPath -Cert $SignCert -SigntoolPath $SigntoolPath
    }
    $Artifacts += $SetupPath
} else {
    Write-Warning "makensis not found on PATH; skipping NSIS .exe installer (portable ZIP built successfully)."
}

# 3. Updater feed (`latest.yml`, compatible with legacy Electron auto-updater) + SHA-256 manifest
$BuiltAtIso = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ss.fffZ")
if ($SetupPath -and (Test-Path $SetupPath)) {
    $sha512Alg = [System.Security.Cryptography.SHA512]::Create()
    try {
        $fs = [System.IO.File]::OpenRead($SetupPath)
        try {
            $sha512Base64 = [Convert]::ToBase64String($sha512Alg.ComputeHash($fs))
        } finally {
            $fs.Dispose()
        }
    } finally {
        $sha512Alg.Dispose()
    }
    $setupSize = (Get-Item $SetupPath).Length
    $setupLeaf = Split-Path $SetupPath -Leaf
    $latestYml = @(
        "version: $Version"
        "files:"
        "  - url: $setupLeaf"
        "    sha512: $sha512Base64"
        "    size: $setupSize"
        "path: $setupLeaf"
        "sha512: $sha512Base64"
        "releaseDate: '$BuiltAtIso'"
    ) -join "`n"
    [System.IO.File]::WriteAllText((Join-Path $OutRoot "latest.yml"), "$latestYml`n", [System.Text.UTF8Encoding]::new($false))
}

$Checksums = @()
$ManifestItems = @()
foreach ($file in $Artifacts) {
    $hash = (Get-FileHash $file -Algorithm SHA256).Hash.ToLowerInvariant()
    $size = (Get-Item $file).Length
    $name = Split-Path $file -Leaf
    $Checksums += "$hash  $name"
    $ManifestItems += [ordered]@{
        name   = $name
        size   = $size
        sha256 = $hash
    }
}

[System.IO.File]::WriteAllText((Join-Path $OutRoot "SHA256SUMS.txt"), (($Checksums -join "`n") + "`n"), [System.Text.UTF8Encoding]::new($false))
$Manifest = [ordered]@{
    version   = $Version
    arch      = "x86_64-pc-windows-msvc"
    exeBytes  = (Get-Item $StagedExe).Length
    signed    = ($null -ne $SignCert)
    builtAt   = $BuiltAtIso
    artifacts = $ManifestItems
}
[System.IO.File]::WriteAllText((Join-Path $OutRoot "release-manifest.json"), ($Manifest | ConvertTo-Json -Depth 4) + "`n", [System.Text.UTF8Encoding]::new($false))

Write-Host "==> Build complete! Output directory: $OutRoot" -ForegroundColor Green
$ManifestItems | ForEach-Object {
    Write-Host ("  - {0} ({1:N2} MB) sha256:{2}" -f $_.name, ($_.size / 1MB), $_.sha256.Substring(0, 12))
}
