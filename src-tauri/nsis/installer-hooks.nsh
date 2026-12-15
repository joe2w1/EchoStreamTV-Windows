; Hooks for Tauri's NSIS installer (bundle.windows.nsis.installerHooks).
;
; P4-18. The app keeps its library in %LOCALAPPDATA%\EchoStreamTV (read from the environment, as
; the app itself does) and its secrets in Credential Manager entries named EchoStreamTV/...: the
; database key, the parental PIN and each account's details.

; Sets VAR to the library folder, <LOCALAPPDATA>\EchoStreamTV, or to "" when no local app data
; folder is known.
!macro ECHOSTV_DATA_DIR VAR
  ReadEnvStr ${VAR} LOCALAPPDATA
  StrCmp ${VAR} "" 0 +2
    StrCpy ${VAR} $LOCALAPPDATA
  StrCmp ${VAR} "" +2 0
    StrCpy ${VAR} "${VAR}\EchoStreamTV"
!macroend

; The account wizard (--installer-setup) is for a fresh install. When the library already exists
; (an upgrade, or a reinstall over kept data) its accounts are there, so the installer neither
; starts the wizard nor waits for it. The app checks again at launch (lib.rs).
!macro NSIS_HOOK_POSTINSTALL
  IfSilent echostv_post_done
  Push $R0
  !insertmacro ECHOSTV_DATA_DIR $R0
  StrCmp $R0 "" echostv_post_setup
  IfFileExists "$R0\echostream.db" echostv_post_skip
  echostv_post_setup:
    Pop $R0
    ExecWait '"$INSTDIR\echostream-tv.exe" --installer-setup'
    Goto echostv_post_done
  echostv_post_skip:
    Pop $R0
  echostv_post_done:
!macroend

; "Delete app data" on the uninstaller's confirmation page (unticked by default; /DELETEAPPDATA in
; silent mode) also removes the app's own library folder and its Credential Manager entries. An
; uninstall run by an update (/UPDATE) never does. Tauri's template has already removed the
; WebView data kept under the bundle identifier by the time this runs.
!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $DeleteAppDataCheckboxState = 1
  ${AndIf} $UpdateMode <> 1
    Push $R0
    !insertmacro ECHOSTV_DATA_DIR $R0
    StrCmp $R0 "" +2 0
      RMDir /r "$R0"
    ; Every generic credential whose name starts with EchoStreamTV/ ("EchoStreamTV-test/", the
    ; unit tests' entries, does not match). For installer tests, ECHOSTREAM_UNINSTALL_CRED_PREFIX
    ; can point this at a separate test namespace of the form EchoStreamTV-<name>/ instead.
    nsExec::Exec `powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$$p = 'EchoStreamTV/'; if ($$env:ECHOSTREAM_UNINSTALL_CRED_PREFIX -match '^EchoStreamTV-[A-Za-z0-9]+/$$') { $$p = $$env:ECHOSTREAM_UNINSTALL_CRED_PREFIX }; cmdkey /list | ForEach-Object { if ($$_ -match 'target=(\S+)' -and $$Matches[1].StartsWith($$p)) { cmdkey /delete:$$($$Matches[1]) | Out-Null } }"`
    Pop $R0
    Pop $R0
  ${EndIf}
!macroend
