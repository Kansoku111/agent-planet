@echo off
rem Starts Agent Desk Pi and shows what went wrong. It keeps running after this window
rem closes. Options go to the app (AgentDeskPi.cmd --help).
setlocal
set "PROGRAM=%~dp0agent-desk-pi.exe"
if not exist "%PROGRAM%" set "PROGRAM=%~dp0target\release\ad-server.exe"
if not exist "%PROGRAM%" (
  echo Agent Desk Pi was not found. In a source checkout, run: cargo build --release -p ad-server
  goto :error
)
"%PROGRAM%" launch %*
if errorlevel 1 goto :error
exit /b 0
:error
echo.
echo Agent Desk Pi failed to start. See the messages above.
pause
exit /b 1
