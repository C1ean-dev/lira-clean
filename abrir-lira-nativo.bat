@echo off
setlocal
set "LIRA_NATIVE=%~dp0target\native-prototype\release\lira-native.exe"
if not exist "%LIRA_NATIVE%" set "LIRA_NATIVE=%LOCALAPPDATA%\Programs\lira-clean-native\lira-native.exe"
if not exist "%LIRA_NATIVE%" (
    echo Instale o Lira Clean Nativo ou compile a versao de desenvolvimento.
    pause
    exit /b 1
)
start "" "%LIRA_NATIVE%" --duas-contas
