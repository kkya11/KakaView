param(
  [string]$Version = '',
  [switch]$SkipBuild,
  [switch]$SkipEmbed
)
# Build the release binary, embed icon/version resources, and assemble the
# redistributable package (program + preview components) under dist\.
#
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts\package.ps1
#
# The package contains everything needed for in-app preview of PSD / PSB / PDF / modern AI
# and Windows Explorer thumbnails (legacy AI / EPS preview uses Ghostscript downloaded on demand in the app):
#   kakaview.exe                program (PSD/PSB decoder is compiled in)
#   assets\pdfium.dll           PDF / modern AI (downloaded from official upstream if missing)
#   assets\kakaview_thumb.dll   Explorer thumbnail COM provider (PSD / PSB / AI / PDF / EPS / SVG / TIFF)
#   install / uninstall     double-click helpers (call kakaview.exe --install / --uninstall)
#   usage notes
$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot

Add-Type -AssemblyName System.IO.Compression.FileSystem

function Invoke-DownloadFile {
  param([string]$Url, [string]$OutFile)
  New-Item -ItemType Directory -Force -Path (Split-Path -Parent $OutFile) | Out-Null
  $tmp = "$OutFile.download"
  if (Test-Path -LiteralPath $tmp) { Remove-Item -LiteralPath $tmp -Force }
  Write-Output ("  downloading: {0}" -f $Url)
  $curl = Get-Command 'curl.exe' -ErrorAction SilentlyContinue
  if ($curl) {
    & $curl.Source -fL --retry 3 --connect-timeout 20 -o $tmp $Url
    if ($LASTEXITCODE -ne 0) { throw "download failed (curl exit $LASTEXITCODE): $Url" }
  } else {
    Invoke-WebRequest -Uri $Url -OutFile $tmp -UseBasicParsing -TimeoutSec 120
  }
  Move-Item -LiteralPath $tmp -Destination $OutFile -Force
}

function Resolve-RuntimeDependencies {
  param([string]$RootDir)
  $depsRoot = Join-Path $RootDir 'dist\.deps'
  $script:PdfiumDllSrc = Join-Path $RootDir 'assets\pdfium.dll'
  if (-not (Test-Path -LiteralPath $script:PdfiumDllSrc)) {
    $script:PdfiumDllSrc = Join-Path $depsRoot 'pdfium\bin\pdfium.dll'
    if (-not (Test-Path -LiteralPath $script:PdfiumDllSrc)) {
      Write-Output 'pdfium.dll not in assets\, downloading official PDFium binaries (chromium/7543)...'
      $tgz = Join-Path $depsRoot 'pdfium-win-x64-7543.tgz'
      Invoke-DownloadFile -Url 'https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/7543/pdfium-win-x64.tgz' -OutFile $tgz
      $pdfiumOut = Join-Path $depsRoot 'pdfium'
      if (Test-Path -LiteralPath $pdfiumOut) { Remove-Item -LiteralPath $pdfiumOut -Recurse -Force }
      New-Item -ItemType Directory -Force -Path $pdfiumOut | Out-Null
      $tar = Join-Path $env:SystemRoot 'System32\tar.exe'
      if (-not (Test-Path -LiteralPath $tar)) { $tar = 'tar.exe' }
      & $tar -xzf $tgz -C $pdfiumOut
      if ($LASTEXITCODE -ne 0) { throw "tar failed to extract pdfium archive (exit $LASTEXITCODE)" }
    }
    if (-not (Test-Path -LiteralPath $script:PdfiumDllSrc)) { throw 'pdfium.dll not found after download' }
  }
}

