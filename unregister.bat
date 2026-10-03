@echo off
rem Removes RustASIO registry entries via DllUnregisterServer.
rem Self-elevates if not already running as administrator.
net session >nul 2>&1
if %errorLevel% == 0 goto :admin
echo Requesting administrator privileges...
powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
exit /b

:admin
regsvr32 /u "%~dp0target\release\rustasio.dll"
if %errorLevel% == 0 (
    echo.
    echo RustASIO unregistered successfully.
) else (
    echo.
    echo Unregistration FAILED - regsvr32 returned error code %errorLevel%
)
pause
