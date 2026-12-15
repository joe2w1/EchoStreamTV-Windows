# Signs one file with signtool (P4-19). build-installer.ps1 passes this script to Tauri as its
# sign command when ECHO_SIGN_CERT is set, so Tauri calls it for the app exe before bundling and
# for the uninstaller and the installer it builds.
#
#   ECHO_SIGN_CERT           a .pfx file, or the SHA-1 thumbprint of a certificate in the
#                            current user's or the machine's certificate store
#   ECHO_SIGN_CERT_PASSWORD  the .pfx password, if it has one
#   ECHO_SIGN_TIMESTAMP_URL  RFC 3161 timestamp server (default http://timestamp.digicert.com);
#                            "none" signs without a timestamp (the signature then expires with
#                            the certificate: for test certificates only)
param([Parameter(Mandatory = $true)][string]$Path)
$ErrorActionPreference = "Stop"

$Cert = $env:ECHO_SIGN_CERT
if (-not $Cert) { throw "ECHO_SIGN_CERT is not set." }
if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { throw "Nothing to sign at $Path." }

$SignTool = (Get-Command signtool.exe -ErrorAction SilentlyContinue).Source
if (-not $SignTool) {
  $Kits = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
  $SignTool = Get-ChildItem -Path $Kits -Filter signtool.exe -Recurse -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match '\\x64\\signtool\.exe$' } |
    Sort-Object FullName -Descending |
    Select-Object -First 1 -ExpandProperty FullName
}
if (-not $SignTool) { throw "signtool.exe was not found: install the Windows SDK's signing tools." }

$SignArgs = @("sign", "/fd", "SHA256")
if (Test-Path -LiteralPath $Cert -PathType Leaf) {
  $SignArgs += @("/f", $Cert)
  if ($env:ECHO_SIGN_CERT_PASSWORD) { $SignArgs += @("/p", $env:ECHO_SIGN_CERT_PASSWORD) }
} elseif ($Cert -match '^[0-9A-Fa-f]{40}$') {
  $SignArgs += @("/sha1", $Cert)
} else {
  throw "ECHO_SIGN_CERT must be a .pfx file or a 40-character certificate thumbprint."
}

$Timestamp = $env:ECHO_SIGN_TIMESTAMP_URL
if ($null -eq $Timestamp -or $Timestamp -eq "") { $Timestamp = "http://timestamp.digicert.com" }
if ($Timestamp -ne "none") { $SignArgs += @("/tr", $Timestamp, "/td", "SHA256") }

& $SignTool @SignArgs $Path
if ($LASTEXITCODE -ne 0) { throw "signtool failed (exit $LASTEXITCODE) for $Path." }
