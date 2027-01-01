param(
  [string]$Version = '',
  [string]$Notes = '',
  [switch]$SkipPortableBuild
)
# Build KakaView, assemble the portable package via scripts/package.ps1, then compile
# the Inno Setup installer into dist\KakaView-Setup-<Version>.exe.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package-installer.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package-installer.ps1 -SkipPortableBuild
$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot

$CargoTomlPath = Join-Path $Root 'Cargo.toml'
if ([string]::IsNullOrWhiteSpace($Version)) {
  $m = [regex]::Match((Get-Content -Raw $CargoTomlPath), '(?m)^version\s*=\s*"([^"]+)"')
  $Version = if ($m.Success) { $m.Groups[1].Value } else { '1.0.0' }
}

# 1. Build + stage portable package (produces dist\KakaView without bundled Ghostscript, with embedded icons)
if (-not $SkipPortableBuild) {
  Write-Output '=== [1/3] Building portable package via scripts/package.ps1 ==='
  & (Join-Path $PSScriptRoot 'package.ps1') -Version $Version
  if ($LASTEXITCODE -ne 0) { throw "package.ps1 failed (exit $LASTEXITCODE)" }
} else {
  Write-Output '=== [1/3] Skipping portable build (-SkipPortableBuild) ==='
}

$StageDir = Join-Path $Root 'dist\KakaView'
foreach ($required in @('kakaview.exe', '使用说明.txt', 'THIRD_PARTY_NOTICES.md', 'LICENSE', 'assets\pdfium.dll', 'assets\kakaview_thumb.dll')) {
  $p = Join-Path $StageDir $required
  if (-not (Test-Path -LiteralPath $p)) { throw "Staged file missing: $p (run without -SkipPortableBuild)" }
}

# 2. Locate ISCC.exe
$IsccCandidates = @(
  "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
  "$env:ProgramFiles\Inno Setup 6\ISCC.exe",
  "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
  (Join-Path $env:USERPROFILE 'scoop\apps\inno-setup\current\ISCC.exe')
)
$Iscc = $null
foreach ($c in $IsccCandidates) {
  if ($c -and (Test-Path -LiteralPath $c -PathType Leaf)) { $Iscc = $c; break }
}
if (-not $Iscc) {
  $cmd = Get-Command 'iscc.exe' -ErrorAction SilentlyContinue
  if ($cmd) { $Iscc = $cmd.Source }
}
if (-not $Iscc) {
  throw 'Inno Setup 6 (ISCC.exe) not found. Install with: winget install --id JRSoftware.InnoSetup --exact --scope user'
}
Write-Output "Inno Setup compiler: $Iscc"

# 3. Compile installer
$IssPath = Join-Path $Root 'installer\kakaview.iss'
$OutExe = Join-Path $Root "dist\KakaView-Setup-$Version.exe"
if (Test-Path -LiteralPath $OutExe) { Remove-Item -LiteralPath $OutExe -Force }

Write-Output '=== [2/3] Compiling Inno Setup installer ==='
& $Iscc `
  "/DMyAppVersion=$Version" `
  "/DStageDir=$StageDir" `
  "/DOutputDir=$(Join-Path $Root 'dist')" `
  $IssPath
if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $OutExe)) {
  throw "ISCC failed (exit $LASTEXITCODE)"
}

Write-Output '=== [3/3] Verifying installer artifact ==='
$hash = (Get-FileHash -LiteralPath $OutExe -Algorithm SHA256).Hash
$mb = [math]::Round((Get-Item -LiteralPath $OutExe).Length / 1MB, 2)
$hash | Set-Content -LiteralPath "$OutExe.sha256" -Encoding ascii -NoNewline
Add-Content -LiteralPath "$OutExe.sha256" -Value "  KakaView-Setup-$Version.exe" -Encoding ascii

# 4) Generate the update feed consumed by KakaView's in-app updater.
$LatestJson = Join-Path $Root 'dist\latest.json'
$latest = [ordered]@{
  version = $Version
  url     = "KakaView-Setup-$Version.exe"
  sha256  = $hash
  size    = (Get-Item -LiteralPath $OutExe).Length
  notes   = $(if ([string]::IsNullOrWhiteSpace($Notes)) { "KakaView $Version 更新" } else { $Notes })
}
$utf8NoBom = New-Object System.Text.UTF8Encoding($false)
[System.IO.File]::WriteAllText($LatestJson, ($latest | ConvertTo-Json -Depth 3), $utf8NoBom)
(Get-FileHash -LiteralPath $LatestJson -Algorithm SHA256).Hash | Set-Content -LiteralPath "$LatestJson.sha256" -Encoding ascii -NoNewline

Write-Output ("Installer: {0}" -f $OutExe)
Write-Output ("Feed:      {0}" -f $LatestJson)
Write-Output ("Size:      {0} MB" -f $mb)
Write-Output ("SHA256:    {0}" -f $hash)
