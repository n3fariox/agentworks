@echo off
rem Windows counterpart of ./launch. Reconnects run it as cmd.exe /d /c "...\launch.cmd" agent --stdio.
rem Tested by scripts/windows-launch-test.sh on a Windows host.
setlocal EnableExtensions DisableDelayedExpansion
for %%I in ("%~dp0.") do set "AGENTWORKS_RUNTIME_DIR=%%~fI"
set "AGENTWORKS_WORKER=%AGENTWORKS_RUNTIME_DIR%\agentworks.exe"
rem mise is optional: when present, agent CLIs it manages are on the worker's PATH.
rem The mise that PATH names may not start: WinGet's Links\mise.exe is a symlink
rem that fails under an OpenSSH logon. So every candidate must answer --version
rem first, then WinGet's own package folders are tried, then no mise at all.
set "AGENTWORKS_MISE="
set "AGENTWORKS_MISE_SKIPPED=no mise on PATH or in WinGet's package folders"
where mise >nul 2>nul
if errorlevel 1 goto fallback
call :probe mise
if defined AGENTWORKS_MISE goto mise
for /f "delims=" %%M in ('where mise 2^>nul') do (
  set "AGENTWORKS_MISE_SKIPPED=%%M does not run and WinGet's package folders have no mise that does"
  goto fallback
)
:fallback
call :winget "%LOCALAPPDATA%\Microsoft\WinGet\Packages"
if defined AGENTWORKS_MISE goto mise
call :winget "%ProgramFiles%\WinGet\Packages"
if defined AGENTWORKS_MISE goto mise

rem Delayed expansion prints the reason, which may name a path, verbatim.
setlocal EnableDelayedExpansion
>&2 echo agentworks: mise skipped: !AGENTWORKS_MISE_SKIPPED!. Starting the worker without it.
endlocal
"%AGENTWORKS_WORKER%" %*
exit /b %errorlevel%

:mise
"%AGENTWORKS_MISE%" -C "%AGENTWORKS_RUNTIME_DIR%" exec -- "%AGENTWORKS_WORKER%" %*
exit /b %errorlevel%

rem Uses the first WinGet install of mise under %1 that runs. The package folder
rem name carries WinGet's source id, so it is matched rather than spelled out.
:winget
if "%~1"=="" exit /b 0
if not exist "%~1\" exit /b 0
for /d %%P in ("%~1\jdx.mise_*") do (
  if not defined AGENTWORKS_MISE if exist "%%~fP\mise\bin\mise.exe" call :probe "%%~fP\mise\bin\mise.exe"
)
exit /b 0

rem Sets AGENTWORKS_MISE to %1 if it starts and succeeds. `call` keeps this script
rem running when mise is a .cmd shim. A program Windows cannot start may leave
rem errorlevel untouched, so it is set to 1 first.
:probe
cmd /d /c exit 1
call "%~1" --version >nul 2>nul
if errorlevel 1 exit /b 0
set "AGENTWORKS_MISE=%~1"
exit /b 0
