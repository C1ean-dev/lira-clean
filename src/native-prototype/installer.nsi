Unicode true
!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"
!ifndef APP_VERSION
  !define APP_VERSION "0.1.0"
!endif

!ifdef NATIVE_APP
  !define APP_NAME "Lira Clean Nativo"
  !define APP_EXE "lira-native.exe"
  !define APP_SETUP "Lira-Clean-Nativo-Windows-x64-Setup.exe"
  !define APP_FOLDER "lira-clean-native"
  !define APP_REGISTRY "LiraCleanNative"
!else
  !define APP_NAME "Lira Nativo - Prototipo"
  !define APP_EXE "lira-native-prototype.exe"
  !define APP_SETUP "Lira-Nativo-Prototipo-Windows-x64-Setup.exe"
  !define APP_FOLDER "lira-native-prototype"
  !define APP_REGISTRY "LiraNativePrototype"
!endif

Name "${APP_NAME}"
VIProductVersion "${APP_VERSION}.0"
VIAddVersionKey "ProductName" "${APP_NAME}"
VIAddVersionKey "FileDescription" "Instalador do ${APP_NAME}"
VIAddVersionKey "FileVersion" "${APP_VERSION}"
VIAddVersionKey "LegalCopyright" "Lira Clean"
OutFile "${ROOT}\dist\${APP_SETUP}"
InstallDir "$LOCALAPPDATA\Programs\${APP_FOLDER}"
RequestExecutionLevel user
SetCompressor /SOLID lzma

!define MUI_ICON "${ROOT}\desktop\lira.ico"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_REGISTRY}"
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\${APP_EXE}"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "PortugueseBR"

Function .onInit
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/WAITPID=" $R1
  ${IfNot} ${Errors}
    System::Call 'kernel32::OpenProcess(i 0x00100000, i 0, i $R1) p.r2'
    ${If} $2 P<> 0
      System::Call 'kernel32::WaitForSingleObject(p r2, i 15000) i.r3'
      System::Call 'kernel32::CloseHandle(p r2)'
      ${If} $3 == 258
        MessageBox MB_OK "Feche o Lira Clean Nativo e execute a atualização novamente."
        Abort
      ${EndIf}
    ${EndIf}
  ${EndIf}
FunctionEnd

Section
  SetShellVarContext current
  SetOutPath "$INSTDIR"
  File "${ROOT}\target\native-prototype\release\${APP_EXE}"
  File "${ROOT}\target\native-prototype\windows-runtime\vcruntime140.dll"
  File "${ROOT}\target\native-prototype\windows-notices\Dependencias-Rust.txt"
  !ifdef NATIVE_APP
    File "${ROOT}\desktop\lira.ico"
    File "${ROOT}\ui\assets\Martian-OFL.txt"
    File "${ROOT}\ui\assets\Pixelify-OFL.txt"
    SetOutPath "$INSTDIR\ortografia\pt-BR"
    File "${ROOT}\src\native-prototype\assets\spelling\pt-BR\*"
    SetOutPath "$INSTDIR"
    CreateShortCut "$SMPROGRAMS\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}" "" "$INSTDIR\lira.ico"
    CreateShortCut "$SMPROGRAMS\${APP_NAME} - Duas contas.lnk" "$INSTDIR\${APP_EXE}" "--duas-contas" "$INSTDIR\lira.ico"
  !else
    CreateShortCut "$SMPROGRAMS\${APP_NAME}.lnk" "$INSTDIR\${APP_EXE}"
  !endif
  WriteUninstaller "$INSTDIR\Uninstall.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '$\"$INSTDIR\Uninstall.exe$\"'
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  Delete "$SMPROGRAMS\${APP_NAME}.lnk"
  !ifdef NATIVE_APP
    Delete "$SMPROGRAMS\${APP_NAME} - Duas contas.lnk"
    Delete "$INSTDIR\lira.ico"
    Delete "$INSTDIR\Martian-OFL.txt"
    Delete "$INSTDIR\Pixelify-OFL.txt"
    Delete "$INSTDIR\launcher-update.json"
    Delete "$INSTDIR\ortografia\pt-BR\index.aff"
    Delete "$INSTDIR\ortografia\pt-BR\index.dic"
    Delete "$INSTDIR\ortografia\pt-BR\license"
    Delete "$INSTDIR\ortografia\pt-BR\MPL-2.0.txt"
    Delete "$INSTDIR\ortografia\pt-BR\SOURCE.md"
    RMDir "$INSTDIR\ortografia\pt-BR"
    RMDir "$INSTDIR\ortografia"
  !endif
  Delete "$INSTDIR\${APP_EXE}"
  Delete "$INSTDIR\vcruntime140.dll"
  Delete "$INSTDIR\Dependencias-Rust.txt"
  Delete "$INSTDIR\Uninstall.exe"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  RMDir "$INSTDIR"
SectionEnd
