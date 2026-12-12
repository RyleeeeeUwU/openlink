@echo off
rem Double-click to register the OpenLink SteamVR driver. "install-driver.bat -Remove" unregisters it.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0install-driver.ps1" %*
pause
