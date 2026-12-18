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

# VERSION is the app version; package.json, Cargo.toml and tauri.conf.json carry copies.
& node (Join-Path $PSScriptRoot "version.mjs") check
if ($LASTEXITCODE -ne 0) { throw "The version copies don't match VERSION (scripts/version.mjs); the installer was not built." }

# P4-19: an installer is built only from code that passes its checks. A failing step stops the
# script (non-zero exit) before anything is bundled.
Write-Output "Checking the frontend (tsc and vite build)..."
& npm.cmd run build
if ($LASTEXITCODE -ne 0) { throw "npm run build failed (exit $LASTEXITCODE); the installer was not built." }
Write-Output "Running the Rust tests in release mode..."
& cargo test --release --manifest-path (Join-Path $Root "src-tauri\Cargo.toml")
if ($LASTEXITCODE -ne 0) { throw "cargo test --release failed (exit $LASTEXITCODE); the installer was not built." }

# Signing (P4-19): with ECHO_SIGN_CERT set, Tauri signs the app exe and libmpv-2.dll before
# bundling, and the uninstaller and the installer, through scripts\sign-file.ps1 (see that file
# for the settings). Each signed file is logged to a manifest, checked after the build.
$BuildArgs = @("tauri", "build", "--bundles", "nsis")
$Signing = [bool]$env:ECHO_SIGN_CERT
$Manifest = Join-Path $Root "src-tauri\target\sign-manifest.txt"
$MpvDll = Join-Path $Root "src-tauri\resources\libmpv-2.dll"
$MpvDllUnsigned = Join-Path $Root "src-tauri\target\libmpv-2.unsigned.dll"
if ($Signing) {
  $SignScript = Join-Path $PSScriptRoot "sign-file.ps1"
  $SignConfig = @{ bundle = @{ windows = @{ signCommand = @{
    cmd = "powershell.exe"
    args = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $SignScript, "%1")
  } } } } | ConvertTo-Json -Depth 8
  $SignConfigPath = Join-Path $Root "src-tauri\target\sign-config.json"
  New-Item -ItemType Directory -Force -Path (Split-Path -Parent $SignConfigPath) | Out-Null
  [System.IO.File]::WriteAllText($SignConfigPath, $SignConfig, (New-Object System.Text.UTF8Encoding $false))
  $BuildArgs += @("--config", $SignConfigPath)
  Remove-Item -LiteralPath $Manifest -Force -ErrorAction SilentlyContinue
  $env:ECHO_SIGN_MANIFEST = $Manifest
  # Tauri signs bundled resources in place. The installer gets the signed copy; the source tree
  # keeps the pinned, unsigned DLL that fetch-libmpv.ps1 checks on the next build.
  Copy-Item -LiteralPath $MpvDll -Destination $MpvDllUnsigned -Force
  Write-Output "Signing with ECHO_SIGN_CERT."
} else {
  Write-Output "ECHO_SIGN_CERT is not set: the installer will not be signed."
}
try {
  & npx.cmd @BuildArgs
  $BuildExit = $LASTEXITCODE
} finally {
  if ($Signing) {
    Copy-Item -LiteralPath $MpvDllUnsigned -Destination $MpvDll -Force
    Remove-Item -LiteralPath $MpvDllUnsigned -Force
  }
}
if ($BuildExit -ne 0) { throw "Tauri NSIS build failed" }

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

if ($Signing) {
  # The files packed into the installer are checked through the manifest: Tauri restores the
  # unpatched, unsigned app exe in target\release once it has bundled the signed one.
  $Signed = @(Get-Content -LiteralPath $Manifest -ErrorAction SilentlyContinue | ForEach-Object { ($_ -split "`t", 2)[1] })
  foreach ($Leaf in @("echostream-tv.exe", "libmpv-2.dll")) {
    if (-not ($Signed | Where-Object { (Split-Path -Leaf $_) -eq $Leaf })) { throw "$Leaf was not signed before bundling." }
  }
  Write-Output ("Signed before bundling: {0}" -f (($Signed | ForEach-Object { Split-Path -Leaf $_ }) -join ", "))
  $Sig = Get-AuthenticodeSignature -LiteralPath $Dest
  if (-not $Sig.SignerCertificate) { throw "$Dest is not signed." }
  $Stamp = if ($Sig.TimeStamperCertificate) { "timestamped" } else { "no timestamp" }
  Write-Output ("Signature of {0}: {1}, signed by {2}, {3}" -f (Split-Path -Leaf $Dest), $Sig.Status, $Sig.SignerCertificate.Subject, $Stamp)
  if ($Sig.Status -ne "Valid") { Write-Output "  ($($Sig.StatusMessage))" }
}
