@echo off
setlocal
title Uninstall Trawl
cd /d "%~dp0"
if not exist "trawl.exe" goto unpack
"%~dp0trawl.exe" uninstall
if errorlevel 1 goto failed
where claude >nul 2>nul
if not errorlevel 1 call claude mcp remove trawl -s user >nul 2>nul
where codex >nul 2>nul
if not errorlevel 1 call codex mcp remove trawl >nul 2>nul
if exist "%USERPROFILE%\.claude\skills\trawl\" rd /s /q "%USERPROFILE%\.claude\skills\trawl"
if exist "%USERPROFILE%\.codex\skills\trawl\" rd /s /q "%USERPROFILE%\.codex\skills\trawl"
echo Trawl was removed.
pause
exit /b 0
:unpack
echo Please unpack the whole zip first, then start this file from the unpacked folder.
pause
exit /b 1
:failed
echo Trawl was not removed.
pause
exit /b 1
