@echo off
setlocal
pushd "%~dp0"

set "RUSTC_WORKSPACE_WRAPPER=clippy-driver"
set "RUSTFLAGS=-D warnings"

cargo test --workspace --all-targets --locked %*
set "TEST_EXIT=%ERRORLEVEL%"
if not "%TEST_EXIT%"=="0" goto :done

if not "%~1"=="" goto :done
rustup target list --installed 2>nul | findstr /c:"x86_64-unknown-linux-gnu" >nul 2>&1
if errorlevel 1 goto :done

echo Checking Linux target (x86_64-unknown-linux-gnu)...
cargo check --workspace --all-targets --target x86_64-unknown-linux-gnu --locked
set "TEST_EXIT=%ERRORLEVEL%"

:done
if not "%TEST_EXIT%"=="0" (
    echo test.cmd failed with exit code %TEST_EXIT%. 1>&2
)

popd
exit /b %TEST_EXIT%
