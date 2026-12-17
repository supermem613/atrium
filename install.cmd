@echo off
setlocal

call "%~dp0build-install.cmd"
exit /b %ERRORLEVEL%
