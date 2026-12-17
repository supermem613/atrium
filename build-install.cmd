@echo off
setlocal
pushd "%~dp0"

set "BIN_DIR=%USERPROFILE%\.cargo\bin"
set "ATRIUM_EXE=%BIN_DIR%\atrium.exe"
set "ATRIUM_BACKUP="
set "ATRIUM_SUFFIX=%RANDOM%"

rem Remove unlocked atrium.exe.old* backups before replacing the active executable.
for %%F in ("%BIN_DIR%\atrium.exe.old*") do del /q "%%~fF" 2>nul

if exist "%ATRIUM_EXE%" (
    set "ATRIUM_BACKUP=%ATRIUM_EXE%.old.%ATRIUM_SUFFIX%"
    ren "%ATRIUM_EXE%" "atrium.exe.old.%ATRIUM_SUFFIX%"
)

cargo install --path crates\atrium-cli --locked --bin atrium --force
set "CARGO_EXIT=%ERRORLEVEL%"

if not "%CARGO_EXIT%"=="0" (
    if not exist "%ATRIUM_EXE%" (
        if defined ATRIUM_BACKUP (
            if exist "%ATRIUM_BACKUP%" ren "%ATRIUM_BACKUP%" "atrium.exe"
        )
    )
    popd
    exit /b %CARGO_EXIT%
)

if exist "%BIN_DIR%\atrium-mcp.exe" del /q "%BIN_DIR%\atrium-mcp.exe"

echo Installed atrium.exe.
popd
exit /b 0
