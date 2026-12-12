@echo off
setlocal
pushd "%~dp0"

set "PATH=%USERPROFILE%\.cargo\bin;C:\Program Files\nodejs;%~dp0src-tauri\resources;%PATH%"

if not exist "%~dp0node_modules\.bin\vite.cmd" (
  echo node_modules\.bin\vite.cmd not found. Running npm install...
  call npm install
  if errorlevel 1 (
    echo npm install failed.
    popd
    exit /b 1
  )
)

powershell -NoProfile -ExecutionPolicy Bypass -Command "$c = Get-NetTCPConnection -LocalPort 1420 -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1; if ($c) { $p = Get-Process -Id $c.OwningProcess -ErrorAction SilentlyContinue; $name = if ($p) { $p.ProcessName } else { 'unknown' }; Write-Host ('ERROR: Port 1420 is already in use by PID ' + $c.OwningProcess + ' (' + $name + ').'); exit 1 }; exit 0"
if errorlevel 1 (
  popd
  exit /b 1
)

if not exist "%~dp0src-tauri\resources\libmpv-2.dll" (
  echo libmpv-2.dll not found. Fetching via scripts\fetch-libmpv.ps1...
  powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\fetch-libmpv.ps1"
  if errorlevel 1 (
    echo Failed to fetch libmpv-2.dll.
    popd
    exit /b 1
  )
)

if not exist "%~dp0src-tauri\target\debug" (
  mkdir "%~dp0src-tauri\target\debug"
)
copy /Y "%~dp0src-tauri\resources\libmpv-2.dll" "%~dp0src-tauri\target\debug\libmpv-2.dll" >nul
if errorlevel 1 (
  echo Failed to stage libmpv-2.dll into src-tauri\target\debug.
  popd
  exit /b 1
)

if /I "%~1"=="--check" (
  echo Preflight checks and DLL staging passed.
  popd
  exit /b 0
)

call npm run tauri dev
set "EXIT_CODE=%errorlevel%"
popd
exit /b %EXIT_CODE%
