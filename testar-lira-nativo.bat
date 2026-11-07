@echo off
setlocal

set "executavel=%~dp0target\native-launcher\release\lira-native.exe"
if not exist "%executavel%" set "executavel=%~dp0target\native-prototype\release\lira-native.exe"
if not exist "%executavel%" (
    echo Compile o Lira Clean Nativo antes de executar o teste. 1>&2
    exit /b 1
)

powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0tests\native-lira.e2e.ps1" -Executable "%executavel%" %*
exit /b %errorlevel%
