@echo off
rem Build Qdit in release mode on Windows.
rem
rem   scripts\build.bat                build + test
rem   scripts\build.bat -Installer     build + test + portable zip + installer
rem   scripts\build.bat -SkipTests     build only
rem
rem Everything is handed to build-release.ps1; see that script for details.
setlocal
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build-release.ps1" %*
exit /b %ERRORLEVEL%
