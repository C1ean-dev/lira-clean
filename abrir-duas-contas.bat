@echo off
setlocal
title Lira Clean - Duas contas
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\Abrir-Duas-Contas.ps1"
if errorlevel 1 (
    pause
    exit /b 1
)

