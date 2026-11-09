@echo off
setlocal
cd /d "%~dp0"
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\Publicar-Atualizacao.ps1" %*
set "LIRA_RELEASE_EXIT=%ERRORLEVEL%"
echo.
if not "%LIRA_RELEASE_EXIT%"=="0" echo Falha. Consulte o log informado acima. Nenhuma etapa posterior foi executada.
pause
exit /b %LIRA_RELEASE_EXIT%
