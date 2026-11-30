@echo off
rem Starts Agent Planet and shows what went wrong. It keeps running after this window
rem closes. Options go to the app (AgentPlanet.cmd --help).
setlocal
set "PROGRAM=%~dp0agent-planet.exe"
if not exist "%PROGRAM%" set "PROGRAM=%~dp0target\release\ad-server.exe"
if not exist "%PROGRAM%" (
  echo Agent Planet was not found. In a source checkout, run: cargo build --release -p ad-server
  goto :error
)
"%PROGRAM%" launch %*
if errorlevel 1 goto :error
exit /b 0
:error
echo.
echo Agent Planet failed to start. See the messages above.
pause
exit /b 1
