!macro NSIS_HOOK_POSTINSTALL
  ; Remove any leftover gzip-compressed daemons from earlier builds so yi-agentd-dist/
  ; only retains the uncompressed binaries installed by this release.
  Delete "$INSTDIR\yi-agentd-dist\yi-agentd-*.gz"
  ClearErrors
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ; Remove any leftover daemon binaries from earlier versions after uninstall succeeds
  ; (running post-uninstall avoids touching files if the user cancels at CheckIfAppIsRunning).
  Delete /REBOOTOK "$INSTDIR\yi-agentd-dist\yi-agentd-*"
  RMDir /REBOOTOK "$INSTDIR\yi-agentd-dist"
  RMDir /REBOOTOK "$INSTDIR"
  ClearErrors
!macroend
