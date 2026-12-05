@echo off
setlocal
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\build-standalone.ps1" %*
set "rc=%ERRORLEVEL%"
if not "%rc%"=="0" (
    echo.
    echo Build failed with exit code %rc%.
    pause
)
exit /b %rc%
