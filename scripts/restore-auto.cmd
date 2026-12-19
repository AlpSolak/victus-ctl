@echo off
setlocal
title victus-ctl Emergency Restore BIOS Auto

net session >nul 2>&1
if %errorlevel% neq 0 (
    echo [HATA] Bu dosyayi SAG TIK ^> "Yonetici olarak calistir" ile acin.
    pause
    exit /b 1
)

echo victus-ctl hizmeti calisiyorsa durduruluyor...
sc stop victus-ctl >nul 2>&1
timeout /t 2 /nobreak >nul

set "SCRIPT_DIR=%~dp0"
set "EXE=%SCRIPT_DIR%victus-ctl.exe"
set "CFG=%SCRIPT_DIR%config.toml"

if not exist "%EXE%" (
    if exist "%SCRIPT_DIR%..\target\release\victus-ctl.exe" (
        set "EXE=%SCRIPT_DIR%..\target\release\victus-ctl.exe"
        set "CFG=%SCRIPT_DIR%..\config.toml"
    ) else if exist "C:\Program Files\victus-ctl\victus-ctl.exe" (
        set "EXE=C:\Program Files\victus-ctl\victus-ctl.exe"
        set "CFG=C:\Program Files\victus-ctl\config.toml"
    ) else (
        echo [HATA] victus-ctl.exe bulunamadi!
        pause
        exit /b 1
    )
)

echo BIOS Auto moduna guvenli park ile devrediliyor...
"%EXE%" restore-auto --mode performance --wait-ms 2000 --config "%CFG%"
echo.
pause
