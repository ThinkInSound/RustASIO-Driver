@echo off
rem Registers RustASIO with COM + the ASIO hive via DllRegisterServer.
rem Self-elevates if not already running as administrator.
net session >nul 2>&1
if %errorLevel% == 0 goto :admin
echo Requesting administrator privileges...
powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
exit /b

:admin
regsvr32 "%~dp0target\release\rustasio.dll"
if %errorLevel% == 0 (
    echo.
    echo RustASIO registered successfully.
) else (
    echo.
    echo Registration FAILED - regsvr32 returned error code %errorLevel%
)
pause
