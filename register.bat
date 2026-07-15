@echo off
rem Registers RustASIO with COM + the ASIO hive. MUST run as administrator.
regsvr32 "%~dp0target\release\rustasio.dll"
