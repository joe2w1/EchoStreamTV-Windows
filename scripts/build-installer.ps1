$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
$env:PATH = "$env:USERPROFILE\.cargo\bin;C:\Program Files\nodejs;" + $env:PATH

& "$PSScriptRoot\fetch-libmpv.ps1"

Set-Location $Root
& npm.cmd run build
if ($LASTEXITCODE -ne 0) { throw "Frontend build failed" }

& npx.cmd tauri build --bundles nsis
if ($LASTEXITCODE -ne 0) { throw "Tauri NSIS build failed" }

$NsisOut = Join-Path $Root "src-tauri\target\release\bundle\nsis"
$InstallerDir = Join-Path $Root "installer"
New-Item -ItemType Directory -Force -Path $InstallerDir | Out-Null

$SetupExe = Get-ChildItem -Path $NsisOut -Filter "*-setup.exe" | Select-Object -First 1
if (-not $SetupExe) {
  throw "No *-setup.exe found in $NsisOut"
}

$Dest = Join-Path $InstallerDir $SetupExe.Name
Copy-Item -Path $SetupExe.FullName -Destination $Dest -Force
Write-Output "Installer copied to: $Dest"
