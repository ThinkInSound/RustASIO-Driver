@echo off
rem Removes RustASIO registry entries. MUST run as administrator.
regsvr32 /u "%~dp0target\release\rustasio.dll"
