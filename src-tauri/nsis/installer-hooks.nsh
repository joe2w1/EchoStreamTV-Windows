!macro NSIS_HOOK_POSTINSTALL
  IfSilent +2 0
    ExecWait '"$INSTDIR\echostream-tv.exe" --installer-setup'
!macroend
