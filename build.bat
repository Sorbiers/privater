@echo off
setlocal

cd /d "%~dp0"

echo [1/4] Checking build tools...
where npm.cmd >nul 2>nul
if errorlevel 1 (
  echo ERROR: npm.cmd was not found. Install Node.js and try again.
  goto :fail
)

set "PRIVATER_CARGO=cargo"
where cargo >nul 2>nul
if errorlevel 1 (
  if exist "%USERPROFILE%\.cargo\bin\cargo.exe" (
    set "PRIVATER_CARGO=%USERPROFILE%\.cargo\bin\cargo.exe"
  ) else (
    echo ERROR: Cargo was not found. Install Rust from https://rustup.rs/ and try again.
    goto :fail
  )
)

echo [2/4] Restoring and building the React frontend...
call npm.cmd ci --prefix frontend
if errorlevel 1 goto :fail
call npm.cmd run build --prefix frontend
if errorlevel 1 goto :fail

echo [3/4] Building the optimized Rust executable...
"%PRIVATER_CARGO%" build --release --bins
if errorlevel 1 goto :build_locked

echo [4/4] Publishing privater.exe...
copy /Y "target\release\privater.exe" "privater.exe" >nul
if errorlevel 1 goto :publish_locked
copy /Y "target\release\encrypt_files.exe" "encrypt_files.exe" >nul
if errorlevel 1 goto :publish_locked
copy /Y "target\release\decrypt_files.exe" "decrypt_files.exe" >nul
if errorlevel 1 goto :publish_locked

echo.
echo Build completed successfully:
echo   %CD%\privater.exe
echo   %CD%\encrypt_files.exe
echo   %CD%\decrypt_files.exe
exit /b 0

:build_locked
echo.
echo ERROR: The Rust build failed.
echo If target\release\privater.exe is running, close Privater and run build.bat again.
goto :fail

:publish_locked
echo.
echo ERROR: Could not replace privater.exe.
echo Close every running Privater window/process and run build.bat again.
goto :fail

:fail
echo.
echo Build failed.
exit /b 1
