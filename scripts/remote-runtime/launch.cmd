@echo off
rem Windows counterpart of ./launch. Reconnects run it as cmd.exe /d /c "...\launch.cmd" agent --stdio.
rem Tested by scripts/windows-launch-test.sh on a Windows host.
setlocal EnableExtensions DisableDelayedExpansion
for %%I in ("%~dp0.") do set "AGENTWORKS_RUNTIME_DIR=%%~fI"
set "AGENTWORKS_WORKER=%AGENTWORKS_RUNTIME_DIR%\agentworks.exe"
rem mise is optional: when present, agent CLIs it manages are on the worker's PATH.
rem The mise that PATH names may not start: WinGet's Links\mise.exe is a symlink
rem that fails under an OpenSSH logon although its target runs. So the link is
rem resolved, and whatever is used must answer --version first.
set "AGENTWORKS_MISE="
set "AGENTWORKS_MISE_PATH="
set "AGENTWORKS_MISE_SKIPPED=no mise on PATH or in WinGet's package folders"
for /f "delims=" %%M in ('where mise 2^>nul') do if not defined AGENTWORKS_MISE_PATH set "AGENTWORKS_MISE_PATH=%%M"
if not defined AGENTWORKS_MISE_PATH goto fallback
set "AGENTWORKS_MISE_REAL=%AGENTWORKS_MISE_PATH%"
call :resolve
call :probe "%AGENTWORKS_MISE_REAL%"
if defined AGENTWORKS_MISE goto mise
if "%AGENTWORKS_MISE_REAL%"=="%AGENTWORKS_MISE_PATH%" goto unrunnable
call :probe "%AGENTWORKS_MISE_PATH%"
if defined AGENTWORKS_MISE goto mise
set "AGENTWORKS_MISE_SKIPPED=%AGENTWORKS_MISE_PATH% (a link to %AGENTWORKS_MISE_REAL%) does not run and WinGet's package folders have no mise that does"
goto fallback
:unrunnable
set "AGENTWORKS_MISE_SKIPPED=%AGENTWORKS_MISE_PATH% does not run and WinGet's package folders have no mise that does"

rem Last resort: a WinGet install whose Links entry is missing or not on PATH.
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

rem A batch file mise (a .cmd shim) needs `call`, or control never returns here
rem and the exit code below is not ours to give. `call` expands %% in arguments
rem again, so a program is run without it.
:mise
if /i "%AGENTWORKS_MISE:~-4%"==".cmd" goto mise_batch
if /i "%AGENTWORKS_MISE:~-4%"==".bat" goto mise_batch
"%AGENTWORKS_MISE%" -C "%AGENTWORKS_RUNTIME_DIR%" exec -- "%AGENTWORKS_WORKER%" %*
exit /b %errorlevel%
:mise_batch
call "%AGENTWORKS_MISE%" -C "%AGENTWORKS_RUNTIME_DIR%" exec -- "%AGENTWORKS_WORKER%" %*
exit /b %errorlevel%

rem Follows AGENTWORKS_MISE_REAL through symlinks, without PowerShell: `dir /AL`
rem lists a link as `<SYMLINK>  name [target]`. A relative target is relative
rem to the link's folder. At most 8 hops, so a loop of links ends.
:resolve
set /a AGENTWORKS_HOPS=0
:resolve_next
if %AGENTWORKS_HOPS% geq 8 exit /b 0
for %%L in ("%AGENTWORKS_MISE_REAL%") do (
  set "AGENTWORKS_LINK_DIR=%%~dpL"
  set "AGENTWORKS_LINK_NAME=%%~nxL"
)
set "AGENTWORKS_TARGET="
for /f "tokens=1,* delims=[" %%A in ('dir /AL "%AGENTWORKS_LINK_DIR%" 2^>nul ^| findstr /I /L /C:" %AGENTWORKS_LINK_NAME% ["') do if not defined AGENTWORKS_TARGET set "AGENTWORKS_TARGET=%%B"
if not defined AGENTWORKS_TARGET exit /b 0
set "AGENTWORKS_TARGET=%AGENTWORKS_TARGET:~0,-1%"
if "%AGENTWORKS_TARGET:~1,1%"==":" goto resolved
if "%AGENTWORKS_TARGET:~0,1%"=="\" goto resolved
set "AGENTWORKS_TARGET=%AGENTWORKS_LINK_DIR%%AGENTWORKS_TARGET%"
:resolved
for %%T in ("%AGENTWORKS_TARGET%") do set "AGENTWORKS_MISE_REAL=%%~fT"
set /a AGENTWORKS_HOPS+=1
goto resolve_next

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
