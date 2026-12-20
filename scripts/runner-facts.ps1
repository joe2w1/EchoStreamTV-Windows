<#
.SYNOPSIS
  Prints what the journeys and the benches depend on: free disk space, TEMP, the WebView2
  runtime, the session, the screen, the GPU and the audio devices.

.DESCRIPTION
  For CI logs (.github/workflows/journeys.yml): a failure on a GitHub runner can't be reproduced
  anywhere else, so the facts it ran with are printed first. Read-only.

.EXAMPLE
  pwsh -File scripts/runner-facts.ps1
.EXAMPLE
  pwsh -File scripts/runner-facts.ps1 -DiskOnly
#>
param([switch]$DiskOnly)

function Show-Disk {
  Get-PSDrive -PSProvider FileSystem | Where-Object { $_.Used -or $_.Free } | ForEach-Object {
    Write-Output ("disk {0}: {1,7:N1} GB free of {2,7:N1} GB" -f $_.Name, ($_.Free / 1GB), (($_.Used + $_.Free) / 1GB))
  }
  Write-Output "TEMP: $env:TEMP"
  if ($env:GITHUB_WORKSPACE) { Write-Output "workspace: $env:GITHUB_WORKSPACE" }
  $target = Join-Path $PSScriptRoot '..\src-tauri\target'
  if (Test-Path $target) {
    Get-ChildItem $target -Directory | ForEach-Object {
      $size = (Get-ChildItem $_.FullName -Recurse -File -Force -ErrorAction SilentlyContinue | Measure-Object Length -Sum).Sum
      Write-Output ("target\{0}: {1:N1} GB" -f $_.Name, ($size / 1GB))
    }
  }
}

if ($DiskOnly) { Show-Disk; exit 0 }

$os = Get-CimInstance Win32_OperatingSystem
Write-Output "OS: $($os.Caption) $($os.Version), $([math]::Round($os.TotalVisibleMemorySize / 1MB, 1)) GB memory"
Write-Output "CPU: $((Get-CimInstance Win32_Processor | Select-Object -First 1).Name), $([Environment]::ProcessorCount) logical"
Show-Disk

# WebView2 Evergreen runtime: per-machine (32-bit view), per-machine (64-bit view) or per-user.
$client = 'Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}'
$found = $false
foreach ($key in "HKLM:\SOFTWARE\WOW6432Node\$client", "HKLM:\SOFTWARE\$client", "HKCU:\SOFTWARE\$client") {
  $pv = (Get-ItemProperty -Path $key -ErrorAction SilentlyContinue).pv
  if ($pv -and $pv -ne '0.0.0.0') { Write-Output "WebView2 runtime: $pv ($key)"; $found = $true }
}
if (-not $found) { Write-Output "WebView2 runtime: not found in the registry" }
$edge = Get-ChildItem 'C:\Program Files (x86)\Microsoft\EdgeWebView\Application' -Directory -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name
if ($edge) { Write-Output "EdgeWebView folders: $($edge -join ', ')" }
# Policies that can change what WebView2 accepts (remote debugging, extra browser arguments).
$policies = foreach ($root in 'HKLM:\SOFTWARE\Policies\Microsoft\Edge', 'HKCU:\SOFTWARE\Policies\Microsoft\Edge') {
  Get-ChildItem $root -Recurse -ErrorAction SilentlyContinue | ForEach-Object { $_.PSPath } | Select-Object -First 20
  if (Test-Path $root) { $root }
}
foreach ($key in ($policies | Select-Object -Unique)) {
  $props = Get-ItemProperty -Path $key -ErrorAction SilentlyContinue
  $names = $props.PSObject.Properties | Where-Object { $_.Name -notlike 'PS*' } | ForEach-Object { "$($_.Name)=$($_.Value)" }
  Write-Output "Edge policy $(Split-Path $key -NoQualifier): $($names -join '; ')"
}
if (-not $policies) { Write-Output "Edge policies: none" }
# Ports nobody can listen on (Hyper-V and WinNAT reserve ranges).
$excluded = netsh interface ipv4 show excludedportrange protocol=tcp | Where-Object { $_ -match '^\s*\d+\s+\d+' } | ForEach-Object { ($_.Trim() -split '\s+')[0..1] -join '-' }
Write-Output "excluded TCP ports: $(if ($excluded) { $excluded -join ', ' } else { 'none' })"

$session = (Get-Process -Id $PID).SessionId
$elevated = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
Write-Output "session: $session, interactive: $([Environment]::UserInteractive), user: $env:USERNAME, elevated: $elevated"
$explorer = @(Get-Process explorer -ErrorAction SilentlyContinue | ForEach-Object { $_.SessionId })
Write-Output "explorer.exe sessions: $(if ($explorer.Count) { $explorer -join ', ' } else { 'none' })"
try {
  Add-Type -AssemblyName System.Windows.Forms
  $screen = [System.Windows.Forms.Screen]::PrimaryScreen
  Write-Output "screen: $($screen.Bounds.Width)x$($screen.Bounds.Height), $([System.Windows.Forms.Screen]::AllScreens.Count) display(s)"
} catch { Write-Output "screen: unknown ($($_.Exception.Message))" }
Get-CimInstance Win32_VideoController | ForEach-Object { Write-Output "GPU: $($_.Name) ($($_.VideoModeDescription))" }
$audio = @(Get-CimInstance Win32_SoundDevice -ErrorAction SilentlyContinue)
Write-Output "audio devices: $($audio.Count) $(($audio | ForEach-Object Name) -join '; ')"
