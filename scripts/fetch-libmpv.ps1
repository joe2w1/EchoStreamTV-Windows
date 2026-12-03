param(
  [string]$OutDir = "$PSScriptRoot\..\src-tauri\resources"
)
$ErrorActionPreference = "Stop"

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$TargetDll = Join-Path $OutDir "libmpv-2.dll"
if (Test-Path $TargetDll) {
  Write-Output "libmpv-2.dll already exists at $TargetDll"
  exit 0
}

$headers = @{ "User-Agent" = "EchoStreamTV-Build/1.7.0" }
$repos = @("shinchiro/mpv-winbuild-cmake", "zhongfly/mpv-winbuild-cmake")
$asset = $null

foreach ($repo in $repos) {
  try {
    Write-Output "Querying GitHub releases for $repo..."
    $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$repo/releases/latest" -Headers $headers
    # Prefer baseline x86_64 (not v3 AVX2-only) mpv-dev-x86_64-*.7z
    $asset = $rel.assets | Where-Object { $_.name -match '^mpv-dev-x86_64-\d+.*\.7z$' -and $_.name -notmatch 'v3' } | Select-Object -First 1
    if (-not $asset) {
      $asset = $rel.assets | Where-Object { $_.name -match '^mpv-dev-x86_64.*\.7z$' } | Select-Object -First 1
    }
    if ($asset) {
      Write-Output "Found asset: $($asset.name) ($($asset.browser_download_url))"
      break
    }
  } catch {
    Write-Warning "Failed to query $repo : $_"
  }
}

if (-not $asset) {
  throw "Could not find mpv-dev-x86_64 .7z asset in GitHub releases."
}

$tmpDir = Join-Path $env:TEMP ("echostream_libmpv_" + [guid]::NewGuid().ToString("N").Substring(0, 8))
New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
$archivePath = Join-Path $tmpDir $asset.name

Write-Output "Downloading $($asset.name)..."
Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $archivePath -Headers $headers

$extractDir = Join-Path $tmpDir "extracted"
New-Item -ItemType Directory -Force -Path $extractDir | Out-Null

if (Get-Command 7z -ErrorAction SilentlyContinue) {
  & 7z x $archivePath "-o$extractDir" -y | Out-Null
} else {
  & tar -xf $archivePath -C $extractDir
}

$found = Get-ChildItem -Path $extractDir -Recurse -Filter "libmpv-2.dll" | Select-Object -First 1
if (-not $found) {
  throw "libmpv-2.dll not found inside $($asset.name)"
}

Copy-Item -Path $found.FullName -Destination $TargetDll -Force
Remove-Item -Path $tmpDir -Recurse -Force -ErrorAction SilentlyContinue
Write-Output "Successfully extracted libmpv-2.dll to $TargetDll"
