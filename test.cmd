@echo off
setlocal
pushd "%~dp0"

cargo test --workspace --locked %*
set "TEST_EXIT=%ERRORLEVEL%"

if not "%TEST_EXIT%"=="0" (
    echo cargo test failed with exit code %TEST_EXIT%. 1>&2
)

popd
exit /b %TEST_EXIT%
