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
set "report=%CD%\viewer-%tag%.jsonl"
set "GST_REGISTRY_1_0=%TEMP%\zet-viewer-%tag%.bin"
if exist "%report%" goto unique
if exist "%GST_REGISTRY_1_0%" goto unique
echo Comparing two local D3D11 playback paths. No connection or capture is needed.
"%CD%\gstreamer\bin\ZetViewerBench.exe" "%CD%\viewer-3420x2148.hevc" >"%report%"
set "result=%ERRORLEVEL%"
if exist "%GST_REGISTRY_1_0%" del /q "%GST_REGISTRY_1_0%"
type "%report%"
echo Report: "%report%"
if "%~1"=="" pause
exit /b %result%
