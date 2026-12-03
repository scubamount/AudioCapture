@echo off
setlocal EnableExtensions DisableDelayedExpansion
set "USERPROFILE=%~dp0preview-data"
set "LOCALAPPDATA=%USERPROFILE%\Local"
set "APPDATA=%USERPROFILE%\Roaming"
set "AUDIO_CAPTURE_STATE_DIR="
set "AUDIO_CAPTURE_ARCHIVE=%USERPROFILE%\archive.db"
if not exist "%USERPROFILE%\." mkdir "%USERPROFILE%" || exit /b 1
start "" /d "%~dp0." "%~dp0audio-capture.exe"
exit /b %errorlevel%
