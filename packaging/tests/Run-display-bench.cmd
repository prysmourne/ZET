@echo off
setlocal
cd /d "%~dp0"
set "PATH=%CD%\gstreamer\bin;%PATH%"
set "GST_PLUGIN_PATH="
set "GST_PLUGIN_PATH_1_0="
set "GST_PLUGIN_SYSTEM_PATH_1_0=%CD%\gstreamer\lib\gstreamer-1.0"
set "GST_PLUGIN_SCANNER_1_0=%CD%\gstreamer\libexec\gstreamer-1.0\gst-plugin-scanner.exe"
:unique
set "tag=%RANDOM%-%RANDOM%"
set "report=%CD%\display-%tag%.jsonl"
set "GST_REGISTRY_1_0=%TEMP%\zet-display-%tag%.bin"
if exist "%report%" goto unique
if exist "%GST_REGISTRY_1_0%" goto unique
if not "%~1"=="" goto custom
echo Comparing 120 FPS capture paths. Leave the pointer still over the test display. Esc stops capture.
"%CD%\gstreamer\bin\ZetDisplayBench.exe" --cadence >"%report%"
goto finished
:custom
"%CD%\gstreamer\bin\ZetDisplayBench.exe" %* >"%report%"
:finished
set "result=%ERRORLEVEL%"
if exist "%GST_REGISTRY_1_0%" del /q "%GST_REGISTRY_1_0%"
echo Report: "%report%"
if not "%result%"=="0" type "%report%"
if "%~1"=="" pause
exit /b %result%
