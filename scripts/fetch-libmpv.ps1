param(
  [string]$OutDir = "$PSScriptRoot\..\src-tauri\resources",
  [string]$Url,
  [string]$ExpectedSha256,
  [string]$ExpectedDllSha256,
  [string]$ArchivePath,
  [switch]$Force
)
$ErrorActionPreference = "Stop"

# Enforce TLS 1.2 for Windows 10 PowerShell 5.1
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

# Pinned release matching verified libmpv-2.dll (v0.42.0-38-gbcde6b93c)
$PinnedUrl = "https://github.com/shinchiro/mpv-winbuild-cmake/releases/download/20261111/mpv-dev-x86_64-20261111-git-bcde6b93cc.7z"
$PinnedArchiveSha256 = "273C079B11EA5575822F972756F4C9A71149A5C10130353ABEB8586738938452"
$PinnedDllSha256 = "88504EE5560942A955405E99DFB5971368E4CF851321F36565BF2A667271DB1B"

if (-not $Url -and -not $ArchivePath) {
  $Url = $PinnedUrl
  if (-not $PSBoundParameters.ContainsKey("ExpectedSha256")) {
    $ExpectedSha256 = $PinnedArchiveSha256
  }
}
if (-not $PSBoundParameters.ContainsKey("ExpectedDllSha256")) {
  $ExpectedDllSha256 = $PinnedDllSha256
}

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$TargetDll = Join-Path $OutDir "libmpv-2.dll"

if ((Test-Path $TargetDll) -and (-not $Force)) {
  if ($ExpectedDllSha256) {
    $actualDllHash = (Get-FileHash -Path $TargetDll -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($actualDllHash -eq $ExpectedDllSha256.ToUpperInvariant()) {
      Write-Output "libmpv-2.dll already exists at $TargetDll (SHA-256 verified: $actualDllHash)"
      exit 0
    }
    # A DLL that is not the pinned build must never be bundled (P1-33): fail, don't warn.
    [Console]::Error.WriteLine("ERROR: libmpv-2.dll at $TargetDll has SHA-256 $actualDllHash, expected $($ExpectedDllSha256.ToUpperInvariant()). Delete it or run with -Force to fetch and verify the pinned build.")
    exit 1
  }
  Write-Output "libmpv-2.dll already exists at $TargetDll (no SHA-256 given, not verified)"
  exit 0
}

function Expand-MpvArchive {
  param(
    [Parameter(Mandatory = $true)][string]$Archive,
    [Parameter(Mandatory = $true)][string]$Destination
  )

  $ext = [System.IO.Path]::GetExtension($Archive).ToLowerInvariant()
  if ($ext -eq ".zip") {
    Expand-Archive -Path $Archive -DestinationPath $Destination -Force
    return
  }

  if ($ext -eq ".7z") {
    $candidates = @()
    foreach ($cmdName in @("7z", "7za")) {
      $cmd = Get-Command $cmdName -ErrorAction SilentlyContinue
      if ($cmd) { $candidates += $cmd.Source }
    }
    $candidates += @(
      "$env:ProgramFiles\7-Zip\7z.exe",
      "${env:ProgramFiles(x86)}\7-Zip\7z.exe",
      "C:\ProgramData\chocolatey\bin\7z.exe",
      "$env:LOCALAPPDATA\Microsoft\WinGet\Links\7z.exe"
    )
    $sevenZip = $candidates | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
    if ($sevenZip) {
      & $sevenZip x $Archive "-o$Destination" -y | Out-Null
      if ($LASTEXITCODE -ne 0) {
        throw "7-Zip extraction failed with exit code $LASTEXITCODE."
      }
      return
    }
  }

  # Fallback to tar.exe (supported on Windows 10 1803+ / Windows 11 for zip/tar, and some 7z builds)
  $tarCmd = Get-Command "tar.exe" -ErrorAction SilentlyContinue
  if ($tarCmd) {
    & $tarCmd.Source -xf $Archive -C $Destination 2>$null
    $tarExit = $LASTEXITCODE
    $extractedDll = Get-ChildItem -Path $Destination -Recurse -Filter "libmpv-2.dll" -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($tarExit -eq 0 -and $extractedDll) {
      return
    }
  }

  throw "Unable to extract '$Archive'. On Windows 10/11, install 7-Zip (`winget install 7zip.7zip`) or supply a .zip archive via -ArchivePath / -Url."
}

$tmpDir = Join-Path $env:TEMP ("echostream_libmpv_" + [guid]::NewGuid().ToString("N").Substring(0, 8))
New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null

try {
  $localArchive = $null
  if ($ArchivePath) {
    if (-not (Test-Path $ArchivePath)) {
      throw "ArchivePath not found: $ArchivePath"
    }
    $localArchive = (Resolve-Path $ArchivePath).Path
  } else {
    $archiveName = [System.IO.Path]::GetFileName(([System.Uri]$Url).AbsolutePath)
    if (-not $archiveName) { $archiveName = "mpv-dev.7z" }
    $localArchive = Join-Path $tmpDir $archiveName
    $headers = @{ "User-Agent" = "EchoStreamTV-Build/$((Get-Content -Raw (Join-Path $PSScriptRoot "..\VERSION")).Trim())" }
    Write-Output "Downloading $Url..."
    Invoke-WebRequest -Uri $Url -OutFile $localArchive -Headers $headers -UseBasicParsing
  }

  if ($ExpectedSha256) {
    $actualArchiveHash = (Get-FileHash -Path $localArchive -Algorithm SHA256).Hash.ToUpperInvariant()
    $expectedArchiveUpper = $ExpectedSha256.ToUpperInvariant()
    if ($actualArchiveHash -ne $expectedArchiveUpper) {
      throw "Archive SHA-256 mismatch! Expected $expectedArchiveUpper, got $actualArchiveHash"
    }
    Write-Output "Archive SHA-256 verified: $actualArchiveHash"
  }

  $extractDir = Join-Path $tmpDir "extracted"
  New-Item -ItemType Directory -Force -Path $extractDir | Out-Null

  Expand-MpvArchive -Archive $localArchive -Destination $extractDir

  $found = Get-ChildItem -Path $extractDir -Recurse -Filter "libmpv-2.dll" | Select-Object -First 1
  if (-not $found) {
    throw "libmpv-2.dll not found inside $localArchive"
  }

  if ($ExpectedDllSha256) {
    $actualDllHash = (Get-FileHash -Path $found.FullName -Algorithm SHA256).Hash.ToUpperInvariant()
    $expectedDllUpper = $ExpectedDllSha256.ToUpperInvariant()
    if ($actualDllHash -ne $expectedDllUpper) {
      throw "Extracted libmpv-2.dll SHA-256 mismatch! Expected $expectedDllUpper, got $actualDllHash"
    }
    Write-Output "Extracted libmpv-2.dll SHA-256 verified: $actualDllHash"
  }

  Copy-Item -Path $found.FullName -Destination $TargetDll -Force
  Write-Output "Successfully installed libmpv-2.dll to $TargetDll"
} finally {
  Remove-Item -Path $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
