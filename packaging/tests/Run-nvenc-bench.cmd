@echo off
setlocal
cd /d "%~dp0"
set "PATH=%CD%\gstreamer\bin;%PATH%"
set "GST_PLUGIN_PATH="
set "GST_PLUGIN_PATH_1_0="
set "GST_PLUGIN_SYSTEM_PATH_1_0=%CD%\gstreamer\lib\gstreamer-1.0"
:unique
set "tag=%RANDOM%-%RANDOM%"
set "report=%CD%\nvenc-%tag%.jsonl"
set "GST_REGISTRY_1_0=%TEMP%\zet-nvenc-%tag%.bin"
if exist "%report%" goto unique
if exist "%GST_REGISTRY_1_0%" goto unique
echo Comparing stock and slice NVENC. Synthetic video only. No desktop capture or connection.
"%CD%\gstreamer\bin\ZetNvencBench.exe" >"%report%"
set "result=%ERRORLEVEL%"
if exist "%GST_REGISTRY_1_0%" del /q "%GST_REGISTRY_1_0%"
type "%report%"
echo Report: "%report%"
if "%~1"=="" pause
exit /b %result%
