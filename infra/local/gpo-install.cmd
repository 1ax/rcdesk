@echo off
rem rcdesk: computer startup script for GPO (runs as SYSTEM).
rem Usage: gpo-install.cmd <installer path (UNC)> <server address>
rem Example: gpo-install.cmd \\corp.local\NETLOGON\rcdesk\rcdesk-setup.exe rcdesk.corp.local:443
rem Does nothing if the rcdesk service is already installed (host updates itself).
rem Script log: %ProgramData%\rcdesk-gpo.log, installer log: %ProgramData%\rcdesk-gpo-install.log

set "RC_LOG=%ProgramData%\rcdesk-gpo.log"

if "%~1"=="" goto usage
if "%~2"=="" goto usage

sc query rcdesk >nul 2>&1
if not errorlevel 1 exit /b 0

if exist "%~1" goto install
>>"%RC_LOG%" echo %date% %time% installer not found: %~1
exit /b 1

:install

>>"%RC_LOG%" echo %date% %time% installing rcdesk, server %~2
"%~1" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /FULL /SERVER=%~2 /LOG="%ProgramData%\rcdesk-gpo-install.log"
set "RC_CODE=%errorlevel%"
>>"%RC_LOG%" echo %date% %time% installer exit code %RC_CODE%
exit /b %RC_CODE%

:usage
echo Usage: %~nx0 ^<installer path^> ^<server address^>
echo Example: %~nx0 \\corp.local\NETLOGON\rcdesk\rcdesk-setup.exe rcdesk.corp.local:443
exit /b 2
