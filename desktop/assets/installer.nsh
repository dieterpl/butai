; An update runs the old version's uninstaller too. Only a real uninstall takes
; the background service, the command line and "Start with Windows" with it.
!macro customUnInstall
  ${ifNot} ${isUpdated}
    nsExec::Exec '"$INSTDIR\resources\bin\butai.exe" service uninstall --all'
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "butai"
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "butai"
  ${endIf}
!macroend
