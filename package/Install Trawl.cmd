@echo off
setlocal
title Install Trawl
cd /d "%~dp0"
if not exist "trawl.exe" goto unpack
if not exist "trawl-gui.exe" goto unpack
if not exist "skills\trawl\SKILL.md" goto unpack

echo Installing Trawl. Windows will ask for permission: choose Yes.
echo.
"%~dp0trawl.exe" install
if errorlevel 1 goto failed
echo.
set "APP=%ProgramFiles%\Trawl\trawl.exe"
set "FOUND="

where claude >nul 2>nul
if errorlevel 1 goto claudeskill
set "FOUND=1"
call claude mcp remove trawl -s user >nul 2>nul
call claude mcp add --scope user trawl -- "%APP%" mcp >nul 2>nul
if errorlevel 1 (echo Claude Code: could not connect Trawl.) else (echo Claude Code: connected.)
:claudeskill
if not defined FOUND if not exist "%USERPROFILE%\.claude\" goto codex
set "FOUND=1"
xcopy "skills\trawl" "%USERPROFILE%\.claude\skills\trawl\" /e /i /y /q >nul
if errorlevel 1 (echo Claude Code: could not add the skill.) else (echo Claude Code: skill added.)

:codex
set "CODEX="
where codex >nul 2>nul
if errorlevel 1 goto codexskill
set "CODEX=1"
call codex mcp remove trawl >nul 2>nul
call codex mcp add trawl -- "%APP%" mcp >nul 2>nul
if errorlevel 1 (echo Codex: could not connect Trawl.) else (echo Codex: connected.)
:codexskill
if not defined CODEX if not exist "%USERPROFILE%\.codex\" goto done
set "FOUND=1"
xcopy "skills\trawl" "%USERPROFILE%\.codex\skills\trawl\" /e /i /y /q >nul
if errorlevel 1 (echo Codex: could not add the skill.) else (echo Codex: skill added.)

:done
if not defined FOUND echo No Claude Code or Codex found. If you add one later, run this again.
echo.
echo Done. Open Trawl from the start menu.
echo.
pause
exit /b 0

:unpack
echo Please unpack the whole zip first: right-click it, then choose "Extract All".
echo Then start "Install Trawl" from the unpacked folder.
echo.
pause
exit /b 1

:failed
echo.
echo Trawl was not installed. You can still use it without installing:
echo double-click trawl-gui.exe in this folder.
echo.
pause
exit /b 1