function Get-TreeHashes {
  param([string]$Dir)
  $rootPath = (Get-Item -LiteralPath $Dir).FullName.TrimEnd('\')
  $map = @{}
  foreach ($f in Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force) {
    $rel = $f.FullName.Substring($rootPath.Length + 1)
    $map[$rel] = (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash
  }
  return $map
}

function Compare-TreeHashes {
  param([hashtable]$Expected, [hashtable]$Actual)
  if ($Expected.Count -ne $Actual.Count) {
    return ("file count differs (expected {0}, actual {1})" -f $Expected.Count, $Actual.Count)
  }
  foreach ($key in $Expected.Keys) {
    if (-not $Actual.ContainsKey($key)) { return "missing file: $key" }
    if ($Actual[$key] -ne $Expected[$key]) { return "hash mismatch: $key" }
  }
  return ''
}

function Test-ZipMatchesTree {
  param([string]$ZipPath, [hashtable]$Tree)
  $seen = @{}
  $archive = [System.IO.Compression.ZipFile]::OpenRead($ZipPath)
  try {
    foreach ($entry in $archive.Entries) {
      if ($entry.FullName.EndsWith('/') -or $entry.FullName.EndsWith('\')) { continue }
      $name = ($entry.FullName -replace '\\', '/')
      if ($seen.ContainsKey($name)) { return "duplicate zip entry: $name" }
      $stream = $entry.Open()
      try {
        $sha = [System.Security.Cryptography.SHA256]::Create()
        try {
          $seen[$name] = -join ($sha.ComputeHash($stream) | ForEach-Object { $_.ToString('X2') })
        } finally {
          $sha.Dispose()
        }
      } finally {
        $stream.Dispose()
      }
    }
  } finally {
    $archive.Dispose()
  }
  $expected = @{}
  foreach ($key in $Tree.Keys) { $expected[($key -replace '\\', '/')] = $Tree[$key] }
  return Compare-TreeHashes $expected $seen
}

$CargoTomlPath = Join-Path $Root 'Cargo.toml'
$CargoVersion = $null
if (Test-Path $CargoTomlPath) {
  $cargoText = Get-Content -Raw $CargoTomlPath
  $m = [regex]::Match($cargoText, '(?m)^version\s*=\s*"([^"]+)"')
  if ($m.Success) { $CargoVersion = $m.Groups[1].Value }
}
if ([string]::IsNullOrWhiteSpace($Version)) {
  if ($CargoVersion) {
    $Version = $CargoVersion
  } else {
    $Version = '1.0.0'
  }
} elseif ($CargoVersion -and $Version -ne $CargoVersion) {
  Write-Warning "Package Version '$Version' does not match Cargo.toml package version '$CargoVersion'. The zip name will use '$Version' while the binary version resource uses '$CargoVersion'."
}
$Exe = Join-Path $Root 'target\release\kakaview.exe'
$Ico = Join-Path $Root 'assets\kakaview-logo.ico'
$Dist = Join-Path $Root 'dist'
$PublishDir = Join-Path $Dist 'KakaView'

$ThumbDll = $null

if (-not $SkipBuild) {
  Write-Output "[1/5] cargo build --release --bin kakaview"
  Push-Location $Root
  $previousOutputEncoding = [Console]::OutputEncoding
  try {
    [Console]::OutputEncoding = [System.Text.Encoding]::UTF8
    $buildMessages = @(cargo build --release --bin kakaview --message-format=json-render-diagnostics)
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed (exit $LASTEXITCODE)" }
    $thumbMessages = @(cargo build --release -p kakaview-thumb --message-format=json-render-diagnostics)
    if ($LASTEXITCODE -ne 0) { throw "cargo build (kakaview-thumb) failed (exit $LASTEXITCODE)" }
    foreach ($line in $thumbMessages) {
      if ($line.StartsWith('{')) {
        $m = ConvertFrom-Json -InputObject $line
        if ($m.reason -eq 'compiler-message' -and $m.message.rendered) { Write-Output $m.message.rendered }
      } else { Write-Output $line }
    }
  } finally {
    [Console]::OutputEncoding = $previousOutputEncoding
    Pop-Location
  }
  # Cargo reports the executable path after applying its target directory and target settings.
  $Exe = $null
  $ThumbDll = $null
  foreach ($line in $buildMessages) {
    if (-not $line.StartsWith('{')) {
      Write-Output $line
      continue
    }
    $message = ConvertFrom-Json -InputObject $line
    if ($message.reason -eq 'compiler-message' -and $message.message.rendered) {
      Write-Output $message.message.rendered
    } elseif ($message.reason -eq 'compiler-artifact' -and $message.target.name -eq 'kakaview' -and $message.target.kind -contains 'bin' -and $message.executable) {
      $Exe = $message.executable
    }
  }
  foreach ($line in $thumbMessages) {
    if (-not $line.StartsWith('{')) { continue }
    $m = ConvertFrom-Json -InputObject $line
    if ($m.reason -eq 'compiler-artifact' -and $m.target.name -eq 'kakaview_thumb' -and $m.target.kind -contains 'cdylib' -and $m.filenames) {
      foreach ($f in $m.filenames) { if ($f -like '*.dll') { $ThumbDll = $f } }
    }
  }
  if (-not $Exe) { throw 'cargo build did not report the kakaview executable' }
  if (-not $ThumbDll) { $ThumbDll = Join-Path $Root 'target\release\kakaview_thumb.dll' }
}
if (-not $ThumbDll) { $ThumbDll = Join-Path $Root 'target\release\kakaview_thumb.dll' }
if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) { throw "release binary not found: $Exe" }
if (-not (Test-Path -LiteralPath $ThumbDll -PathType Leaf)) { throw "thumbnail provider DLL not found: $ThumbDll" }
Write-Output "release binary: $Exe"
Write-Output "thumbnail provider: $ThumbDll"

if (-not $SkipEmbed) {
  Write-Output "[2/5] embed icon / version / manifest"
  # kakaview.exe 是 GUI 子系统程序，直接用 & 调用不会等待退出、也不会设置 $LASTEXITCODE，
  # 所以用 Start-Process -Wait 拿真实的退出码。
  $embed = Start-Process -FilePath $Exe -ArgumentList @('--embed', "`"$Ico`"", "`"$Exe`"") -Wait -PassThru
  if ($embed.ExitCode -ne 0) { throw "resource embedding failed (exit $($embed.ExitCode))" }
} else {
  Write-Output "[2/5] skip resource embedding (-SkipEmbed)"
}

Write-Output "[3/5] stage package"
$sourceAssetsDir = Join-Path $Root 'assets'
if (-not (Test-Path -LiteralPath $sourceAssetsDir -PathType Container)) { throw "missing assets directory: $sourceAssetsDir" }
$sourceAssetsBefore = Get-TreeHashes $sourceAssetsDir
$distExisted = Test-Path -LiteralPath $Dist
if (-not $distExisted) { New-Item -ItemType Directory -Force -Path $Dist | Out-Null }
$stamp = (Get-Date -Format 'yyyyMMdd-HHmmss') + '-' + [guid]::NewGuid().ToString('N').Substring(0, 8)
$Work = Join-Path $Dist ".kv-stage-$stamp"
$Stage = Join-Path $Work 'KakaView'
$PublishZip = Join-Path $Dist "KakaView-$Version.zip"
$BackupRoot = Join-Path $Dist ".kv-backup-$stamp"
$BackupDir = Join-Path $BackupRoot 'KakaView'
$BackupZip = Join-Path $BackupRoot "KakaView-$Version.zip"
$hadDir = Test-Path -LiteralPath $PublishDir
$hadZip = Test-Path -LiteralPath $PublishZip
$oldExePresent = $false
$oldExeSha = $null
$oldZipSha = $null
if ($hadDir) {
  $oldExePath = Join-Path $PublishDir 'kakaview.exe'
  $oldExePresent = Test-Path -LiteralPath $oldExePath
  if ($oldExePresent) { $oldExeSha = (Get-FileHash -LiteralPath $oldExePath -Algorithm SHA256).Hash }
}
if ($hadZip) { $oldZipSha = (Get-FileHash -LiteralPath $PublishZip -Algorithm SHA256).Hash }
$stageHashes = $null
$dirBackedUp = $false
$dirPublished = $false
$zipBackedUp = $false
$zipPublished = $false
$committed = $false
$rollbackOk = $true
$exitError = $null

try {
  New-Item -ItemType Directory -Force -Path $Stage | Out-Null
  Resolve-RuntimeDependencies -RootDir $Root
  Copy-Item -LiteralPath $Exe (Join-Path $Stage 'kakaview.exe')

  $Assets = Join-Path $Stage 'assets'
  New-Item -ItemType Directory -Force -Path $Assets | Out-Null
  Copy-Item -LiteralPath $script:PdfiumDllSrc (Join-Path $Assets 'pdfium.dll')
  $pdfiumLic = Join-Path $Root 'assets\LICENSE-PDFium.txt'
  if (-not (Test-Path -LiteralPath $pdfiumLic)) { throw "missing license file: $pdfiumLic" }
  Copy-Item -LiteralPath $pdfiumLic (Join-Path $Assets 'LICENSE-PDFium.txt')
  Copy-Item -LiteralPath $ThumbDll (Join-Path $Assets 'kakaview_thumb.dll')
  # Sample images shown on the home screen / --demo (looked up under <exe>/assets/)
  foreach ($f in @('sample-coast.jpg', 'sample-evening.jpg', 'sample-mist.jpg', 'sample-bamboo.jpg')) {
    $src = Join-Path $Root "assets\$f"
    if (-not (Test-Path -LiteralPath $src)) { throw "missing sample image: $src" }
    Copy-Item -LiteralPath $src (Join-Path $Assets $f)
  }
  $samplesJson = Join-Path $Root 'assets\samples.json'
  if (Test-Path -LiteralPath $samplesJson) { Copy-Item -LiteralPath $samplesJson (Join-Path $Assets 'samples.json') }

  # double-click helpers (ASCII-only content so cmd.exe never mis-decodes them)
  $installBat = Join-Path $Stage 'install-KakaView.bat'
  $uninstallBat = Join-Path $Stage 'uninstall-KakaView.bat'
  [System.IO.File]::WriteAllText($installBat, "@echo off`r`nstart `"`" `"%~dp0kakaview.exe`" --install`r`n", (New-Object System.Text.UTF8Encoding($false)))
  [System.IO.File]::WriteAllText($uninstallBat, "@echo off`r`nstart `"`" `"%~dp0kakaview.exe`" --uninstall`r`n", (New-Object System.Text.UTF8Encoding($false)))

  $notes = Join-Path $Root '使用说明.txt'
  if (-not (Test-Path $notes)) { throw "missing usage notes: $notes" }
  Copy-Item $notes (Join-Path $Stage '使用说明.txt')

  foreach ($notice in @('LICENSE', 'THIRD_PARTY_NOTICES.md')) {
    $src = Join-Path $Root $notice
    if (-not (Test-Path $src)) { throw "missing license notice: $src" }
    Copy-Item $src (Join-Path $Stage $notice)
  }

  $LicensesDir = Join-Path $Stage 'licenses'
  New-Item -ItemType Directory -Force -Path $LicensesDir | Out-Null
  $licenseMap = @(
    @{ Src = 'assets\fonts\LICENSE-Inter.txt'; Dst = 'LICENSE-Inter.txt' },
    @{ Src = 'assets\OFL-Noto-Sans-SC.txt'; Dst = 'OFL-Noto-Sans-SC.txt' },
    @{ Src = 'assets\icons\LICENSE-Lucide.txt'; Dst = 'LICENSE-Lucide.txt' },
    @{ Src = 'assets\LICENSE-pdfium-render.txt'; Dst = 'LICENSE-pdfium-render.txt' }
  )
  foreach ($lic in $licenseMap) {
    $src = Join-Path $Root $lic.Src
    if (-not (Test-Path $src)) { throw "missing license file: $src" }
    Copy-Item $src (Join-Path $LicensesDir $lic.Dst)
  }

  Write-Output "[4/5] verify components"
  $checks = @(
    @{ Path = 'kakaview.exe'; Label = 'program' },
    @{ Path = '使用说明.txt'; Label = 'usage notes' },
    @{ Path = 'LICENSE'; Label = 'MIT license' },
    @{ Path = 'THIRD_PARTY_NOTICES.md'; Label = 'third-party notices' },
    @{ Path = 'install-KakaView.bat'; Label = 'install helper' },
    @{ Path = 'uninstall-KakaView.bat'; Label = 'uninstall helper' },
    @{ Path = 'assets\pdfium.dll'; Label = 'PDF / AI (pdfium)' },
    @{ Path = 'assets\kakaview_thumb.dll'; Label = 'Explorer thumbnail provider (PSD/PSB/AI/PDF/EPS/SVG/TIFF)' },
    @{ Path = 'assets\LICENSE-PDFium.txt'; Label = 'PDFium license' },
    @{ Path = 'assets\sample-coast.jpg'; Label = 'sample image coast' },
    @{ Path = 'assets\sample-evening.jpg'; Label = 'sample image evening' },
    @{ Path = 'assets\sample-mist.jpg'; Label = 'sample image mist' },
    @{ Path = 'assets\sample-bamboo.jpg'; Label = 'sample image bamboo' },
    @{ Path = 'licenses\LICENSE-Inter.txt'; Label = 'Inter font license' },
    @{ Path = 'licenses\OFL-Noto-Sans-SC.txt'; Label = 'Noto Sans SC font license' },
    @{ Path = 'licenses\LICENSE-Lucide.txt'; Label = 'Lucide icon license' },
    @{ Path = 'licenses\LICENSE-pdfium-render.txt'; Label = 'pdfium-render license' }
  )
  foreach ($c in $checks) {
    $p = Join-Path $Stage $c.Path
    if (-not (Test-Path $p)) { throw "package check failed: $($c.Label) missing ($($c.Path))" }
    Write-Output ("  ok  {0}" -f $c.Label)
  }

  $assetsError = Compare-TreeHashes $sourceAssetsBefore (Get-TreeHashes (Join-Path $Root 'assets'))
  if ($assetsError) { throw "source assets changed while staging: $assetsError" }

  Write-Output "[5/5] zip"
  $ZipTmp = Join-Path $Work "KakaView-$Version.zip"
  Compress-Archive -Path (Join-Path $Stage '*') -DestinationPath $ZipTmp -CompressionLevel Optimal
  $stageHashes = Get-TreeHashes $Stage
  $zipError = Test-ZipMatchesTree $ZipTmp $stageHashes
  if ($zipError) { throw "zip content verification failed: $zipError" }
  $ExtractDir = Join-Path $Work 'verify-extract'
  [System.IO.Compression.ZipFile]::ExtractToDirectory($ZipTmp, $ExtractDir)
  $extractError = Compare-TreeHashes $stageHashes (Get-TreeHashes $ExtractDir)
  if ($extractError) { throw "zip extraction verification failed: $extractError" }
  Write-Output ("  verified temp zip: {0} files, extracted EXE matches staged EXE" -f $stageHashes.Count)

  Write-Output "[publish] replace dist\KakaView and KakaView-$Version.zip as a pair"
  if ($hadDir -or $hadZip) { New-Item -ItemType Directory -Force -Path $BackupRoot | Out-Null }
  if ($hadDir) {
    Move-Item -LiteralPath $PublishDir -Destination $BackupDir
    $dirBackedUp = $true
  }
  Move-Item -LiteralPath $Stage -Destination $PublishDir
  $dirPublished = $true
  if ($hadZip) {
    Move-Item -LiteralPath $PublishZip -Destination $BackupZip
    $zipBackedUp = $true
  }
  Move-Item -LiteralPath $ZipTmp -Destination $PublishZip
  $zipPublished = $true

  $publishedError = Compare-TreeHashes $stageHashes (Get-TreeHashes $PublishDir)
  if ($publishedError) { throw "published directory verification failed: $publishedError" }
  $publishedZipError = Test-ZipMatchesTree $PublishZip $stageHashes
  if ($publishedZipError) { throw "published zip verification failed: $publishedZipError" }
  $committed = $true
} catch {
  $exitError = $_
  $mutated = $dirPublished -or $zipPublished -or $dirBackedUp -or $zipBackedUp
  $rollbackErrors = @()
  if ($mutated) {
    if ($zipPublished) {
      try {
        Remove-Item -LiteralPath $PublishZip -Force
        $zipPublished = $false
      } catch {
        $rollbackErrors += "remove published zip: $($_.Exception.Message) (candidate still at $PublishZip)"
      }
    }
    if ($zipBackedUp) {
      if (Test-Path -LiteralPath $PublishZip) {
        $rollbackErrors += "previous zip kept at $BackupZip (published zip still present at $PublishZip)"
      } else {
        try {
          Copy-Item -LiteralPath $BackupZip -Destination $PublishZip
          $zipBackedUp = $false
        } catch {
          $rollbackErrors += "restore previous zip: $($_.Exception.Message)"
        }
      }
    }
    if ($dirPublished) {
      try {
        Move-Item -LiteralPath $PublishDir -Destination (Join-Path $Work 'rolled-back-KakaView')
        $dirPublished = $false
      } catch {
        $rollbackErrors += "remove published directory: $($_.Exception.Message) (candidate still at $PublishDir)"
      }
    }
    if ($dirBackedUp) {
      if (Test-Path -LiteralPath $PublishDir) {
        $rollbackErrors += "previous directory kept at $BackupDir (published directory still present at $PublishDir)"
      } else {
        try {
          Move-Item -LiteralPath $BackupDir -Destination $PublishDir
          $dirBackedUp = $false
        } catch {
          $rollbackErrors += "restore previous directory: $($_.Exception.Message)"
        }
      }
    }
  }
  $pairErrors = @()
  if ($hadDir) {
    if (-not (Test-Path -LiteralPath $PublishDir -PathType Container)) {
      $pairErrors += 'published directory missing'
    } else {
      $restoredExe = Join-Path $PublishDir 'kakaview.exe'
      $restoredExePresent = Test-Path -LiteralPath $restoredExe -PathType Leaf
      if ($restoredExePresent -ne $oldExePresent) {
        $pairErrors += "published directory EXE presence differs from previous (expected $oldExePresent, actual $restoredExePresent)"
      } elseif ($oldExePresent -and ((Get-FileHash -LiteralPath $restoredExe -Algorithm SHA256).Hash -ne $oldExeSha)) {
        $pairErrors += 'published directory EXE differs from previous'
      }
    }
  } elseif (Test-Path -LiteralPath $PublishDir) {
    $pairErrors += 'unexpected directory remains after failed first publish'
  }
  if ($hadZip) {
    if (-not (Test-Path -LiteralPath $PublishZip)) {
      $pairErrors += 'published zip missing'
    } elseif ($oldZipSha -and ((Get-FileHash -LiteralPath $PublishZip -Algorithm SHA256).Hash -ne $oldZipSha)) {
      $pairErrors += 'published zip differs from previous'
    }
  } elseif (Test-Path -LiteralPath $PublishZip) {
    $pairErrors += 'unexpected zip remains after failed first publish'
  }
  if ($rollbackErrors.Count -gt 0 -or $pairErrors.Count -gt 0) {
    $rollbackOk = $false
    $keptPaths = @()
    if (Test-Path -LiteralPath $BackupRoot) { $keptPaths += $BackupRoot }
    if (Test-Path -LiteralPath $Work) { $keptPaths += $Work }
    Write-Warning ("recovery incomplete: {0}" -f (($rollbackErrors + $pairErrors) -join '; '))
    foreach ($kept in $keptPaths) { Write-Output "kept for recovery: $kept" }
  } elseif ($mutated) {
    Write-Output "rollback complete: previous dist\KakaView and zip restored"
  } elseif ($hadDir -or $hadZip) {
    Write-Output "publish not reached: previous dist\KakaView and zip untouched"
  } else {
    Write-Output "publish not reached: no partial release published"
  }
}

if ($committed -or $rollbackOk) {
  if (Test-Path -LiteralPath $BackupRoot) {
    try {
      Remove-Item -LiteralPath $BackupRoot -Recurse -Force
    } catch {
      Write-Warning "could not remove previous-version backup: $BackupRoot ($($_.Exception.Message))"
    }
  }
  if (Test-Path -LiteralPath $Work) {
    try {
      Remove-Item -LiteralPath $Work -Recurse -Force
    } catch {
      Write-Warning "leftover staging directory (remove manually): $Work ($($_.Exception.Message))"
    }
  }
} elseif (Test-Path -LiteralPath $Work) {
  Write-Warning "rollback incomplete; staging copy kept at $Work"
}

if ($exitError) {
  if (-not $distExisted -and (Test-Path -LiteralPath $Dist)) {
    if (@(Get-ChildItem -LiteralPath $Dist -Force).Count -eq 0) {
      Remove-Item -LiteralPath $Dist -Force
    }
  }
  try {
    $assetsErrorAfter = Compare-TreeHashes $sourceAssetsBefore (Get-TreeHashes $sourceAssetsDir)
    if ($assetsErrorAfter) {
      Write-Warning "source assets changed during failed run: $assetsErrorAfter"
    } else {
      Write-Output "source assets unchanged: assets\"
    }
  } catch {
    Write-Warning "could not verify source assets after failed run: $($_.Exception.Message)"
  }
  if (-not $rollbackOk) {
    $keptPaths = @()
    if (Test-Path -LiteralPath $BackupRoot) { $keptPaths += $BackupRoot }
    if (Test-Path -LiteralPath $Work) { $keptPaths += $Work }
    throw ("{0} [rollback incomplete; kept for recovery: {1}]" -f $exitError.Exception.Message, ($keptPaths -join '; '))
  }
  throw $exitError
}

try {
  $assetsErrorEnd = Compare-TreeHashes $sourceAssetsBefore (Get-TreeHashes $sourceAssetsDir)
  if ($assetsErrorEnd) {
    Write-Warning "source assets changed during packaging: $assetsErrorEnd"
  } else {
    Write-Output "source assets unchanged: assets\"
  }
} catch {
  Write-Warning "could not verify source assets after packaging: $($_.Exception.Message)"
}

$exeMb = [math]::Round((Get-Item (Join-Path $PublishDir 'kakaview.exe')).Length / 1MB, 2)
$stageBytes = (Get-ChildItem $PublishDir -Recurse -File | Measure-Object -Property Length -Sum).Sum
$stageMb = [math]::Round($stageBytes / 1MB, 1)
$zipMb = [math]::Round((Get-Item $PublishZip).Length / 1MB, 1)
Write-Output ("summary: exe={0} MB, staged={1} MB, zip={2} MB" -f $exeMb, $stageMb, $zipMb)
Write-Output "package: $PublishZip"
Write-Output "staged:  $PublishDir"
