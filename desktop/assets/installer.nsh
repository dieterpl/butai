; An update runs the old version's uninstaller too. Only a real uninstall takes
; the background service and the command line with it.
!macro customUnInstall
  ${ifNot} ${isUpdated}
    nsExec::Exec '"$INSTDIR\resources\bin\butai.exe" service uninstall --all'
  ${endIf}
!macroend
