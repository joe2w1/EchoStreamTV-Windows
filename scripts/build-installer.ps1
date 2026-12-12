$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
$env:PATH = "$env:USERPROFILE\.cargo\bin;C:\Program Files\nodejs;" + $env:PATH

# Verifies (or fetches) the pinned libmpv-2.dll. A script's `exit 1` does not throw here, so
# check the exit code: a mismatched DLL must stop the build before anything is bundled (P1-33).
& "$PSScriptRoot\fetch-libmpv.ps1"
if ($LASTEXITCODE -ne 0) { throw "libmpv-2.dll is missing or does not match the pinned SHA-256 (fetch-libmpv.ps1 exit $LASTEXITCODE); the installer was not built." }

$TauriConfPath = Join-Path $Root "src-tauri\tauri.conf.json"
$TauriConf = Get-Content -Path $TauriConfPath -Raw | ConvertFrom-Json
$AppVersion = $TauriConf.version
if (-not $AppVersion) {
  throw "Could not read version from $TauriConfPath"
}

Set-Location $Root
& npx.cmd tauri build --bundles nsis
if ($LASTEXITCODE -ne 0) { throw "Tauri NSIS build failed" }

$NsisOut = Join-Path $Root "src-tauri\target\release\bundle\nsis"
$InstallerDir = Join-Path $Root "installer"
New-Item -ItemType Directory -Force -Path $InstallerDir | Out-Null

$SetupExe = Get-ChildItem -Path $NsisOut -Filter "*_${AppVersion}_*-setup.exe" -File -ErrorAction SilentlyContinue |
  Sort-Object LastWriteTimeUtc -Descending |
  Select-Object -First 1

if (-not $SetupExe) {
  $SetupExe = Get-ChildItem -Path $NsisOut -Filter "*${AppVersion}*-setup.exe" -File -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTimeUtc -Descending |
    Select-Object -First 1
}

if (-not $SetupExe) {
  throw "No version-matched (*${AppVersion}*-setup.exe) installer found in $NsisOut"
}

$Dest = Join-Path $InstallerDir $SetupExe.Name
Copy-Item -Path $SetupExe.FullName -Destination $Dest -Force
Write-Output "Installer copied to: $Dest"
