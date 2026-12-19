#Requires -Version 5.1
<#
.SYNOPSIS
    victus-ctl Asama 2 kontrollu canli WMI yazma dogrulama scripti (geri almali / rollback-safe).
.DESCRIPTION
    HP Victus 16-r1049nt (8C99, BIOS F.15, Thermal Policy V1) uzerinde:
      - OGH arayuz/arka plan sureclerini ve yalnizca HPOmenCap servisini gecici olarak durdurur
      - XTU3SERVICE ve diger HP servislerine (HPAppHelperCap, HPDiagsCap, HPNetworkCap, HPSysInfoCap) DOKUNMAZ
      - Yalnizca Thermal Policy V1 baytlarini (0x30 / 0x31) test eder (Ohman 0x01 GONDERMEZ)
      - Hata veya Ctrl+C durumunda `finally` blogunda her zaman `restore-auto` + HPOmenCap + OGH geri yuklemesini calistirir
#>

[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# --- Admin Yetkisi Kontrolu ---
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Bu script Yonetici (Admin) PowerShell oturumunda calistirilmalidir."
    exit 1
}

$RepoRoot = Split-Path -Parent $PSScriptRoot
$Exe = Join-Path $RepoRoot 'target\release\victus-ctl.exe'
$ConfigPath = Join-Path $RepoRoot 'config.toml'
$LogDir = Join-Path $RepoRoot 'logs'

if (-not (Test-Path -LiteralPath $Exe)) {
    Write-Error "Derlenmis ikili bulunamadi: $Exe"
    exit 1
}
if (-not (Test-Path -LiteralPath $ConfigPath)) {
    Write-Error "Yapilandirma dosyasi bulunamadi: $ConfigPath"
    exit 1
}
if (-not (Test-Path -LiteralPath $LogDir)) {
    New-Item -ItemType Directory -Path $LogDir | Out-Null
}

$Stamp = Get-Date -Format 'yyyyMMdd_HHmmss'
$LogFile = Join-Path $LogDir "phase2_test_$Stamp.log"
$TranscriptStarted = $false

$OghAppId = 'shell:AppsFolder\AD2F1837.OMENCommandCenter_v10z8vjag6ke6!AD2F1837.OMENCommandCenter'
$OmenCapWasRunning = $false
$OghBgWasRunning = $false
$OghUiWasRunning = $false
$TestFailed = $false

function Invoke-Victus {
    param(
        [Parameter(Mandatory = $true)][string]$StepName,
        [Parameter(Mandatory = $true)][string[]]$CliArgs,
        [switch]$ExpectFail
    )
    Write-Host ""
    Write-Host ">>> [$StepName] victus-ctl.exe $($CliArgs -join ' ')" -ForegroundColor Cyan
    & $Exe @CliArgs
    $code = $LASTEXITCODE
    if ($ExpectFail) {
        if ($code -eq 0) {
            throw "[$StepName] BASARISIZ: Komutun reddedilmesi bekleniyordu ama exit=0 dondu!"
        }
        Write-Host "    [OK] Beklenen red gerceklesti (exit=$code)." -ForegroundColor Green
    } else {
        if ($code -ne 0) {
            throw "[$StepName] BASARISIZ: exit=$code"
        }
        Write-Host "    [OK] Tamamlandi (exit=0)." -ForegroundColor Green
    }
}

