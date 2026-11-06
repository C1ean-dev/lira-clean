@echo off
setlocal
set "LIRA_NATIVE=%~dp0target\native-prototype\release\lira-native-prototype.exe"
if not exist "%LIRA_NATIVE%" (
    echo Compile o prototipo. Consulte src\native-prototype\README.md.
    pause
    exit /b 1
)
start "" "%LIRA_NATIVE%"

