!macro customInstall
  CreateShortCut "$SMPROGRAMS\Lira Clean - Duas contas.lnk" "$INSTDIR\${APP_EXECUTABLE_FILENAME}" "--duas-contas"
!macroend

!macro customUnInstall
  Delete "$SMPROGRAMS\Lira Clean - Duas contas.lnk"
!macroend
