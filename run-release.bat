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

tasklist /FI "IMAGENAME eq echostream-tv.exe" /NH | findstr /I "echostream-tv.exe" >nul
if not errorlevel 1 (
  echo ERROR: echostream-tv.exe is currently running. Please close EchoStreamTV before rebuilding.
  popd
  exit /b 1
)

tasklist /FI "IMAGENAME eq EchoStreamTV.exe" /NH | findstr /I "EchoStreamTV.exe" >nul
if not errorlevel 1 (
  echo ERROR: EchoStreamTV.exe is currently running. Please close EchoStreamTV before rebuilding.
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

call npx tauri build --no-bundle
if errorlevel 1 (
  echo Tauri release build failed.
  popd
  exit /b 1
)

if not exist "%~dp0src-tauri\target\release\echostream-tv.exe" (
  echo ERROR: Built binary not found at src-tauri\target\release\echostream-tv.exe.
  popd
  exit /b 1
)

copy /Y "%~dp0src-tauri\resources\libmpv-2.dll" "%~dp0src-tauri\target\release\libmpv-2.dll" >nul
if errorlevel 1 (
  echo ERROR: Failed to copy libmpv-2.dll to src-tauri\target\release\libmpv-2.dll.
  popd
  exit /b 1
)

if /I "%~1"=="--no-launch" (
  echo Release build and DLL verification passed [no-launch].
  popd
  exit /b 0
)

start "" "%~dp0src-tauri\target\release\echostream-tv.exe"
popd
exit /b 0