try {
    Start-Transcript -Path $LogFile -Force | Out-Null
    $TranscriptStarted = $true

    Write-Host "========================================================================" -ForegroundColor Yellow
    Write-Host " victus-ctl Asama 2 — Kontrollu Canli WMI Yazma Testi (8C99 / Policy V1)" -ForegroundColor Yellow
    Write-Host " Log: $LogFile" -ForegroundColor Yellow
    Write-Host "========================================================================" -ForegroundColor Yellow

    # --- Baslangic Durumunu Kaydet ---
    $omenSvc = Get-Service -Name 'HPOmenCap' -ErrorAction SilentlyContinue
    if ($null -ne $omenSvc -and $omenSvc.Status -eq 'Running') {
        $OmenCapWasRunning = $true
    }
    $OghBgWasRunning = $null -ne (Get-Process -Name 'OmenCommandCenterBackground' -ErrorAction SilentlyContinue)
    $OghUiWasRunning = $null -ne (Get-Process -Name 'HP.Omen.OmenCommandCenter' -ErrorAction SilentlyContinue)

    Write-Host "Baslangic durumu: HPOmenCap=$(if ($null -ne $omenSvc) { $omenSvc.Status } else { 'YOK' }) | OGH_BG=$OghBgWasRunning | OGH_UI=$OghUiWasRunning"
    Write-Host "Dokunulmayan servisler: XTU3SERVICE, HPAppHelperCap, HPDiagsCap, HPNetworkCap, HPSysInfoCap"

    # --- OGH ve HPOmenCap Gecici Durdur ---
    if ($OghUiWasRunning) {
        Write-Host "`nOGH UI (HP.Omen.OmenCommandCenter) gecici olarak kapatiliyor..."
        Stop-Process -Name 'HP.Omen.OmenCommandCenter' -Force -ErrorAction SilentlyContinue
    }
    if ($OghBgWasRunning) {
        Write-Host "OGH arka plan sureci (OmenCommandCenterBackground) gecici olarak durduruluyor..."
        Stop-Process -Name 'OmenCommandCenterBackground' -Force -ErrorAction SilentlyContinue
    }
    if ($OmenCapWasRunning) {
        Write-Host "HPOmenCap servisi gecici olarak durduruluyor..."
        Stop-Service -Name 'HPOmenCap' -Force
    }
    Start-Sleep -Seconds 2

    # --- TEST 0: Baseline Probe ---
    Invoke-Victus -StepName 'Test 0 - Baseline Probe' -CliArgs @('probe', '--config', $ConfigPath)

    # --- TEST 1: Guard (1..=17 Reddi) ---
    Invoke-Victus -StepName 'Test 1 - Fan Guard (10 reddi)' -CliArgs @('set-fan', '10', '--config', $ConfigPath) -ExpectFail

    # --- TEST 2: Thermal Policy V1 Mod Gecisi (0x30 / 0x31; 0x01 YOK) ---
    Invoke-Victus -StepName 'Test 2a - Mode Default (0x30)' -CliArgs @('set-mode', 'default', '--config', $ConfigPath)
    Start-Sleep -Milliseconds 500
    Invoke-Victus -StepName 'Test 2b - Mode Performance (0x31)' -CliArgs @('set-mode', 'performance', '--config', $ConfigPath)

    # --- TEST 3: GPU Power (0x22 + 0x21 Geri Okuma) ---
    Invoke-Victus -StepName 'Test 3 - GPU Power Max (0x22)' -CliArgs @('set-gpu-power', '--preset', 'max', '--config', $ConfigPath)

    # --- TEST 4: Smart Performance Gain (0x29 + 0x2A Geri Okuma) ---
    Invoke-Victus -StepName 'Test 4a - Power Gain 0W (35W)' -CliArgs @('set-power-gain', '0', '--config', $ConfigPath)
    Start-Sleep -Milliseconds 500
    Invoke-Victus -StepName 'Test 4b - Power Gain 15W (50W)' -CliArgs @('set-power-gain', '15', '--config', $ConfigPath)

    # --- TEST 5: Maximum Battery Drain Yazilimsal Esik ---
    Invoke-Victus -StepName 'Test 5 - Battery Drain 40% Esik' -CliArgs @('set-battery-drain', '40', '--config', $ConfigPath)

    # --- TEST 6: Coupled Fan Yazma (2800 / 3100 RPM) ---
    Invoke-Victus -StepName 'Test 6 - Coupled Fan (28 -> 28/31)' -CliArgs @('set-fan', '28', '--wait-ms', '4000', '--config', $ConfigPath)

    # --- TEST 7: Independent Cift Fan Firmware Probu (2000 / 3500 RPM) ---
    Invoke-Victus -StepName 'Test 7 - Independent Fan Probu (20 / 35)' -CliArgs @('set-fan', '20', '35', '--wait-ms', '5000', '--config', $ConfigPath)

    # --- TEST 8: Restore BIOS Auto ---
    Invoke-Victus -StepName 'Test 8 - Restore BIOS Auto' -CliArgs @('restore-auto', '--mode', 'performance', '--wait-ms', '4000', '--config', $ConfigPath)

    # --- TEST 9: Undervolt Dokunulmamislik Kontrolu ---
    Invoke-Victus -StepName 'Test 9 - Son Probe (Undervolt -165 mV teyidi)' -CliArgs @('probe', '--config', $ConfigPath)

    Write-Host ""
    Write-Host "========================================================================" -ForegroundColor Green
    Write-Host " TUM ASAMA 2 TESTLERI TAMAMLANDI" -ForegroundColor Green
    Write-Host "========================================================================" -ForegroundColor Green
}
catch {
    $TestFailed = $true
    Write-Host ""
    Write-Host "TEST HATASI: $($_.Exception.Message)" -ForegroundColor Red
}
finally {
    Write-Host ""
    Write-Host "--- [ROLLBACK] Sistem ve OGH servisleri eski haline donduruluyor ---" -ForegroundColor Yellow

    # 1. Her durumda BIOS Auto moduna geri devret
    try {
        & $Exe restore-auto --mode performance --wait-ms 1000 --config $ConfigPath
        Write-Host "[ROLLBACK] restore-auto tamamlandi (exit=$LASTEXITCODE)." -ForegroundColor Green
    }
    catch {
        Write-Host "[ROLLBACK UYARI] restore-auto cagrisi hata verdi: $($_.Exception.Message)" -ForegroundColor Red
    }

    # 2. HPOmenCap baslangicta calisiyorsa yeniden baslat
    if ($OmenCapWasRunning) {
        try {
            Start-Service -Name 'HPOmenCap'
            $svc = Get-Service -Name 'HPOmenCap'
            $svc.WaitForStatus('Running', [TimeSpan]::FromSeconds(10))
            Write-Host "[ROLLBACK] HPOmenCap yeniden baslatildi (Status=$($svc.Status))." -ForegroundColor Green
        }
        catch {
            Write-Host "[ROLLBACK UYARI] HPOmenCap baslatilamadi: $($_.Exception.Message)" -ForegroundColor Red
        }
    }

    # 3. OGH arka plan sureci baslangicta calisiyorsa geri acilip acilmadigini kontrol et
    if ($OghBgWasRunning) {
        Start-Sleep -Seconds 3
        $bgNow = Get-Process -Name 'OmenCommandCenterBackground' -ErrorAction SilentlyContinue
        if ($null -eq $bgNow) {
            Write-Host "[ROLLBACK] OmenCommandCenterBackground henuz baslamadi; OGH yeniden baslatiliyor..."
            try {
                Start-Process -FilePath 'explorer.exe' -ArgumentList $OghAppId
                Start-Sleep -Seconds 3
            }
            catch {
                Write-Host "[ROLLBACK UYARI] OGH otomatik baslatilamadi: $($_.Exception.Message)" -ForegroundColor Red
            }
        } else {
            Write-Host "[ROLLBACK] OmenCommandCenterBackground zaten calisiyor." -ForegroundColor Green
        }
    }

    # 4. Son servis ve surec durum ozeti
    $finalCap = Get-Service -Name 'HPOmenCap' -ErrorAction SilentlyContinue
    $finalXtu = Get-Service -Name 'XTU3SERVICE' -ErrorAction SilentlyContinue
    $finalBg = Get-Process -Name 'OmenCommandCenterBackground' -ErrorAction SilentlyContinue
    Write-Host ""
    Write-Host "Son Durum:" -ForegroundColor Cyan
    Write-Host "  HPOmenCap                   : $(if ($null -ne $finalCap) { $finalCap.Status } else { 'YOK' })"
    Write-Host "  OmenCommandCenterBackground : $(if ($null -ne $finalBg) { 'Running (PID ' + (($finalBg.Id) -join ',') + ')' } else { 'Stopped' })"
    Write-Host "  XTU3SERVICE                 : $(if ($null -ne $finalXtu) { $finalXtu.Status } else { 'YOK' })"
    Write-Host "  Log Dosyasi                 : $LogFile"

    if ($TranscriptStarted) {
        try {
            Stop-Transcript | Out-Null
        }
        catch {
            # yoksay
        }
    }
}

if ($TestFailed) {
    exit 1
}
exit 0
