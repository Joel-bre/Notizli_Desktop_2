@echo off
rem Notizli: how fast this computer transcribes, with nothing sent anywhere.
rem Needs the speech models: open Notizli 0.6.0, choose "On this computer"
rem and wait for "Speech models ready" (Swiss German: choose it as language).
rem Then drag a recording (.webm from "Save a copy...", or a .wav) onto this file.
setlocal
if "%~1"=="" (
  echo Drag a recording ^(.webm or .wav^) onto speed-test.bat.
  pause
  exit /b 1
)
set LANG=any
choice /c AS /n /m "Language: [A]ny language or [S]wiss German? "
if errorlevel 2 set LANG=sg
"%~dp0notizli-asr-bench.exe" "%~1" --lang %LANG% --sides --out "%~dp0speed-test-result.json"
echo.
echo The result is in speed-test-result.json next to this file.
pause
